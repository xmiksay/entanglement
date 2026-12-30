//! #1021 (ADR-0272): no Rune type in `entanglement-runtime`'s public API,
//! and `rune` is not re-exported — an embedder reaches scripts through
//! data and Rust closures (`binding_set`, `script_library`), so the crate's
//! semver never follows Rune's.
//!
//! A source scan, deliberately strict: every unrestricted `pub` item, field
//! or re-export (a `pub(crate)`/`pub(super)` one is not API) — with the
//! attributes above it — must not name `rune`/`rune_modules`, an
//! identifier its file imports from them, or a type alias (any visibility,
//! anywhere in the crate) that does; and no Rune trait is implemented for a
//! `pub` type. An item that needs a Rune type is `pub(crate)` or narrower.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What one file's scan needs to know about the whole crate.
#[derive(Default)]
struct Crate {
    /// Type aliases whose target names Rune (`type Handler = rune::Value;`).
    aliases: BTreeSet<String>,
    /// Every `pub` type's name.
    pub_types: BTreeSet<String>,
}

impl Crate {
    fn of(sources: &[String]) -> Self {
        let mut facts = Crate::default();
        for source in sources {
            facts.pub_types.extend(pub_types(source));
        }
        // To a fixpoint: an alias of an alias names Rune too.
        loop {
            let before = facts.aliases.len();
            for source in sources {
                let imported = rune_imports(source);
                for line in source.lines() {
                    let Some((name, target)) = alias(line) else {
                        continue;
                    };
                    if names_rune(target, &imported, &facts.aliases) {
                        facts.aliases.insert(name.to_string());
                    }
                }
            }
            if facts.aliases.len() == before {
                return facts;
            }
        }
    }
}

/// `(name, target)` of a `type Name = Target;` line, whatever its
/// visibility.
fn alias(line: &str) -> Option<(&str, &str)> {
    let t = line.trim_start();
    let t = t.strip_prefix("pub").map_or(t, |rest| {
        let rest = rest.trim_start();
        match rest.strip_prefix('(') {
            Some(r) => r
                .split_once(')')
                .map_or(rest, |(_, after)| after.trim_start()),
            None => rest,
        }
    });
    let (name, target) = t.strip_prefix("type ")?.split_once('=')?;
    let name = name.split(['<', ' ']).next()?.trim();
    Some((name, target.trim_end().trim_end_matches(';')))
}

/// The names of `source`'s unrestricted `pub` types.
fn pub_types(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in source.lines() {
        let Some(rest) = line.trim_start().strip_prefix("pub ") else {
            continue;
        };
        for kind in ["struct ", "enum ", "type ", "trait ", "union "] {
            if let Some(name) = rest.strip_prefix(kind) {
                let end = name
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(name.len());
                out.push(name[..end].to_string());
            }
        }
    }
    out
}

/// Every Rune violation in `source`, with its line number: an unrestricted
/// `pub` declaration (the text from its attributes to its first `{` or `;`)
/// that names Rune, and an `impl <Rune trait> for <pub type>`.
fn violations(source: &str, facts: &Crate) -> Vec<(usize, String)> {
    let imported = rune_imports(source);
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some((tr, ty)) = rune_impl(trimmed) {
            if names_rune(tr, &imported, &facts.aliases) && facts.pub_types.contains(ty) {
                out.push((i + 1, trimmed.to_string()));
            }
            continue;
        }
        if !trimmed.starts_with("pub ") {
            continue;
        }
        let mut decl = attributes(&lines[..i]);
        // To its body or `;` — or, for a field, its `,` outside any `(…)`.
        let mut depth = 0i32;
        let mut body = String::new();
        for next in &lines[i..] {
            body.push_str(next);
            body.push('\n');
            depth += next.matches('(').count() as i32 - next.matches(')').count() as i32;
            let field_end = depth == 0 && next.trim_end().ends_with(',');
            if next.contains('{') || next.contains(';') || field_end {
                break;
            }
        }
        decl.push_str(body.split(['{', ';']).next().unwrap_or_default());
        if names_rune(&decl, &imported, &facts.aliases) {
            out.push((i + 1, trimmed.to_string()));
        }
    }
    out
}

/// The attribute lines (`#[derive(…)]`, `#[rune(…)]`, multi-line ones
/// included) right above a declaration — doc comments skipped, never
/// scanned (prose may say "rune").
fn attributes(above: &[&str]) -> String {
    let mut attrs = Vec::new();
    let mut open = false;
    for line in above.iter().rev() {
        let t = line.trim();
        if t.starts_with("//") && !open {
            continue;
        }
        let attr_line = t.starts_with("#[");
        let attr_tail = t.ends_with(")]") || t.ends_with(']');
        if attr_line || attr_tail || open {
            attrs.push(t);
            // Inside a multi-line attribute until its `#[` line.
            open = !attr_line;
            continue;
        }
        break;
    }
    attrs.reverse();
    attrs.join("\n") + "\n"
}

