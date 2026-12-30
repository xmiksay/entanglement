//! Human/model-facing text for the four built-in modes (#560 P12, ADR-0207
//! §9/§12): a short "what does this mode permit" summary per mode, used by
//! the surfaces that must agree on the same wording rather than each
//! inventing its own — `EngineConfig::modes_preamble` (folded once into the
//! cached system prompt, so a blocked model can explain itself) and the TUI
//! `/mode` picker + `/set` dialog.
//!
//! **Must stay static** (ADR-0207 §9): the preamble sits in the provider's
//! cached prefix, so this is a hand-written constant describing the shipped
//! rule tables in `mode/builtin/*.yml`, never derived from [`super::Mode`] at
//! runtime — a `config.yml` `modes:` tuning only *adds* rules (§5), so the
//! shipped defaults this text describes still hold for every mode.

/// `(name, one-line summary)` for the four built-ins, in the same fixed
/// order [`super::ModeTable::builtin`] parses them (research → plan → build
/// → auto) — the order every rendering below preserves.
pub const MODE_SUMMARIES: [(&str, &str); 4] = [
    (
        "research",
        "read-only investigation: read/curated exec (find, grep, rg, ls, cat, \
         head, tail, wc) allowed; write and plan authorship denied; a \
         script runs with every call inside graded the same way; everything \
         else prompts.",
    ),
    (
        "plan",
        "analyze and author a plan, no code changes: read and propose_plan \
         allowed (propose_plan writes the plan file itself); every write \
         denied; a script runs with every call inside graded the same way; \
         everything else prompts.",
    ),
    (
        "build",
        "implement changes: read/write/exec allowed; plan authorship and a \
         short destructive-command list (rm -rf /, force-push, hard reset, \
         ...) denied; a script launch and everything else prompts.",
    ),
    (
        "auto",
        "unattended run: everything runs except a destructive/publishing \
         deny list (rm -rf /, push, hard reset, publish, gh/glab creates). \
         Deletions and publishing (gh/glab ... delete, cargo yank, npm \
         unpublish, docker push, recursive rm), paths outside the root, credentialed http \
         hosts and writes of trusted scripts or skill files still ask: a \
         first call is usually refused, saying so, and repeating it yourself \
         (directly or by relaunching the script, not by a retry inside it) \
         parks a bounded approval that expires as a denial after 60s.",
    ),
];

/// The static system-prompt preamble (`EngineConfig::modes_preamble`,
/// ADR-0207 §9): what modes exist and what each permits, so the model can
/// read its own boundaries once, up front, rather than only discovering them
/// call-by-call via denials. The *current* mode is a separate, per-round
/// notice core appends itself (`mode_notice`) — this text never names it.
pub fn modes_preamble() -> String {
    modes_preamble_for(true)
}

/// [`modes_preamble`], naming `request_mode` only when the engine serves it
/// (ADR-0267). `true` renders the default bytes unchanged, so the default
/// prompt cache is unaffected; the engine builder swaps in the `false` text
/// when it would otherwise advertise a tool it does not serve.
pub fn modes_preamble_for(request_mode: bool) -> String {
    modes_preamble_with(request_mode, true)
}

/// The phrases of [`MODE_SUMMARIES`] that describe the `script` tool or its
/// script-only `http` module, and what replaces each when it is off (#1029).
/// Patched rather than restated so the two texts cannot drift.
const SCRIPT_OFF_EDITS: [(&str, &str); 4] = [
    (
        "; a script launch and everything else prompts.",
        "; everything else prompts.",
    ),
    (
        "; a script runs with every call inside graded the same way;",
        ";",
    ),
    (
        " (directly or by relaunching the script, not by a retry inside it)",
        "",
    ),
    (
        ", paths outside the root, credentialed http hosts and writes of \
         trusted scripts or skill files still ask:",
        ", paths outside the root and writes into protected folders or \
         skill files still ask:",
    ),
];

