//! The data-format modules (#1019): `json`, `toml` and `yaml`, each
//! `from_string(text)` / `to_string(value)` (and `json`/`toml`'s
//! `from_bytes` / `to_bytes`), each a `Result` whose `Err` is the message.
//! Pure: no IO, no permission check. Ours rather than `rune-modules`'
//! (`yaml` has none): theirs serialize a value unguarded, so a cyclic or
//! over-deep one would overflow the host's stack, and a widely shared one
//! would expand outside the run's memory limit — every `to_*` here walks
//! [`super::value::checked`]'s bounds first.

use rune::runtime::{Bytes, Value};
use rune::{ContextError, Module};

use super::value::checked;

pub(super) fn modules() -> Result<[Module; 3], ContextError> {
    Ok([json()?, toml()?, yaml()?])
}

fn json() -> Result<Module, ContextError> {
    let mut module = Module::with_crate("json")?;
    module
        .function("from_string", |text: &str| {
            serde_json::from_str::<Value>(text).map_err(|e| format!("invalid JSON: {e}"))
        })
        .build()?;
    module
        .function("from_bytes", |bytes: &[u8]| {
            serde_json::from_slice::<Value>(bytes).map_err(|e| format!("invalid JSON: {e}"))
        })
        .build()?;
    module
        .function("to_string", |value: Value| {
            checked(&value).map_err(String::from)?;
            serde_json::to_string(&value).map_err(|e| format!("not JSON-representable: {e}"))
        })
        .build()?;
    module
        .function("to_bytes", |value: Value| {
            checked(&value).map_err(String::from)?;
            let bytes =
                serde_json::to_vec(&value).map_err(|e| format!("not JSON-representable: {e}"))?;
            Bytes::from_slice(bytes).map_err(|e| e.to_string())
        })
        .build()?;
    Ok(module)
}

fn toml() -> Result<Module, ContextError> {
    let mut module = Module::with_crate("toml")?;
    module
        .function("from_string", |text: &str| {
            toml::from_str::<Value>(text).map_err(|e| format!("invalid TOML: {e}"))
        })
        .build()?;
    module
        .function("from_bytes", |bytes: &[u8]| {
            let text = std::str::from_utf8(bytes).map_err(|e| format!("invalid TOML: {e}"))?;
            toml::from_str::<Value>(text).map_err(|e| format!("invalid TOML: {e}"))
        })
        .build()?;
    module
        .function("to_string", |value: Value| {
            checked(&value).map_err(String::from)?;
            toml::to_string(&value).map_err(|e| format!("not TOML-representable: {e}"))
        })
        .build()?;
    module
        .function("to_bytes", |value: Value| {
            checked(&value).map_err(String::from)?;
            let text =
                toml::to_string(&value).map_err(|e| format!("not TOML-representable: {e}"))?;
            Bytes::from_slice(text.into_bytes()).map_err(|e| e.to_string())
        })
        .build()?;
    Ok(module)
}

fn yaml() -> Result<Module, ContextError> {
    let mut module = Module::with_crate("yaml")?;
    module.function("from_string", yaml_from_string).build()?;
    module
        .function("to_string", |value: Value| {
            let json = super::value::to_json(&value)?;
            serde_yaml::to_string(&json).map_err(|e| format!("failed to write YAML: {e}"))
        })
        .build()?;
    Ok(module)
}

fn yaml_from_string(text: &str) -> Result<Value, String> {
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| format!("invalid YAML: {e}"))?;
    // Through JSON: a YAML-only shape (a non-string key, a tag) has no
    // script value either, and JSON's mapping is the one scripts know.
    let json = serde_json::to_value(yaml).map_err(|e| format!("unsupported YAML: {e}"))?;
    super::value::from_json(&json)
}
