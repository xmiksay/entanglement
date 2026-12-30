//! The `poll` tool spec (split out of `poll/mod.rs`): the default text, and
//! one with no script handle for a host that turned `script` off (#1029).

use entanglement_core::ToolSpec;

use crate::tool_names::POLL_TOOL;

/// The `poll` tool schema advertised to the model.
pub fn poll_spec() -> ToolSpec {
    poll_spec_for(true)
}

/// [`poll_spec`], naming background scripts only while `script` is served
/// (#1029); `true` is the default bytes.
pub fn poll_spec_for(script: bool) -> ToolSpec {
    let mut spec = ToolSpec::with_schema(
        POLL_TOOL,
        "Wait on a handle from a background bash job (background=true), a \
         background script (script background=true), a \
         sub-agent launched with agent (background=true), or a completed \
         operation's retained output (returned alongside a truncated call \
         result). Blocks up to timeout_secs for something to report — new \
         output or exit for a job or script, the final answer for a sub-agent \
         — then \
         returns a running/complete status plus text. A job or script poll \
         returns only \
         the output produced since the last poll (drained, so each call sees \
         only what's new; a script's terminal poll carries its final => \
         result line); a sub-agent poll returns its final answer once \
         complete and can be called again safely; a retained-output poll \
         never waits (the operation already finished) and instead pages the \
         text with offset/tail — offset (default 0) is a 0-based line index, \
         tail (default 30, matching bash's own default) is how many lines to \
         return from there, 0 meaning the rest (still byte-capped). Pass \
         kill: true to SIGKILL a job's process group, or to stop a script \
         at once, its in-flight binding call included \
         (refused for a sub-agent or retained-output handle — \
         not supported). Pass timeout_secs: 0 to block until the handle \
         reaches a terminal state. Call with no handle at all to instead list \
         this session's own pending operations — every background \
         job/script/sub-agent still outstanding, with kind, handle, launcher, \
         elapsed time, and status — followed, when any exist, by retained \
         outputs, open ask_user questions and parked approvals across this \
         session and its sub-agents.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "handle": {
                    "type": "string",
                    "description": "The handle to await: a job id from bash \
                        background=true, a script id from script background=true, an \
                        agent_id from agent background=true, or a \
                        retained-output id returned alongside a truncated call result. \
                        Omit to list this session's pending operations instead."
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Max seconds to wait this poll before returning a \
                        still-running status. Defaults to 60, capped at 600. 0 means \
                        wait indefinitely for a terminal state. Ignored for a \
                        retained-output handle, which never waits."
                },
                "kill": {
                    "type": "boolean",
                    "description": "Terminate a background job's process group \
                        before reading, or stop a background script. Refused for a sub-agent or retained-output \
                        handle. Default false."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "0-based line index to start paging a \
                        retained-output handle's text from. Default 0. Ignored for \
                        job/agent handles."
                },
                "tail": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "How many lines to return from offset for a \
                        retained-output handle (default 30). 0 returns the rest, \
                        still byte-capped. Ignored for job/agent handles."
                }
            }
        }),
    );
    if !script {
        // Only the texts naming scripts change; the schema shape is shared.
        spec.description = OFF_DESCRIPTION.into();
        let props = &mut spec.schema["properties"];
        props["handle"]["description"] = OFF_HANDLE.into();
        props["kill"]["description"] = OFF_KILL.into();
    }
    spec
}

/// The off texts (#1029): the default's, with every script mention left out.
const OFF_DESCRIPTION: &str = "Wait on a handle from a background bash job (background=true), a \
         sub-agent launched with agent (background=true), or a completed \
         operation's retained output (returned alongside a truncated call \
         result). Blocks up to timeout_secs for something to report — new \
         output or exit for a job, the final answer for a sub-agent — then \
         returns a running/complete status plus text. A job poll returns only \
         the output produced since the last poll (drained, so each call sees \
         only what's new); a sub-agent poll returns its final answer once \
         complete and can be called again safely; a retained-output poll \
         never waits (the operation already finished) and instead pages the \
         text with offset/tail — offset (default 0) is a 0-based line index, \
         tail (default 30, matching bash's own default) is how many lines to \
         return from there, 0 meaning the rest (still byte-capped). Pass \
         kill: true to SIGKILL a job's process group (refused for a sub-agent \
         or retained-output handle — not supported). Pass timeout_secs: 0 to \
         block until the handle reaches a terminal state. Call with no handle \
         at all to instead list this session's own pending operations — \
         every background job/sub-agent still outstanding, with kind, handle, \
         launcher, elapsed time, and status — followed, when any exist, by \
         retained outputs, open ask_user questions and parked approvals \
         across this session and its sub-agents.";
const OFF_HANDLE: &str = "The handle to await: a job id from bash \
                        background=true, an agent_id from agent background=true, \
                        or a retained-output id returned alongside a truncated \
                        call result. Omit to list this session's pending \
                        operations instead.";
const OFF_KILL: &str = "Terminate a background job's process group \
                        before reading. Refused for a sub-agent or retained-output \
                        handle. Default false.";

#[cfg(test)]
mod tests {
    use super::*;

    /// Off differs from on only in the three texts, none naming a script.
    #[test]
    fn off_only_drops_the_script_words() {
        let (on, off) = (poll_spec_for(true), poll_spec_for(false));
        assert_eq!(on.description, poll_spec().description);
        assert!(on.description.contains("background script"));
        let mut patched = on.clone();
        patched.description = off.description.clone();
        for key in ["handle", "kill"] {
            patched.schema["properties"][key]["description"] =
                off.schema["properties"][key]["description"].clone();
        }
        assert_eq!(format!("{patched:?}"), format!("{off:?}"));
        let word = regex::Regex::new(r"(?i)\bscript").unwrap();
        let text = format!("{} {}", off.description, off.schema);
        assert!(!word.is_match(&text), "{text}");
    }
}
