//! #1021 (ADR-0272): no Rune type in `entanglement-runtime`'s public API,
//! and `rune` is not re-exported — an embedder reaches scripts through
//! data and Rust closures (`binding_set`, `script_library`), so the crate's
//! semver never follows Rune's.
//!
//! A source scan, deliberately strict: every unrestricted `pub` item, field
//! or re-export (a `pub(crate)`/`pub(super)` one is not API) must not name
//! `rune`/`rune_modules` or an identifier its file imports from them. An
//! item that needs a Rune type is `pub(crate)` or narrower.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Every unrestricted `pub` declaration of `source` that names Rune: the
/// text from `pub ` to its first `{` or `;`, with its line number.
fn violations(source: &str) -> Vec<(usize, String)> {
    let imported = rune_imports(source);
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("pub ") {
            continue;
        }
        // To its body or `;` — or, for a field, its `,` outside any `(…)`.
        let (mut decl, mut depth) = (String::new(), 0i32);
        for next in &lines[i..] {
            decl.push_str(next);
            decl.push('\n');
            depth += next.matches('(').count() as i32 - next.matches(')').count() as i32;
            let field_end = depth == 0 && next.trim_end().ends_with(',');
            if next.contains('{') || next.contains(';') || field_end {
                break;
            }
        }
        let decl = decl.split(['{', ';']).next().unwrap_or_default();
        if names_rune(decl, &imported) {
            out.push((i + 1, trimmed.to_string()));
        }
    }
    out
}

/// Whether `decl` names `rune`/`rune_modules` or an unqualified `imported`
/// identifier (`serde_json::Value` is not Rune's `Value`).
fn names_rune(decl: &str, imported: &BTreeSet<String>) -> bool {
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
        } else {
            i += 1;
        }
    }
    false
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
    let mut found = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).expect("readable source");
        for (line, decl) in violations(&source) {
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
    let lines: Vec<usize> = violations(src).into_iter().map(|(l, _)| l).collect();
    assert_eq!(lines, [3, 5, 7, 8, 9]);
}
