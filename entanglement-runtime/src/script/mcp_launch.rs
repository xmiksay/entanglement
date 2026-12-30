//! A script's MCP namespaces at launch (#941): a server's
//! `mcp::<server>::<tool>` functions exist only once it is connected, so the
//! launch connects the scope servers the script's text — and every script
//! library it calls (ADR-0271) — names, within half the run's budget. A server it
//! still could not reach turns the script's "missing item" compile error
//! into a hint naming `mcp_tools`, which connects it and says why.

use std::collections::BTreeSet;
use std::time::Duration;

use crate::script_ident::script_ident;
use crate::script_library::Library;
use crate::tool_runner::Dispatcher;

use super::namespaces::McpView;

/// Connect the session's scope servers a script (and the libraries it
/// calls) reaches through `mcp::<server>` — `wanted`, its
/// [`References::mcp`] — giving up after `budget`. Best effort: a server
/// that fails stays unconnected and its calls get [`explain_missing`]'s
/// hint.
pub(super) async fn connect_referenced(
    d: &Dispatcher,
    wanted: &BTreeSet<String>,
    budget: Duration,
) {
    let Some(scopes) = &d.mcp_scopes else {
        return;
    };
    if wanted.is_empty() {
        return;
    }
    let connect = scopes.connect_picked(d.mcp_scope(scopes), |name| {
        wanted.contains(ANY) || wanted.contains(&script_ident(name))
    });
    match tokio::time::timeout(budget, connect).await {
        Ok(failures) => {
            for (server, e) in failures {
                tracing::debug!("script launch: MCP server `{server}` not connected: {e:#}");
            }
        }
        Err(_) => tracing::debug!("script launch: MCP connect cut at the script's budget"),
    }
}

/// The segment a glob import (`use mcp::*`) stands for: every one.
pub(super) const ANY: &str = "*";

/// What a script's text reaches: segments, not names ([`ANY`] for a glob).
#[derive(Debug, Default)]
pub(super) struct References {
    /// The libraries it calls, through the libraries it calls too.
    pub libraries: BTreeSet<String>,
    /// The `mcp::<segment>`s it and those libraries name.
    pub mcp: BTreeSet<String>,
}

impl References {
    /// The libraries of `libs` the script reaches, in `libs`' order: Rune
    /// compiles every function it is given, so an unrelated library naming
    /// an item this run lacks (an unconnected server) would cost a needless
    /// compile and drop.
    pub(super) fn called(&self, libs: &[Library]) -> Vec<Library> {
        libs.iter()
            .filter(|l| self.libraries.contains(&l.name))
            .cloned()
            .collect()
    }
}

/// [`References`] of `script` among `libs`. A library is reached by a path
/// use of its name ([`crate::script::paths::path_roots`]) — in the script
/// or a reached library — never by a local, field, string or comment of
/// that name. The `mcp::` scan is textual: a match in a comment or string
/// only connects a server early.
pub(super) fn references(script: &str, libs: &[Library]) -> References {
    let mut found = References::default();
    found
        .mcp
        .extend(segments(script, "mcp").into_iter().map(str::to_string));
    let mut roots: Vec<std::collections::BTreeSet<String>> = vec![super::paths::path_roots(script)];
    while let Some(used) = roots.pop() {
        for lib in libs {
            if !found.libraries.contains(&lib.name) && used.contains(&lib.name) {
                found.libraries.insert(lib.name.clone());
                found.mcp.extend(
                    segments(lib.source(), "mcp")
                        .into_iter()
                        .map(str::to_string),
                );
                roots.push(lib.parsed.roots.clone());
            }
        }
    }
    found
}

/// Whether `name` occurs in `text` as a whole identifier — for a rendered
/// error's text; code is read with [`crate::script::paths`].
pub(super) fn mentions(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        !text[..at].ends_with(is_ident) && !text[at + name.len()..].starts_with(is_ident)
    })
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Every segment following `<ns>::` in `text`, where `ns` (or a name a
/// `use <ns> as <alias>` gave it) starts a path — a `use` group's members
/// too (`use mcp::{a, b as c}`), and [`ANY`] for a glob (`<ns>::*`).
fn segments<'a>(text: &'a str, ns: &str) -> Vec<&'a str> {
    let mut roots = vec![ns.to_string()];
    roots.extend(aliases(text, ns));
    let mut out = Vec::new();
    for root in &roots {
        let pat = format!("{root}::");
        for (at, m) in text.match_indices(&pat) {
            if text[..at].ends_with(is_ident) {
                continue;
            }
            let rest = text[at + m.len()..].trim_start();
            if rest.starts_with('*') {
                out.push(ANY);
            } else if let Some(group) = rest.strip_prefix('{') {
                out.extend(group_heads(group));
            } else if let Some(seg) = leading_ident(rest) {
                out.push(seg);
            }
        }
    }
    out
}

