use super::*;

fn ladder(modes: &[&str]) -> Vec<String> {
    modes.iter().map(|m| m.to_string()).collect()
}

#[test]
fn spec_names_the_two_real_widening_targets() {
    let spec = request_mode_spec();
    assert_eq!(spec.name, REQUEST_MODE_TOOL);
    let enum_vals = spec.schema["properties"]["mode"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(enum_vals, &["plan", "build"]);
}

/// The default spec rides every default engine's cached prompt prefix: the
/// one formatter (ADR-0267) must render it byte for byte as before.
#[test]
fn the_built_in_spec_is_pinned() {
    let spec = request_mode_spec();
    assert_eq!(
        spec.description,
        "Ask the user to widen this session's permission mode when a tool you need is \
         blocked. Only widens: research -> plan, research -> build, plan -> build. Never \
         targets auto, and is refused outright while already in auto mode — an unattended \
         run cannot grant itself more authority. The user approves or rejects; to narrow \
         the mode instead, that's the user's own action via /mode, not something to request."
    );
    assert_eq!(
        spec.schema,
        serde_json::json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["plan", "build"],
                    "description": "The mode to request switching to."
                },
                "reason": {
                    "type": "string",
                    "description": "Why this mode is needed right now."
                }
            },
            "required": ["mode", "reason"]
        })
    );
}

#[test]
fn parse_target_mode_reads_the_mode_field() {
    assert_eq!(
        parse_target_mode(r#"{"mode":"build","reason":"need to write"}"#).as_deref(),
        Some("build")
    );
    assert_eq!(parse_target_mode(r#"{"reason":"x"}"#), None);
    assert_eq!(parse_target_mode("not json"), None);
}

#[test]
fn widening_table_allows_exactly_the_three_documented_pairs() {
    let builtin = ladder(&BUILTIN_LADDER);
    let widens = |from, to| widens(&builtin, from, to);
    assert!(widens("research", "plan"));
    assert!(widens("research", "build"));
    assert!(widens("plan", "build"));
    // Everything else — narrowing, same-mode, sideways, or unknown — does
    // not widen.
    assert!(!widens("build", "plan"));
    assert!(!widens("plan", "research"));
    assert!(!widens("build", "research"));
    assert!(!widens("build", "build"));
    assert!(!widens("research", "research"));
    assert!(!widens("research", "auto"));
    assert!(!widens("bogus", "build"));
}

/// ADR-0267: an explicitly empty ladder compares nothing, as in core —
/// fail closed, never "the built-in one".
#[test]
fn an_empty_ladder_widens_nothing() {
    for (from, to) in [
        ("research", "plan"),
        ("research", "build"),
        ("plan", "build"),
    ] {
        assert!(!widens(&[], from, to), "{from} -> {to}");
    }
}

/// ADR-0267: a custom ladder decides, not the built-in one.
#[test]
fn widening_follows_a_custom_ladder() {
    let custom = ladder(&["build", "plan", "review", "auto"]);
    // Narrowing on the built-in ladder, widening on this one.
    assert!(widens(&custom, "build", "plan"));
    assert!(widens(&custom, "plan", "review"));
    // Widening on the built-in ladder, narrowing on this one.
    assert!(!widens(&custom, "plan", "build"));
    // `research` is off this ladder; `auto` is never a target.
    assert!(!widens(&custom, "research", "plan"));
    assert!(!widens(&custom, "review", "auto"));
}

#[test]
fn the_spec_lists_a_custom_ladders_targets() {
    let builtin = format!("{:?}", request_mode_spec());
    assert_eq!(
        format!("{:?}", request_mode_spec_for(&ladder(&BUILTIN_LADDER))),
        format!("Some({builtin})")
    );
    let spec = request_mode_spec_for(&ladder(&["read", "write", "review", "auto"]))
        .expect("read/write/review widen");
    assert_eq!(spec.name, REQUEST_MODE_TOOL);
    assert_eq!(
        spec.schema["properties"]["mode"]["enum"],
        serde_json::json!(["write", "review"])
    );
    assert!(
        spec.description
            .contains("Only widens: read -> write, read -> review, write -> review."),
        "{}",
        spec.description
    );
    // The custom text keeps the built-in's every clause.
    assert!(spec
        .description
        .contains("an unattended run cannot grant itself more authority"));
}

/// ADR-0267: a ladder with nothing to widen into has no spec — the tool is
/// then neither advertised nor served.
#[test]
fn a_ladder_without_widening_targets_has_no_spec() {
    for modes in [&["build", "auto"][..], &["ro"], &[], &["auto", "auto"]] {
        assert!(request_mode_spec_for(&ladder(modes)).is_none(), "{modes:?}");
    }
}

/// ADR-0267: a mode listed twice ranks by its first position, as in core —
/// never a same-mode pair, never a pair that narrows by first position.
#[test]
fn a_duplicate_mode_ranks_by_its_first_position() {
    let dup = ladder(&["research", "plan", "research"]);
    assert_eq!(widening_pairs(&dup), vec![("research", "plan")]);
    assert!(widens(&dup, "research", "plan"));
    assert!(!widens(&dup, "research", "research"));
    assert!(!widens(&dup, "plan", "research"));
    let spec = request_mode_spec_for(&dup).expect("research -> plan widens");
    assert_eq!(
        spec.schema["properties"]["mode"]["enum"],
        serde_json::json!(["plan"])
    );
    assert!(request_mode_spec_for(&ladder(&["ro", "ro"])).is_none());
}

#[test]
fn offers_reads_the_served_targets() {
    let builtin = ServedRequestMode::builtin();
    assert!(builtin.offers("plan"));
    assert!(builtin.offers("build"));
    assert!(!builtin.offers("research"));
    assert_eq!(
        format!("{:?}", builtin.spec()),
        format!("{:?}", request_mode_spec())
    );
    let custom = ServedRequestMode::for_ladder(&ladder(&["plan", "build", "auto"])).unwrap();
    assert!(!custom.offers("plan"));
    assert!(custom.offers("build"));
    // The typed targets are the advertised enum, never a second source.
    let dup = ServedRequestMode::for_ladder(&ladder(&["ro", "rw", "ro", "admin"])).unwrap();
    assert_eq!(
        dup.spec().schema["properties"]["mode"]["enum"],
        serde_json::json!(["rw", "admin"])
    );
    assert!(dup.offers("rw") && dup.offers("admin") && !dup.offers("ro"));
}

/// A ladder without `auto` has no `auto` to warn about, so its description
/// never mentions it; one with `auto` keeps the built-in clause.
#[test]
fn the_auto_clause_follows_the_ladder() {
    let without = request_mode_spec_for(&ladder(&["read", "write", "review"]))
        .expect("read/write/review widen");
    assert!(
        !without.description.contains("auto"),
        "{}",
        without.description
    );
    assert!(
        without.description.contains(
            "Only widens: read -> write, read -> review, write -> review. The user approves"
        ),
        "{}",
        without.description
    );
    let with = request_mode_spec_for(&ladder(&["read", "write", "auto"])).unwrap();
    assert!(
        with.description
            .contains("Never targets auto, and is refused outright while already in auto mode"),
        "{}",
        with.description
    );
}
