//! Script values <-> JSON (#1019), over Rune's own serde support: JSON
//! `null` is `()`, an integer outside `i64` becomes a float, an object a
//! Rune object. A value JSON cannot carry (a function, a native type) has no
//! JSON form; the return line falls back to its debug form.
//!
//! Every host-side walk of a script value goes through [`check`] first:
//! Rune's own serde and debug recurse unguarded, so a cyclic value
//! (`let v = []; v.push(v)`) or one nested past the host's stack would
//! abort the process, and a value shared many times over (`[a, a]`,
//! nested) would expand without bound outside the run's memory limit — in
//! nodes, and in bytes: a 1 MiB string shared 2^18 times is 256 GiB once
//! copied out, so its text is counted each time it is reached.

use std::collections::HashSet;

use rune::alloc::String as RuneString;
use rune::runtime::{Bytes, Function, Object, OwnedTuple, TypeHash, TypeValue, Value, Vec};

/// The deepest a value the host walks may nest.
pub(crate) const MAX_DEPTH: usize = 128;
/// The most nodes a value the host walks may have, a shared value counted
/// each time it appears.
pub(crate) const MAX_NODES: usize = 1 << 20;
/// The most string and bytes data (object keys included) a value the host
/// walks may hold, a shared value counted each time it appears — what one
/// host copy of a script value (a binding's arguments, a `to_string`, an
/// http body, the return value) can cost.
pub(crate) const MAX_BYTES: usize = 64 * 1024 * 1024;

/// `json` as a script value.
pub(super) fn from_json(json: &serde_json::Value) -> Result<Value, String> {
    serde_json::from_value(json.clone()).map_err(|e| format!("not representable in a script: {e}"))
}

/// Why a value has no JSON form for the host; displays as its reason.
#[derive(Debug)]
pub(crate) struct NotJson {
    /// Past [`MAX_NODES`] or [`MAX_BYTES`]: a binding reports `too_large`.
    pub too_large: bool,
    text: String,
}

impl std::fmt::Display for NotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl From<NotJson> for String {
    fn from(e: NotJson) -> Self {
        e.text
    }
}

impl NotJson {
    /// As a binding's `Err`, with `context` before the reason.
    pub(super) fn into_error(self, context: &str) -> super::failure::Error {
        use super::failure::{Code, Error};
        let code = if self.too_large {
            Code::TooLarge
        } else {
            Code::Invalid
        };
        Error::new(code, format!("{context}{}", self.text))
    }
}

/// `Ok` when serde may walk `value`: no cycle, within the bounds.
pub(super) fn checked(value: &Value) -> Result<(), NotJson> {
    check(value, Walk::Serde).map_err(|e| NotJson {
        too_large: e == Unsafe::TooLarge,
        text: format!("the value {e}"),
    })
}

/// A script value as JSON.
pub(crate) fn to_json(value: &Value) -> Result<serde_json::Value, NotJson> {
    checked(value)?;
    serde_json::to_value(value).map_err(|e| NotJson {
        too_large: false,
        text: format!("not JSON-representable: {e}"),
    })
}

/// A script's final value: its `=> …` text, and its JSON — a value with no
/// JSON form carries its debug text as a string.
#[derive(Debug)]
pub(super) struct Rendered {
    pub text: String,
    pub json: serde_json::Value,
}

/// A script's final value, as `Ok(rendered)`, or `Err((code, text))` when
/// the script ended in an `Err(..)` — what a top-level `?` returns: `code`
/// is a binding error's own, `error` for any other value, `runtime` when
/// the value cannot be walked. `debug` renders a value JSON cannot carry
/// (it needs the run's VM environment).
pub(super) fn render_return(
    value: Value,
    debug: impl Fn(&Value) -> String,
) -> Result<Rendered, (String, String)> {
    let runtime = |text| ("runtime".to_string(), text);
    if let Ok(result) = rune::from_value::<Result<Value, Value>>(value.clone()) {
        return match result {
            Ok(inner) => render(&inner, &debug).map_err(runtime),
            Err(err) => Err(message(&err, &debug).map_err(runtime)?),
        };
    }
    render(&value, &debug).map_err(runtime)
}

/// A value as `print`/`dbg` shows it: JSON, else its debug form, else why
/// it cannot be walked.
pub(super) fn printable(value: &Value) -> String {
    match render(value, &|v: &Value| format!("{v:?}")) {
        Ok(r) => r.text,
        Err(text) => text,
    }
}

