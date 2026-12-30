//! Script values <-> JSON (#1019), over Rune's own serde support: JSON
//! `null` is `()`, an integer outside `i64` becomes a float, an object a
//! Rune object. A value JSON cannot carry (a function, a native type) has no
//! JSON form; the return line falls back to its debug form.

use rune::runtime::Value;

/// `json` as a script value.
pub(super) fn from_json(json: &serde_json::Value) -> Result<Value, String> {
    serde_json::from_value(json.clone()).map_err(|e| format!("not representable in a script: {e}"))
}

/// A script value as JSON.
pub(crate) fn to_json(value: &Value) -> Result<serde_json::Value, String> {
    serde_json::to_value(value).map_err(|e| format!("not JSON-representable: {e}"))
}

/// A script's final value, as `Ok(rendered)`, or `Err(text)` when the
/// script ended in an `Err(..)` — what a top-level `?` returns. `debug`
/// renders a value JSON cannot carry (it needs the run's VM environment).
pub(super) fn render_return(
    value: Value,
    debug: impl Fn(&Value) -> String,
) -> Result<String, String> {
    if let Ok(result) = rune::from_value::<Result<Value, Value>>(value.clone()) {
        return match result {
            Ok(inner) => Ok(render(&inner, &debug)),
            Err(err) => Err(message(&err, &debug)),
        };
    }
    Ok(render(&value, &debug))
}

/// A value as the `=> …` line shows it: `()` for unit, else JSON, else its
/// debug form.
fn render(value: &Value, debug: &impl Fn(&Value) -> String) -> String {
    match to_json(value) {
        Ok(serde_json::Value::Null) => "()".to_string(),
        Ok(json) => json.to_string(),
        Err(_) => debug(value),
    }
}

/// An `Err` payload as error text: a string as is, anything else rendered.
fn message(value: &Value, debug: &impl Fn(&Value) -> String) -> String {
    match to_json(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(json) => json.to_string(),
        Err(_) => debug(value),
    }
}
