//! The sandbox itself: values, the std and safe modules, the bounds.

use super::{bare, Harness};
use crate::script::ScriptLimits;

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

#[tokio::test]
async fn print_and_println_are_captured() {
    let ran = Harness::default()
        .run(
            r#"print("a"); println("b"); println!("c {}", 1); 0"#,
            |_, _| Ok(String::new()),
        )
        .await;
    assert_eq!(ran.prints, "ab\nc 1\n");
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
    assert!(err.contains("limited"), "{err}");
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
    assert!(err.contains("allocate"), "{err}");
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