/// A value as the `=> …` line shows it: `()` for unit, else JSON, else its
/// debug form. `Err` when it is too big or cyclic to walk.
fn render(value: &Value, debug: &impl Fn(&Value) -> String) -> Result<Rendered, String> {
    match to_json(value) {
        Ok(serde_json::Value::Null) => Ok(Rendered {
            text: "()".to_string(),
            json: serde_json::Value::Null,
        }),
        Ok(json) => Ok(Rendered {
            text: json.to_string(),
            json,
        }),
        Err(_) => fallback(value, debug).map(|text| Rendered {
            json: serde_json::Value::String(text.clone()),
            text,
        }),
    }
}

/// An `Err` payload as `(code, text)`: a binding's `script::Error` as its
/// code and message, a string as itself, anything else rendered.
fn message(value: &Value, debug: &impl Fn(&Value) -> String) -> Result<(String, String), String> {
    if let Ok(e) = value.borrow_ref::<super::failure::Error>() {
        return Ok((e.code_str().to_string(), e.message().to_string()));
    }
    let text = match to_json(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(json) => json.to_string(),
        Err(_) => fallback(value, debug)?,
    };
    Ok(("error".to_string(), text))
}

/// The debug form, once [`check`] proved every value it reaches safe to
/// walk; a value it cannot see into renders as its type name only.
fn fallback(value: &Value, debug: &impl Fn(&Value) -> String) -> Result<String, String> {
    match check(value, Walk::Debug) {
        Ok(()) => Ok(debug(value)),
        Err(Unsafe::Opaque) => Ok(format!("<{}>", value.type_info())),
        Err(e) => Err(format!("the script's value {e}")),
    }
}

/// Which recursive walk [`check`] vouches for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// serde's: it opens vectors, tuples, objects and options, and fails
    /// fast (without recursing) on anything else.
    Serde,
    /// Rune's debug form: it opens every container, so one [`check`]
    /// cannot see into is refused.
    Debug,
}

#[derive(Debug, PartialEq, Eq)]
enum Unsafe {
    Cyclic,
    TooDeep,
    TooLarge,
    /// A native value that may hold script values out of sight.
    Opaque,
}

impl std::fmt::Display for Unsafe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unsafe::Cyclic => write!(f, "is cyclic (it contains itself)"),
            Unsafe::TooDeep => write!(f, "is nested deeper than {MAX_DEPTH} levels"),
            Unsafe::TooLarge => write!(
                f,
                "is too large (over {MAX_NODES} elements or {MAX_BYTES} bytes of text)"
            ),
            Unsafe::Opaque => write!(f, "holds a value that cannot be inspected"),
        }
    }
}

/// Prove `value` is safe for `walk`: acyclic, at most [`MAX_DEPTH`] deep,
/// [`MAX_NODES`] big and [`MAX_BYTES`] of text.
fn check(value: &Value, walk: Walk) -> Result<(), Unsafe> {
    let mut state = Checker {
        walk,
        path: HashSet::new(),
        nodes: 0,
        bytes: 0,
    };
    state.visit(value, 0)
}

struct Checker {
    walk: Walk,
    /// The containers on the path from the root: one met again is a cycle.
    path: HashSet<usize>,
    nodes: usize,
    bytes: usize,
}

impl Checker {
    fn visit(&mut self, value: &Value, depth: usize) -> Result<(), Unsafe> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(Unsafe::TooLarge);
        }
        if depth > MAX_DEPTH {
            return Err(Unsafe::TooDeep);
        }
        let hash = value.type_hash();
        if hash == RuneString::HASH {
            let s = value
                .borrow_ref::<RuneString>()
                .map_err(|_| Unsafe::Opaque)?;
            return self.text(s.len());
        }
        if hash == Bytes::HASH {
            let b = value.borrow_ref::<Bytes>().map_err(|_| Unsafe::Opaque)?;
            return self.text(b.len());
        }
        if hash == Vec::HASH {
            let vec = value.borrow_ref::<Vec>().map_err(|_| Unsafe::Opaque)?;
            return self.children(addr(&*vec), vec.iter(), depth);
        }
        if hash == Option::<Value>::HASH {
            let opt = value
                .borrow_ref::<Option<Value>>()
                .map_err(|_| Unsafe::Opaque)?;
            return self.children(addr(&*opt), opt.iter(), depth);
        }
        if hash == Result::<Value, Value>::HASH {
            if self.walk == Walk::Serde {
                return Ok(());
            }
            let res = value
                .borrow_ref::<Result<Value, Value>>()
                .map_err(|_| Unsafe::Opaque)?;
            let inner = match &*res {
                Ok(v) | Err(v) => v,
            };
            return self.children(addr(&*res), std::iter::once(inner), depth);
        }
        let leaf = hash == Function::HASH
            || hash == super::failure::Error::HASH
            || super::process_module::leaf_types().contains(&hash)
            || super::http_module::leaf_types().contains(&hash);
        if leaf {
            return Ok(());
        }
        match value.as_type_value().map_err(|_| Unsafe::Opaque)? {
            TypeValue::Unit | TypeValue::NotTypedInline(_) | TypeValue::EmptyStruct(_) => Ok(()),
            TypeValue::Tuple(t) => self.children(addr::<OwnedTuple>(&t), t.iter(), depth),
            TypeValue::Object(o) => {
                self.text(o.keys().map(|k| k.len()).sum())?;
                self.children(addr::<Object>(&o), o.values(), depth)
            }
            TypeValue::Struct(_) | TypeValue::TupleStruct(_) if self.walk == Walk::Serde => Ok(()),
            TypeValue::Struct(s) => {
                self.children(s.data().as_ptr() as usize, s.data().iter(), depth)
            }
            TypeValue::TupleStruct(s) => {
                self.children(s.data().as_ptr() as usize, s.data().iter(), depth)
            }
            // serde refuses any other native value without looking in.
            _ if self.walk == Walk::Serde => Ok(()),
            _ => Err(Unsafe::Opaque),
        }
    }

    /// Count `len` bytes of text.
    fn text(&mut self, len: usize) -> Result<(), Unsafe> {
        self.bytes = self.bytes.saturating_add(len);
        if self.bytes > MAX_BYTES {
            return Err(Unsafe::TooLarge);
        }
        Ok(())
    }

    fn children<'v>(
        &mut self,
        at: usize,
        items: impl Iterator<Item = &'v Value>,
        depth: usize,
    ) -> Result<(), Unsafe> {
        if !self.path.insert(at) {
            return Err(Unsafe::Cyclic);
        }
        for item in items {
            self.visit(item, depth + 1)?;
        }
        self.path.remove(&at);
        Ok(())
    }
}

