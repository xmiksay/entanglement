//! Old names a hook's `tools:` filter refuses (#1019): the 0.8 `rhai` tool
//! is `script` since 0.9, and a `tools: [rhai]` hook would load and never
//! fire — an old name is a load error, like a retired permission rule.

use super::Hooks;

const RETIRED_SCRIPT_TOOL: &str = "rhai";

/// `Err` naming the first hook whose `tools:` lists `rhai`.
pub(super) fn reject(hooks: &Hooks) -> anyhow::Result<()> {
    let points = [
        ("pre_tool_use", &hooks.pre_tool_use),
        ("post_tool_use", &hooks.post_tool_use),
    ];
    for (point, specs) in points {
        if let Some(spec) = specs
            .iter()
            .find(|s| s.tools.iter().any(|t| t == RETIRED_SCRIPT_TOOL))
        {
            anyhow::bail!(
                "config.yml `hooks.{point}`: the hook `{}` lists the `rhai` tool, which is \
                 `script` since 0.9 — rename it in `tools:`",
                spec.command
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Hooks;

    #[test]
    fn a_hook_naming_rhai_does_not_load() {
        for point in ["pre_tool_use", "post_tool_use"] {
            let yaml = format!("{point}:\n  - command: x\n    tools: [bash, rhai]\n");
            let section: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
            let err = Hooks::parse(&section).unwrap_err().to_string();
            assert!(err.contains("`rhai`") && err.contains("`script`"), "{err}");
        }
        let ok: serde_yaml::Value =
            serde_yaml::from_str("pre_tool_use:\n  - command: x\n    tools: [script]\n").unwrap();
        assert!(Hooks::parse(&ok).is_ok());
    }
}
