//! The `yaml` module (#1019) — `rune-modules` has none — in the shape of its
//! `json`/`toml`: `yaml::from_string(text)` and `yaml::to_string(value)`,
//! each a `Result`. Pure: no IO, no permission check.

use rune::runtime::Value;
use rune::{ContextError, Module};

pub(super) fn module() -> Result<Module, ContextError> {
    let mut module = Module::with_crate("yaml")?;
    module.function("from_string", from_string).build()?;
    module.function("to_string", to_string).build()?;
    Ok(module)
}

fn from_string(text: &str) -> Result<Value, String> {
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| format!("invalid YAML: {e}"))?;
    // Through JSON: a YAML-only shape (a non-string key, a tag) has no
    // script value either, and JSON's mapping is the one scripts know.
    let json = serde_json::to_value(yaml).map_err(|e| format!("unsupported YAML: {e}"))?;
    super::value::from_json(&json)
}

fn to_string(value: Value) -> Result<String, String> {
    let json = super::value::to_json(&value)?;
    serde_yaml::to_string(&json).map_err(|e| format!("failed to write YAML: {e}"))
}
