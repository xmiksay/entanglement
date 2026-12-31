//! The sandbox itself: values, the std and safe modules, the bounds.

use super::{bare, binding, Harness};
use crate::script::ScriptLimits;
use crate::tool_binding::ScriptArg;

#[tokio::test]
async fn the_last_expression_is_the_value_as_json() {
    assert_eq!(bare("let x = 2 + 3; x * 4").await.unwrap(), "20");
    assert_eq!(bare("[1, 2, 3]").await.unwrap(), "[1,2,3]");
    assert_eq!(bare("let _x = 1;").await.unwrap(), "()");
    assert_eq!(bare(r#"#{a: 1}"#).await.unwrap(), r#"{"a":1}"#);
    assert_eq!(bare("let n = 3; `n=${n}`").await.unwrap(), r#""n=3""#);
}

/// A top-level `?` on an `Err` ends the script with that error.
#[tokio::test]
async fn a_top_level_err_is_the_script_error() {
    assert_eq!(bare(r#"Err("boom")?; 1"#).await.unwrap_err(), "boom");
    assert_eq!(bare(r#"Ok(7)"#).await.unwrap(), "7");
}

/// #933/#1019: no ambient file, process or network function — and no
/// module loading: a script is one file.
#[tokio::test]
async fn no_ambient_io_and_no_module_files() {
    for script in [
        r#"fs::read_to_string("Cargo.toml").await"#,
        r#"process::Command::new("ls")"#,
        r#"http::get("https://a.io").await"#,
        r#"read("Cargo.toml")"#,
    ] {
        let err = bare(script).await.unwrap_err();
        assert!(err.contains("Missing item"), "{script}: {err}");
    }
    let err = bare("mod other;\n1").await.unwrap_err();
    assert!(
        err.contains("Cannot load modules using a source without an associated URL"),
        "{err}"
    );
}

#[tokio::test]
async fn args_are_bound_and_a_fresh_copy() {
    let mut h = Harness::default();
    h.args.insert("n".into(), 3.into());
    h.args.insert("tags".into(), serde_json::json!(["a", null]));
    let ran = h
        .run(
            "let x = args.n + 1; args.n = 9; [x, args[\"tags\"]]",
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), r#"[4,["a",null]]"#);
}

/// #1019: `print`/`println`/`dbg` exist and go nowhere — the result is
/// the value.
#[tokio::test]
async fn print_and_println_are_discarded() {
    let out = bare(r#"print("a"); println("b"); println!("c {}", 1); dbg!(2); 0"#)
        .await
        .unwrap();
    assert_eq!(out, "0");
}

/// #1042: a test run captures them, `dbg` as JSON where it can, up to a cap.
#[tokio::test]
async fn a_test_run_captures_print_and_dbg() {
    let printed = crate::script::context::Printed::default();
    let h = Harness {
        printed: Some(printed.clone()),
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"print("a"); println("b"); println!("c {}", 1); dbg!(#{k: [1]}, "s"); 0"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), "0");
    assert_eq!(
        printed.take(),
        ("ab\nc 1\n{\"k\":[1]}\n\"s\"\n".to_string(), false)
    );
    let ran = h
        .run(
            r#"let s = String::new(); for _ in 0..40000 { s.push_str("é"); } print(s); print("x"); 1"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.result.unwrap(), "1");
    let (out, cut) = printed.take();
    assert!(cut);
    assert!(out.len() <= crate::script::context::MAX_PRINTED && out.ends_with('é'));
}

/// #1019: the instruction budget ends a runaway loop.
#[tokio::test]
async fn the_instruction_budget_ends_a_runaway_loop() {
    let h = Harness {
        limits: ScriptLimits {
            instructions: 100_000,
            ..ScriptLimits::default()
        },
        ..Harness::default()
    };
    let err = h
        .run("let i = 0; loop { i += 1; }", |_, _| Ok(String::new()))
        .await
        .result
        .unwrap_err();
    assert_eq!(
        err,
        "script exceeded its instruction budget (100000 instructions)"
    );
}

/// #1019: the memory limit ends a run that keeps growing a value.
#[tokio::test]
async fn the_memory_limit_ends_a_growing_value() {
    let h = Harness {
        limits: ScriptLimits {
            memory: 1024 * 1024,
            ..ScriptLimits::default()
        },
        ..Harness::default()
    };
    let err = h
        .run(
            r#"let v = []; loop { v.push("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"); }"#,
            |_, _| Ok(String::new()),
        )
        .await
        .result
        .unwrap_err();
    assert_eq!(err, "script exceeded its memory limit (1048576 bytes)");
}

#[tokio::test]
async fn json_round_trips() {
    let v = bare(r#"let v = json::from_string("{\"a\":1,\"b\":[1,2,3]}")?; v["b"][1]"#)
        .await
        .unwrap();
    assert_eq!(v, "2");
    let v = bare(r#"json::from_string(json::to_string(#{a: [1, ()], s: "x"})?)?"#)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&v).unwrap(),
        serde_json::json!({"a": [1, null], "s": "x"})
    );
    assert!(bare(r#"json::from_string("{not json")?"#).await.is_err());
}

#[tokio::test]
async fn toml_round_trips() {
    let v = bare(
        r#"let t = toml::from_string("a = 1\n[b]\nc = \"x\"\n")?;
           toml::from_string(toml::to_string(t)?)?"#,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&v).unwrap(),
        serde_json::json!({"a": 1, "b": {"c": "x"}})
    );
}

/// #1019: our own `yaml` module, in the `json`/`toml` shape.
#[tokio::test]
async fn yaml_round_trips() {
    let v = bare(
        r#"let m = yaml::from_string("a: 1\nb: [two, null]\n")?;
           yaml::from_string(yaml::to_string(m)?)?"#,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&v).unwrap(),
        serde_json::json!({"a": 1, "b": ["two", null]})
    );
    let err = bare(r#"yaml::from_string("a: [1, 2")?"#).await.unwrap_err();
    assert!(err.contains("invalid YAML"), "{err}");
}

#[tokio::test]
async fn the_safe_modules_are_there() {
    assert_eq!(bare(r#"base64::encode(b"hi")"#).await.unwrap(), r#""aGk=""#);
    assert_eq!(
        bare("time::Duration::from_secs(2).as_secs()")
            .await
            .unwrap(),
        "2"
    );
}

/// #1019: a cyclic or over-deep value never reaches an unguarded walk —
/// each serializer and the return line refuse it with an `Err` instead of
/// overflowing the host's stack. (Each script breaks its cycle before it
/// ends, so the test leaks nothing.)
#[tokio::test]
async fn cyclic_and_deep_values_are_refused() {
    for f in [
        "json::to_string",
        "json::to_bytes",
        "toml::to_string",
        "yaml::to_string",
    ] {
        let script = format!(
            "let v = []; v.push(v); let r = {f}(v); v.clear(); match r {{ Ok(_) => \"ok\", Err(e) => e }}"
        );
        let out = bare(&script).await.unwrap();
        assert!(out.contains("is cyclic"), "{f}: {out}");
    }
    let deep = "let v = 1; for _ in 0..200 { v = [v]; } json::to_string(v)?";
    let err = bare(deep).await.unwrap_err();
    assert!(err.contains("nested deeper than 128 levels"), "{err}");
    // The return line itself: a cycle left in the final value is an error.
    let err = bare("let v = []; v.push(v); v").await.unwrap_err();
    assert!(err.contains("is cyclic"), "{err}");
    // A binding's argument is walked the same way.
    let h = Harness {
        tool_bindings: vec![(
            "fetch".into(),
            binding("docs::send", &[("doc", ScriptArg::Map)]),
        )],
        ..Harness::default()
    };
    let ran = h
        .run(
            r#"let v = #{}; v["me"] = v; let r = docs::send(v).await; v["me"] = (); r?"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert!(ran.calls.is_empty(), "the cyclic call was sent");
    let err = ran.result.unwrap_err();
    assert!(err.contains("is cyclic"), "{err}");
}

/// #1019: a source at the nesting bound compiles and runs on an ordinary
/// stack; a deeper one — which would overflow the host's stack in Rune's
/// recursive parser — is refused before Rune sees it.
#[tokio::test]
async fn nesting_is_bounded_before_parsing() {
    let n = crate::script::nesting::MAX_DEPTH;
    let ok = format!("{}1{}", "[".repeat(n), "]".repeat(n));
    assert!(bare(&ok).await.is_ok());
    let ok = format!("{}1{}", "(".repeat(n), ")".repeat(n));
    assert_eq!(bare(&ok).await.unwrap(), "1");
    let deep = format!("{}1{}", "[".repeat(100_000), "]".repeat(100_000));
    let err = bare(&deep).await.unwrap_err();
    assert!(err.contains("deeper than"), "{err}");
    // Keyword-led expressions chained in each other's heads, too.
    let ifs = format!("{}true{}", "if ".repeat(500), " {}".repeat(500));
    let err = bare(&ifs).await.unwrap_err();
    assert!(err.contains("deeper than"), "{err}");
}