/// [`modes_preamble_for`], naming scripts only when the engine serves
/// `script` (#1029). `(true, true)` is [`modes_preamble`] byte for byte.
pub fn modes_preamble_with(request_mode: bool, script: bool) -> String {
    let switching = if request_mode {
        "Switching mode is the user's own action (/mode), or — for a narrow, \
         bounded widening — the request_mode tool."
    } else {
        "Switching mode is the user's own action (/mode)."
    };
    let mut out = format!(
        "This session runs under a permission mode that grades every tool \
         call. {switching} The four modes:"
    );
    for (name, summary) in MODE_SUMMARIES {
        let summary = if script {
            summary.to_string()
        } else {
            SCRIPT_OFF_EDITS
                .iter()
                .fold(summary.to_string(), |s, (from, to)| s.replace(from, to))
        };
        out.push_str(&format!("\n- {name}: {summary}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamble_names_every_mode_and_stays_identical_across_calls() {
        let a = modes_preamble();
        let b = modes_preamble();
        assert_eq!(a, b, "the preamble must be static (ADR-0207 §9)");
        for (name, _) in MODE_SUMMARIES {
            assert!(a.contains(name), "{a}");
        }
    }

    /// #936 removed the plan-mode plans-folder carve-out: the preamble must
    /// not invite a write the plan mode always denies.
    #[test]
    fn plan_summary_promises_no_write_allowance() {
        let a = modes_preamble();
        assert!(!a.contains(".entanglement/plans"), "{a}");
        let (_, plan) = MODE_SUMMARIES[1];
        assert!(plan.contains("every write denied"), "{plan}");
    }

    /// ADR-0267: the default preamble's opening is pinned byte for byte (it
    /// rides the cached prompt prefix); without a served `request_mode` the
    /// preamble never names the tool.
    #[test]
    fn preamble_names_request_mode_only_when_served() {
        let intro = concat!(
            "This session runs under a permission mode that grades every tool call. ",
            "Switching mode is the user's own action (/mode), or — for a narrow, bounded ",
            "widening — the request_mode tool. The four modes:",
        );
        let mut golden = intro.to_string();
        for (name, summary) in MODE_SUMMARIES {
            golden.push_str(&format!("\n- {name}: {summary}"));
        }
        assert_eq!(modes_preamble(), golden);
        assert_eq!(modes_preamble_for(true), golden);
        let off = modes_preamble_for(false);
        assert!(!off.contains("request_mode"), "{off}");
        assert!(off.starts_with(
            "This session runs under a permission mode that grades every tool call. \
             Switching mode is the user's own action (/mode). The four modes:\n- research: "
        ));
    }

    /// #1048: `research`/`plan` say scripts run there, graded call by
    /// call, and `auto` that only the model's own repeat escalates.
    #[test]
    fn summaries_describe_read_only_scripts_and_the_model_repeat() {
        for (name, summary) in &MODE_SUMMARIES[..2] {
            assert!(
                summary.contains("a script runs with every call inside graded the same way"),
                "{name}: {summary}"
            );
        }
        let (_, auto) = MODE_SUMMARIES[3];
        assert!(auto.contains("not by a retry inside it"), "{auto}");
    }

    /// #1029: without `script` the preamble names no script (nor the
    /// script-only `http` module), every edit actually lands, and the
    /// rest of each summary is kept; with it, the default bytes.
    #[test]
    fn preamble_names_scripts_only_when_served() {
        for (from, _) in SCRIPT_OFF_EDITS {
            assert!(
                MODE_SUMMARIES.iter().any(|(_, s)| s.contains(from)),
                "stale edit: {from}"
            );
        }
        assert_eq!(modes_preamble_with(true, true), modes_preamble());
        assert_eq!(modes_preamble_with(false, true), modes_preamble_for(false));
        for request_mode in [true, false] {
            let off = modes_preamble_with(request_mode, false);
            assert!(!off.contains("script"), "{off}");
            assert!(!off.contains("http"), "{off}");
            assert_eq!(off.contains("request_mode"), request_mode, "{off}");
            assert!(off.contains("- build: implement changes:"), "{off}");
            assert!(off.contains(
                "paths outside the root and writes into protected folders or skill files still ask"
            ));
        }
    }
}