fn addr<T: ?Sized>(r: &T) -> usize {
    r as *const T as *const () as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec(items: std::vec::Vec<Value>) -> Value {
        let mut v = rune::alloc::Vec::new();
        for i in items {
            v.try_push(i).unwrap();
        }
        Value::vec(v).unwrap()
    }

    #[test]
    fn a_cycle_is_refused_not_walked() {
        let v = vec(vec![]);
        v.borrow_mut::<Vec>().unwrap().push(v.clone()).unwrap();
        let err = to_json(&v).unwrap_err().to_string();
        assert!(err.contains("cyclic"), "{err}");
        let (_, err) =
            render_return(v.clone(), |_| unreachable!("never debug-walked")).unwrap_err();
        assert!(err.contains("cyclic"), "{err}");
        // Break it, or the test leaks the pair.
        v.borrow_mut::<Vec>().unwrap().clear();
    }

    #[test]
    fn depth_and_sharing_are_bounded() {
        let mut v = rune::to_value(1i64).unwrap();
        for _ in 0..=MAX_DEPTH {
            v = vec(vec![v]);
        }
        assert!(to_json(&v)
            .unwrap_err()
            .to_string()
            .contains("deeper than 128"));
        // 2^25 leaves from 25 shared levels: refused, not expanded.
        let mut v = rune::to_value(1i64).unwrap();
        for _ in 0..25 {
            v = vec(vec![v.clone(), v]);
        }
        assert!(to_json(&v).unwrap_err().too_large);
        // A shared value that is no cycle is fine.
        let a = vec(vec![rune::to_value(1i64).unwrap()]);
        let b = vec(vec![a.clone(), a]);
        assert_eq!(to_json(&b).unwrap(), serde_json::json!([[1], [1]]));
    }

    /// A 1 MiB string shared 2^7 times over 7 levels is 128 MiB of text
    /// once copied: refused by its bytes, though it has few nodes — and
    /// refused for the debug fallback too, so no walk ever copies it.
    #[test]
    fn shared_text_counts_each_time_it_is_reached() {
        let big = "x".repeat(1 << 20);
        let mut v = rune::to_value(big.clone()).unwrap();
        for _ in 0..7 {
            v = vec(vec![v.clone(), v]);
        }
        let err = to_json(&v).unwrap_err();
        assert!(err.too_large, "{err}");
        let (_, err) = render_return(v, |_| unreachable!("never debug-walked")).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        // Under the cap it copies.
        let mut v = rune::to_value(big).unwrap();
        for _ in 0..5 {
            v = vec(vec![v.clone(), v]);
        }
        assert!(to_json(&v).is_ok());
    }

    #[test]
    fn object_keys_count_as_text() {
        let mut obj = Object::new();
        let key = "k".repeat(MAX_BYTES + 1);
        obj.insert(
            rune::alloc::String::try_from(key.as_str()).unwrap(),
            rune::to_value(1i64).unwrap(),
        )
        .unwrap();
        let v = rune::to_value(obj).unwrap();
        assert!(to_json(&v).unwrap_err().too_large);
    }
}