/// `(trait, self type)` of an `impl Trait for Type` line.
fn rune_impl(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("impl")?;
    // Past `impl<…>` generics.
    let rest = match rest.strip_prefix('<') {
        Some(r) => &r[r.find('>')? + 1..],
        None => rest,
    };
    let (tr, ty) = rest.split_once(" for ")?;
    let ty = ty.trim();
    let end = ty
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(ty.len());
    Some((tr.trim(), &ty[..end]))
}

/// Whether `decl` names `rune`/`rune_modules`, an unqualified `imported`
/// identifier (`serde_json::Value` is not Rune's `Value`), or a Rune
/// `alias` unqualified or through a crate-local path.
fn names_rune(decl: &str, imported: &BTreeSet<String>, aliases: &BTreeSet<String>) -> bool {
    let bytes = decl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &decl[start..i];
            let qualified = decl[..start].ends_with("::");
            if word == "rune" || word == "rune_modules" {
                return true;
            }
            if !qualified && imported.contains(word) {
                return true;
            }
            let local =
                !qualified || ["crate", "super", "self"].contains(&path_root(&decl[..start]));
            if local && aliases.contains(word) {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

/// The first segment of the `a::b::` path `before` ends with.
fn path_root(before: &str) -> &str {
    let start = before
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .map_or(0, |at| at + 1);
    before[start..].split("::").next().unwrap_or("")
}

/// The names a file's `use rune…::…;` items bring into scope.
fn rune_imports(source: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = source;
    while let Some(at) = rest.find("use rune") {
        let tail = &rest[at..];
        let end = tail.find(';').unwrap_or(tail.len());
        let body = &tail[..end];
        for part in body.split([',', '{', '}', ':']) {
            let part = part.trim();
            // `X as Y` brings `Y`; `self` brings the module's last segment.
            let name = part.rsplit(' ').next().unwrap_or(part);
            if !name.is_empty() && name != "self" && !name.starts_with("use") {
                out.insert(name.to_string());
            }
        }
        rest = &tail[end..];
    }
    out.remove("rune");
    out.remove("rune_modules");
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("readable src dir") {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_rune_type_in_the_public_api() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    // No vacuous pass: the engine's own Rune code must be among the scan.
    assert!(
        files.iter().any(|f| f.ends_with("script/embedder.rs")),
        "the scan reached no Rune code under {}",
        src.display()
    );
    let sources: Vec<String> = files
        .iter()
        .map(|f| std::fs::read_to_string(f).expect("readable source"))
        .collect();
    let facts = Crate::of(&sources);
    let mut found = Vec::new();
    for (file, source) in files.iter().zip(&sources) {
        for (line, decl) in violations(source, &facts) {
            found.push(format!("{}:{line}: {decl}", file.display()));
        }
    }
    assert!(
        found.is_empty(),
        "Rune in the public API (ADR-0272) — make these pub(crate) or narrower:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_scan_catches_rune_in_a_pub_item_and_ignores_restricted_and_qualified_ones() {
    let src = "use rune::runtime::Value;\nuse rune::{Module as M, ContextError};\n\
               pub fn bad(v: Value) {}\npub struct S {\n    pub m: M,\n}\n\
               pub type T = rune::Unit;\npub use rune::Vm;\n\
               pub fn split(\n    a: u8,\n) -> ContextError {}\n\
               pub(crate) fn fine(v: Value) {}\npub fn json(v: serde_json::Value) {}\n\
               pub fn runes(n: usize) {}\n";
    let facts = Crate::of(&[src.to_string()]);
    let lines: Vec<usize> = violations(src, &facts)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(lines, [3, 5, 7, 8, 9]);
}

#[test]
fn the_scan_catches_rune_derives_impls_and_private_aliases() {
    let src = "use rune::Any;\n\
               /// Docs may say rune.\n#[derive(Debug, Any)]\npub struct Derived;\n\
               #[derive(\n    Clone,\n    rune::Any,\n)]\npub enum MultiLine { A }\n\
               #[derive(Debug, Clone)]\npub struct Plain;\n\
               impl rune::Any for Plain {}\nimpl Any for Hidden {}\nstruct Hidden;\n\
               impl<T> Any for Plain2<T> {}\npub struct Plain2<T>(T);\n\
               type Handler = rune::runtime::Value;\ntype Again = Handler;\n\
               pub fn aliased(h: Handler) {}\npub fn twice(h: Again) {}\n\
               pub fn local(h: super::Handler) {}\npub fn other(h: other_crate::Handler) {}\n\
               pub fn plain(n: usize) {}\n";
    let facts = Crate::of(&[src.to_string()]);
    let found: Vec<usize> = violations(src, &facts)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    // The derive (4), the multi-line derive (9), the impls on pub types
    // (12, 15), the aliases at any depth (19, 20) and through a local path
    // (21) — not the plain derive, the private type's impl, a foreign
    // crate's same-named type or doc prose.
    assert_eq!(found, [4, 9, 12, 15, 19, 20, 21]);
}