/// The leading identifier of `text`, if it starts with one.
fn leading_ident(text: &str) -> Option<&str> {
    let end = text.find(|c: char| !is_ident(c)).unwrap_or(text.len());
    (end > 0).then(|| &text[..end])
}

/// The first segment of each member of a `use` group whose `{` has been
/// consumed: `a, b::c, d as e }` → `a`, `b`, `d`; a member `*` → [`ANY`].
fn group_heads(group: &str) -> Vec<&str> {
    let mut depth = 0usize;
    let mut start = 0;
    let mut heads = Vec::new();
    for (i, c) in group.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => {
                heads.extend(member_head(&group[start..i]));
                return heads;
            }
            '}' => depth -= 1,
            ',' if depth == 0 => {
                heads.extend(member_head(&group[start..i]));
                start = i + 1;
            }
            _ => {}
        }
    }
    heads
}

fn member_head(member: &str) -> Option<&str> {
    let member = member.trim_start();
    if member.starts_with('*') {
        return Some(ANY);
    }
    leading_ident(member)
}

/// The names `use <ns> as <alias>;` binds `ns` to in `text`.
fn aliases(text: &str, ns: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (at, _) in text.match_indices("use ") {
        if text[..at].ends_with(is_ident) {
            continue;
        }
        let mut words = text[at + 4..].split_whitespace();
        if words.next() == Some(ns) && words.next() == Some("as") {
            if let Some(alias) = words.next().and_then(leading_ident) {
                out.push(alias.to_string());
            }
        }
    }
    out
}

/// `err` with a hint appended when it names a missing `mcp::<segment>`
/// item with no connected server behind it, or the removed `skill::`
/// namespace; any other error comes back unchanged.
pub(super) fn explain_missing(err: String, mcp: &McpView) -> String {
    // The item a "Missing item" names, from its root: `mcp::skill::t` is
    // an MCP server named `skill`, not the removed namespace.
    let removed_skill = err.lines().any(|l| {
        l.split_once("Missing item ")
            .is_some_and(|(_, item)| item.trim_start_matches("{root}::").starts_with("skill::"))
    });
    if removed_skill {
        return format!(
            "{err}\nthe `skill::<skill>::<fn>` namespace is gone (0.9): call a script library \
             by its own name, `<library>::<fn>(...)` — list_skills lists the libraries"
        );
    }
    let Some(seg) = missing_segment(&err) else {
        return err;
    };
    if mcp.connected_segment(&seg) {
        // A wrong tool name on a connected server: the binding hint's job.
        return err;
    }
    let hint = match mcp.servers.iter().find(|s| script_ident(s) == seg) {
        Some(server) => format!(
            "MCP server `{server}` is not connected, so `mcp::{seg}` does not exist — this \
             launch could not connect it; mcp_tools {{\"name\": \"{server}\"}} connects it (or \
             says why it cannot), then run the script again"
        ),
        None => {
            format!("no MCP server maps to `mcp::{seg}` — list_mcp shows the session's servers")
        }
    };
    format!("{err}\n{hint}")
}

