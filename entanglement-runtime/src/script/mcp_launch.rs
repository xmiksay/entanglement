//! A script's MCP namespaces at launch (#941): a server's
//! `mcp::<server>::<tool>` functions exist only once it is connected, so the
//! launch connects the scope servers the script's text — and the `lib.rhai`
//! of every skill it calls — names, within half the run's budget. A server it
//! still could not reach turns the script's "module/function not found"
//! error into a hint naming `mcp_tools`, which connects it and says why.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use rhai::{EvalAltResult, Position};

use crate::rhai_ident::rhai_ident;
use crate::skills::SkillRegistry;
use crate::tool_runner::Dispatcher;

use super::namespaces::McpView;

/// Connect the session's scope servers `script` (and the skill libs it
/// calls) reaches through `mcp::<server>`, giving up after `budget`. Best
/// effort: a server that fails stays unconnected and its calls get
/// [`explain_missing`]'s hint.
pub(super) async fn connect_referenced(
    d: &Dispatcher,
    script: &str,
    skills: &SkillRegistry,
    budget: Duration,
) {
    let Some(scopes) = &d.mcp_scopes else {
        return;
    };
    let wanted = referenced_mcp(script, skills);
    if wanted.is_empty() {
        return;
    }
    let connect = scopes.connect_picked(&d.session, |name| wanted.contains(&rhai_ident(name)));
    match tokio::time::timeout(budget, connect).await {
        Ok(failures) => {
            for (server, e) in failures {
                tracing::debug!("script launch: MCP server `{server}` not connected: {e:#}");
            }
        }
        Err(_) => tracing::debug!("script launch: MCP connect cut at the script's budget"),
    }
}

/// The `mcp::<segment>` segments `script` names, following its
/// `skill::<skill>` calls into those skills' libs (and theirs). A text scan:
/// a match in a comment or string only connects a server early.
fn referenced_mcp(script: &str, skills: &SkillRegistry) -> BTreeSet<String> {
    let mut mcp = BTreeSet::new();
    let mut seen_skills = BTreeSet::new();
    let mut texts: Vec<Arc<str>> = vec![script.into()];
    while let Some(text) = texts.pop() {
        mcp.extend(segments(&text, "mcp").into_iter().map(str::to_string));
        for seg in segments(&text, "skill") {
            if !seen_skills.insert(seg.to_string()) {
                continue;
            }
            let libs = skills
                .iter()
                .filter(|s| rhai_ident(&s.name) == seg)
                .filter_map(|s| s.lib.as_ref());
            texts.extend(libs.map(|lib| lib.source.clone()));
        }
    }
    mcp
}

/// Every identifier following `<ns>::` in `text`, where `ns` starts a path.
fn segments<'a>(text: &'a str, ns: &str) -> Vec<&'a str> {
    let pat = format!("{ns}::");
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(&pat)
        .filter(|(at, _)| !text[..*at].ends_with(is_ident))
        .filter_map(|(at, m)| {
            let rest = &text[at + m.len()..];
            let end = rest.find(|c: char| !is_ident(c)).unwrap_or(rest.len());
            (end > 0).then(|| &rest[..end])
        })
        .collect()
}

/// `err` with a hint appended when it is an `mcp::<segment>` path with no
/// connected server behind it; any other error comes back unchanged.
pub(super) fn explain_missing(err: Box<EvalAltResult>, mcp: &McpView) -> Box<EvalAltResult> {
    let Some(seg) = missing_segment(&err) else {
        return err;
    };
    if mcp.connected_segment(&seg) {
        // A wrong tool name on a connected server: the binding hint's job.
        return err;
    }
    let hint = match mcp.servers.iter().find(|s| rhai_ident(s) == seg) {
        Some(server) => format!(
            "MCP server `{server}` is not connected, so `mcp::{seg}` does not exist — this \
             launch could not connect it; mcp_tools {{\"name\": \"{server}\"}} connects it (or \
             says why it cannot), then run the script again"
        ),
        None => {
            format!("no MCP server maps to `mcp::{seg}` — list_mcp shows the session's servers")
        }
    };
    Box::new(EvalAltResult::ErrorRuntime(
        format!("{err}\n{hint}").into(),
        Position::NONE,
    ))
}

