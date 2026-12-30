//! A head's launch-time mode choice (#752), split out of `resume_check.rs`
//! (400-line cap).

use anyhow::{bail, Result};

/// A head's launch-time mode choice (#752): `--mode`, else config `mode:`.
/// Every head — `run`, the implicit one-shot, the TUI — resolves it once, the
/// same way, and applies it to a fresh session and to a resume alike.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchMode {
    pub mode: Option<String>,
    /// `--mode` was given, which also disables ADR-0215's read-only forcing.
    pub explicit: bool,
}

impl LaunchMode {
    /// Resolve and validate, before anything reaches the engine: a typo'd
    /// name must stop the launch, never fall through to the default
    /// authority (a refused `Spawn` would otherwise leave the first prompt to
    /// lazily create a `general`/`build` root, ADR-0210 — ADR-0218).
    ///
    /// A bad config value is refused even when a valid `--mode` would
    /// out-rank it: the file is broken either way, and a later run without
    /// the flag would hit it. `config_source` names the file that set
    /// `mode:`; it is only called on that error path.
    pub fn resolve(
        cli: Option<String>,
        config: Option<String>,
        config_source: impl FnOnce() -> String,
    ) -> Result<Self> {
        let valid = || crate::mode::BUILTIN_LADDER.join(" | ");
        if let Some(mode) = cli
            .as_deref()
            .filter(|m| crate::mode::ladder_rank(m).is_none())
        {
            bail!(
                "unknown permission mode `{mode}` from --mode (one of: {})",
                valid()
            );
        }
        if let Some(mode) = config
            .as_deref()
            .filter(|m| crate::mode::ladder_rank(m).is_none())
        {
            bail!(
                "unknown permission mode `{mode}` from config.yml `mode:` ({}) — fix or remove \
                 it (one of: {})",
                config_source(),
                valid()
            );
        }
        Ok(Self {
            explicit: cli.is_some(),
            mode: cli.or(config),
        })
    }
}