/// The server segment of the first unresolved `mcp::…` item in `err`'s
/// "Missing item" lines.
fn missing_segment(err: &str) -> Option<String> {
    err.lines()
        .filter(|l| l.contains("Missing item"))
        .find_map(|l| segments(l, "mcp").first().map(|s| s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib(name: &str, source: &str) -> Library {
        crate::script_library::Library::for_test(name, source)
    }

    /// #1019: a grouped, aliased or glob `use` reaches what it names.
    #[test]
    fn use_trees_count_as_references() {
        let text = "use mcp::{gh, kb as k, nested::{x}};";
        assert_eq!(segments(text, "mcp"), ["gh", "kb", "nested"]);
        assert_eq!(segments("use mcp::*;", "mcp"), [ANY]);
        assert_eq!(segments("use mcp::{a, *};", "mcp"), ["a", ANY]);
        let aliased = "use mcp as m;\nm::docs::read(#{}).await";
        assert_eq!(segments(aliased, "mcp"), ["docs"]);
        let libs = [lib("kb", "pub fn g() { mcp::docs::read(#{}) }")];
        let found = references("use kb::g;\ng()", &libs);
        assert!(found.mcp.contains("docs"), "{found:?}");
        let found = references("use kb::*;", &libs);
        assert!(found.libraries.contains("kb"), "{found:?}");
        assert!(references("kbx::g(); x.kb2", &libs).libraries.is_empty());
    }

    #[test]
    fn segments_take_path_starts_only() {
        let text = "mcp::gh::search(); xmcp::no::x(); a.mcp::nope; mcp::my_kb::read(); mcp::";
        assert_eq!(segments(text, "mcp"), ["gh", "nope", "my_kb"]);
    }

    /// #1020: only a path use of a library's name reaches it — a local, a
    /// field, a string, a comment or an MCP server of that name does not.
    #[test]
    fn only_a_path_use_reaches_a_library() {
        let libs = [lib("kb", "pub fn g() { 1 }")];
        let script = r#"let kb = 1; x.kb; "kb::x"; // kb::y
            mcp::kb::search(#{})"#;
        let found = references(script, &libs);
        assert!(found.libraries.is_empty(), "{found:?}");
        assert!(found.mcp.contains("kb"), "{found:?}");
        assert!(found.called(&libs).is_empty());
        let found = references("use kb as k; k::g()", &libs);
        assert_eq!(found.called(&libs).len(), 1, "{found:?}");
    }

    /// A library's MCP calls count — through a library calling another,
    /// once each — and an uncalled library's never do.
    #[test]
    fn referenced_mcp_follows_called_libraries() {
        let libs = [
            lib("git_tools", "pub fn f() { kb::g() + mcp::gh::search(#{}) }"),
            lib("kb", "pub fn g() { mcp::docs::read(#{}) + git_tools::f() }"),
            lib("unused", "pub fn h() { mcp::other::x(#{}) }"),
        ];
        let found = references("git_tools::f() + mcp::a_b::t(#{})", &libs);
        let mcp: Vec<&str> = found.mcp.iter().map(String::as_str).collect();
        assert_eq!(mcp, ["a_b", "docs", "gh"]);
        let libraries: Vec<&str> = found.libraries.iter().map(String::as_str).collect();
        assert_eq!(libraries, ["git_tools", "kb"]);
    }

    /// #1020: the 0.8 namespace is refused with a pointer to its successor.
    #[test]
    fn the_removed_skill_namespace_gets_its_hint() {
        let msg = explain_missing(missing("skill::git::log(1)"), &view(&[], &[]));
        assert!(
            msg.contains("`skill::<skill>::<fn>` namespace is gone"),
            "{msg}"
        );
    }

    /// An MCP server named `skill` is no use of the removed namespace.
    #[test]
    fn an_mcp_server_named_skill_gets_the_mcp_hint() {
        let msg = explain_missing(missing("mcp::skill::t(#{})"), &view(&[], &[]));
        assert!(!msg.contains("namespace is gone"), "{msg}");
        assert!(msg.contains("no MCP server maps to `mcp::skill`"), "{msg}");
    }

    fn view(servers: &[&str], connected: &[&str]) -> McpView {
        McpView::for_test(servers, connected)
    }

    /// The compile error a script naming `mcp::kb::search` gets with no
    /// `kb` module in its context.
    fn missing(script: &str) -> String {
        crate::script::eval_for_test(script).unwrap_err()
    }

    #[test]
    fn an_unconnected_server_gets_the_mcp_tools_hint() {
        let msg = explain_missing(missing("mcp::my_kb::search(#{})"), &view(&["my-kb"], &[]));
        assert!(msg.contains("MCP server `my-kb` is not connected"), "{msg}");
        assert!(msg.contains(r#"mcp_tools {"name": "my-kb"}"#), "{msg}");
    }

    #[test]
    fn an_unknown_segment_points_at_list_mcp() {
        let msg = explain_missing(missing("mcp::nope::x(#{})"), &view(&["kb"], &[]));
        assert!(msg.contains("no MCP server maps to `mcp::nope`"), "{msg}");
    }

    #[test]
    fn other_errors_pass_through() {
        let err = missing("nope()");
        assert_eq!(explain_missing(err.clone(), &view(&["kb"], &[])), err);
        // A connected server's wrong tool is the binding hint's job.
        let err = missing("mcp::kb::x(#{})");
        assert_eq!(explain_missing(err.clone(), &view(&["kb"], &["kb"])), err);
    }
}