/// The server segment of an unresolved `mcp::…` path in `err`: a missing
/// `mcp` root module (no server connected at all) or a function not found
/// under it.
fn missing_segment(err: &EvalAltResult) -> Option<String> {
    let path = match err {
        EvalAltResult::ErrorModuleNotFound(path, _)
        | EvalAltResult::ErrorFunctionNotFound(path, _) => path,
        EvalAltResult::ErrorInFunctionCall(.., inner, _) => return missing_segment(inner),
        _ => return None,
    };
    segments(path, "mcp").first().map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{lib_rhai, SkillMeta};

    fn skill(name: &str, lib: &str) -> SkillMeta {
        SkillMeta {
            name: name.into(),
            description: "d".into(),
            root_dir: None,
            body: String::new(),
            lib: Some(lib_rhai::compile(name, lib).unwrap()),
        }
    }

    #[test]
    fn segments_take_path_starts_only() {
        let text = "mcp::gh::search(); xmcp::no::x(); a.mcp::nope; mcp::my_kb::read(); mcp::";
        assert_eq!(segments(text, "mcp"), ["gh", "nope", "my_kb"]);
    }

    /// A skill lib's MCP calls count — through a lib calling another lib,
    /// once each — and an uncalled skill's never do.
    #[test]
    fn referenced_mcp_follows_called_skill_libs() {
        let mut skills = SkillRegistry::default();
        skills.insert(skill(
            "git-tools",
            "fn f() { skill::kb::g() + mcp::gh::search() }",
        ));
        skills.insert(skill(
            "kb",
            "fn g() { mcp::docs::read() + skill::git_tools::f() }",
        ));
        skills.insert(skill("unused", "fn h() { mcp::other::x() }"));
        let found = referenced_mcp("skill::git_tools::f() + mcp::a_b::t()", &skills);
        let found: Vec<&str> = found.iter().map(String::as_str).collect();
        assert_eq!(found, ["a_b", "docs", "gh"]);
    }

    fn view(servers: &[&str], connected: &[&str]) -> McpView {
        McpView::for_test(servers, connected)
    }

    fn run(script: &str) -> Box<EvalAltResult> {
        rhai::Engine::new_raw().eval::<()>(script).unwrap_err()
    }

    #[test]
    fn an_unconnected_server_gets_the_mcp_tools_hint() {
        let err = explain_missing(run("mcp::my_kb::search()"), &view(&["my-kb"], &[]));
        let msg = err.to_string();
        assert!(msg.contains("MCP server `my-kb` is not connected"), "{msg}");
        assert!(msg.contains(r#"mcp_tools {"name": "my-kb"}"#), "{msg}");
    }

    /// With another server's `mcp::` module registered, rhai reports the
    /// missing one as a function not found — still the hint's case.
    #[test]
    fn the_hint_also_covers_a_missing_server_beside_a_connected_one() {
        let mut engine = rhai::Engine::new_raw();
        let mut gh = rhai::Module::new();
        gh.set_native_fn("search", || Ok("hit".to_string()));
        engine.register_static_module("mcp::gh", gh.into());
        let err = engine.eval::<()>("mcp::kb::search()").unwrap_err();
        let msg = explain_missing(err, &view(&["gh", "kb"], &["gh"])).to_string();
        assert!(msg.contains(r#"mcp_tools {"name": "kb"}"#), "{msg}");
    }

    #[test]
    fn an_unknown_segment_points_at_list_mcp() {
        let msg = explain_missing(run("mcp::nope::x()"), &view(&["kb"], &[])).to_string();
        assert!(msg.contains("no MCP server maps to `mcp::nope`"), "{msg}");
    }

    #[test]
    fn other_errors_pass_through() {
        let err = explain_missing(run("nope()"), &view(&["kb"], &[]));
        assert!(matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)));
        // A connected server's wrong tool is the binding hint's job.
        let err = explain_missing(run("mcp::kb::x()"), &view(&["kb"], &["kb"]));
        assert!(matches!(*err, EvalAltResult::ErrorModuleNotFound(..)));
    }
}
