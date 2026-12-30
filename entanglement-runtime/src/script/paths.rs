//! Which names a source uses as a path root, and which names a script
//! defines at its root (#1020, ADR-0271) — read off Rune's own lexer and
//! parser, so a name in a string, a comment, a field (`x.kb`) or deeper in
//! a path (`mcp::kb::…`) never counts as a use of library `kb`.

use std::collections::BTreeSet;

use rune::ast::{self, Kind, Spanned};
use rune::parse::Parser;
use rune::SourceId;

/// Every identifier `text` uses as the root of a path: `<name>::…` at a
/// path start (or right after `crate::`), and the head of a `use <name>`.
/// A source that stops lexing counts what came before the fault: it will
/// not compile, so this only decides what it is compiled with.
pub(crate) fn path_roots(text: &str) -> BTreeSet<String> {
    let mut tokens: Vec<ast::Token> = Vec::new();
    let mut parser = Parser::new(text, SourceId::empty(), true);
    while let Ok(false) = parser.is_eof() {
        match parser.parse::<ast::Token>() {
            Ok(token) => tokens.push(token),
            Err(_) => break,
        }
    }
    let kind = |i: usize| tokens.get(i).map(|t| &t.kind);
    let mut roots = BTreeSet::new();
    for (i, token) in tokens.iter().enumerate() {
        if !matches!(token.kind, Kind::Ident(_)) {
            continue;
        }
        let before = i.checked_sub(1).and_then(kind);
        let starts_path = match before {
            // `crate::<name>::` names the root too; any other `::<name>`
            // is a segment deeper in some path.
            Some(Kind::ColonColon) => {
                matches!(i.checked_sub(2).and_then(kind), Some(Kind::Crate))
                    && !matches!(i.checked_sub(3).and_then(kind), Some(Kind::ColonColon))
            }
            Some(Kind::Dot) => false,
            _ => true,
        };
        let used =
            matches!(kind(i + 1), Some(Kind::ColonColon)) || matches!(before, Some(Kind::Use));
        if starts_path && used {
            if let Some(name) = text.get(token.span.range()) {
                roots.insert(name.to_string());
            }
        }
    }
    roots
}

/// The names `script` (a run's whole script-mode body) defines at its
/// root: its `fn`, `struct`, `enum`, `const` and `mod` items and the names
/// its `use` items bind. `Err` when it does not parse — the compile then
/// reports why, against the script alone.
pub(crate) fn root_items(script: &str) -> Result<BTreeSet<String>, ()> {
    let block = rune::parse::parse_all::<ast::EmptyBlock>(script, SourceId::empty(), true)
        .map_err(|_| ())?;
    let mut names = BTreeSet::new();
    let mut add = |span: ast::Span| {
        if let Some(name) = script.get(span.range()) {
            names.insert(name.to_string());
        }
    };
    for stmt in &block.statements {
        let ast::Stmt::Item(item, _) = stmt else {
            continue;
        };
        match item {
            ast::Item::Fn(f) => add(f.name.span()),
            ast::Item::Struct(s) => add(s.ident.span()),
            ast::Item::Enum(e) => add(e.name.span()),
            ast::Item::Const(c) => add(c.name.span()),
            ast::Item::Mod(m) => add(m.name.span()),
            ast::Item::Use(u) => use_bindings(&u.path, &mut add),
            _ => {}
        }
    }
    Ok(names)
}

/// The names a `use` path binds: its alias, else its last segment — each
/// member of a group in turn; a glob binds nothing it names.
fn use_bindings(path: &ast::ItemUsePath, add: &mut impl FnMut(ast::Span)) {
    if let Some((_, alias)) = &path.alias {
        return add(alias.span());
    }
    let last = path.segments.last().map_or(&path.first, |(_, s)| s);
    match last {
        ast::ItemUseSegment::PathSegment(ast::PathSegment::Ident(ident)) => add(ident.span()),
        ast::ItemUseSegment::Group(group) => {
            for (member, _) in group {
                use_bindings(member, add);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(text: &str) -> Vec<String> {
        path_roots(text).into_iter().collect()
    }

    /// Only a path's root counts: not a string, a comment, a field, a
    /// local, or a segment deeper in another path.
    #[test]
    fn only_a_path_root_is_a_use() {
        let text = r#"
            let kb = 1; // calls docs::x
            /* pages::y */
            let s = "search::z";
            x.field; a.b::c;
            mcp::kb::search(#{});
            crate::infra::up();
            `${tmpl::f()}`;
            use alias as al;
            git_tools::changed()
        "#;
        assert_eq!(roots(text), ["alias", "git_tools", "infra", "mcp", "tmpl"]);
        assert!(
            roots("::kb::x").is_empty(),
            "a global path's head is no local root"
        );
    }

    #[test]
    fn a_lex_fault_keeps_what_came_before() {
        assert_eq!(roots("kb::f(); \"unterminated"), ["kb"]);
    }

    #[test]
    fn root_items_names_every_binding_item() {
        let names = root_items(
            "let x = 1; fn deploy() {} struct S; enum E { A } const C = 1; mod m {}\n\
             use mcp::kb; use a::{b, c as d, *}; use q as r; impl S {}\nx",
        )
        .unwrap();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(names, ["C", "E", "S", "b", "d", "deploy", "kb", "m", "r"]);
        assert!(root_items("let x = (1 +").is_err());
    }
}
