//! Surgical persistence for the user config's `mcp:` section (#375, B6), so
//! a live `/mcp add`/`remove` survives a restart.
//!
//! The library changes only its in-memory server set (#966);
//! [`spawn_mcp_config_writer`] writes that set back here when a successful
//! `CodingEvent::McpChanged` changed it. Unlike the managed state files — kept *outside*
//! `config.yml` so they can be rewritten freely — MCP servers stay part of the
//! primary `config.yml`: a live change mirrors into the same file a user would
//! otherwise hand-edit, without clobbering whatever else (`permissions`,
//! `hooks`, …) they set alongside it.
//!
//! [`save_mcp`] loads the file as a [`serde_yaml::Value`] — not the typed
//! `Config`, which would drop any key it doesn't know about — replaces only
//! the top-level `mcp` mapping, and reserializes. A missing file is created
//! fresh with just that key (the full-rewrite fallback). It is locked (#329)
//! and atomic.
//!
//! Note: a `serde_yaml::Value` round-trip does not preserve comments — no layer
//! of the config loader does (its layer merge operates at the `Value` level
//! with the same limitation).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::config::atomic::atomic_write;
use crate::config::lock;
use crate::mcp::ServerConfigs;
use crate::protocol::{CodingBus, CodingEvent, Replies};
use anyhow::{Context, Result};
use entanglement_runtime::mcp::McpServerConfig;
use serde_yaml::Value;
use tokio::sync::broadcast::error::RecvError;

/// Write `configs` back to `path` (the user `config.yml`) when a live
/// add/remove changed the set. The round-trip drops the file's comments, so
/// nothing is written unless the set differs from what was last saved — a
/// lagged subscriber re-checks the set but leaves an unchanged file alone. A
/// failed write is reported as an `McpChanged` error naming the server: the
/// change already holds for this process, but will be gone after a restart.
pub fn spawn_mcp_config_writer(
    bus: &CodingBus,
    configs: ServerConfigs,
    path: Option<PathBuf>,
) -> tokio::task::JoinHandle<()> {
    let mut events = bus.subscribe();
    let mut writer = ConfigWriter::new(bus.replies(), configs, path);
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Err(RecvError::Closed) => break,
                event => writer.on_event(event).await,
            }
        }
    })
}

/// The writer task's state: what `config.yml`'s `mcp:` section holds as far
/// as this process knows — seeded with the set it was loaded from.
struct ConfigWriter {
    bus: Replies,
    configs: ServerConfigs,
    path: Option<PathBuf>,
    saved: HashMap<String, McpServerConfig>,
}

impl ConfigWriter {
    fn new(bus: Replies, configs: ServerConfigs, path: Option<PathBuf>) -> Self {
        let saved = snapshot(&configs);
        Self {
            bus,
            configs,
            path,
            saved,
        }
    }

    async fn on_event(&mut self, event: Result<CodingEvent, RecvError>) {
        let change = match event {
            Ok(CodingEvent::McpChanged {
                name,
                action,
                error: None,
            }) => Some((name, action)),
            Err(RecvError::Lagged(_)) => None,
            _ => return,
        };
        let servers = snapshot(&self.configs);
        if servers == self.saved {
            return;
        }
        match write(self.path.clone(), servers.clone()).await {
            Ok(()) => self.saved = servers,
            Err(e) => {
                tracing::warn!("saving the MCP servers to config.yml failed: {e:#}");
                // A lag has no server to name; the next change retries the
                // write, since `saved` still differs.
                if let Some((name, action)) = change {
                    let why =
                        format!("applied to this process only — saving config.yml failed: {e:#}");
                    self.bus
                        .emit(CodingEvent::mcp_changed(name, action, Some(why)));
                }
            }
        }
    }
}

fn snapshot(configs: &ServerConfigs) -> HashMap<String, McpServerConfig> {
    configs
        .lock()
        .expect("MCP server-config mutex poisoned")
        .clone()
}

async fn write(path: Option<PathBuf>, servers: HashMap<String, McpServerConfig>) -> Result<()> {
    let path = path.context("no config directory (set ENTANGLEMENT_CONFIG_FILE to a path)")?;
    tokio::task::spawn_blocking(move || save_mcp(&path, &servers))
        .await
        .context("the config.yml write panicked")?
}

/// Rewrite the `mcp:` key of `path` to exactly `servers`, preserving every
/// other top-level key. Read-modify-write under an exclusive lock (#329) so
/// two `skutter` instances doing a live add/remove can't clobber each other —
/// the closure re-reads the file's current on-disk state itself, per
/// [`lock::with_locked_file`]'s contract.
pub fn save_mcp(path: &Path, servers: &HashMap<String, McpServerConfig>) -> Result<()> {
    lock::with_locked_file(path, || {
        let mut doc = read_doc(path)?;
        let mapping = doc.as_mapping_mut().ok_or_else(|| {
            anyhow::anyhow!(
                "{} does not parse as a YAML mapping at its root",
                path.display()
            )
        })?;
        let mcp_value = serde_yaml::to_value(servers).context("serializing mcp servers")?;
        mapping.insert(Value::String("mcp".to_string()), mcp_value);
        let body = serde_yaml::to_string(&doc).context("serializing config.yml")?;
        atomic_write(path, &body)
    })
}

/// Read `path` as a [`Value`], defaulting to an empty mapping when the file is
/// absent (the full-rewrite fallback) or a comment-only/empty file (parses to
/// `Null` — the scaffolded template, #219, is exactly this until a user
/// uncomments a key).
fn read_doc(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(Value::Mapping(Default::default()));
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading user config {}", path.display()))?;
    let doc: Value = serde_yaml::from_str(&text)
        .with_context(|| format!("parsing user config {}", path.display()))?;
    Ok(if doc.is_null() {
        Value::Mapping(Default::default())
    } else {
        doc
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::protocol::McpAction;
    use std::sync::{Arc, Mutex};

    fn changed(error: Option<&str>) -> CodingEvent {
        CodingEvent::mcp_changed("srv".into(), McpAction::Added, error.map(str::to_string))
    }

    fn stdio_cfg(command: &str) -> McpServerConfig {
        McpServerConfig {
            command: Some(command.to_string()),
            args: vec!["-y".to_string()],
            env: HashMap::new(),
            url: None,
            headers: HashMap::new(),
            disabled: false,
            capabilities: HashMap::new(),
            oauth: None,
            description: None,
        }
    }

    #[test]
    fn save_mcp_creates_a_fresh_file_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");

        let mut servers = HashMap::new();
        servers.insert("everything".to_string(), stdio_cfg("npx"));
        save_mcp(&path, &servers).unwrap();

        let resolved = Config::load_with(dir.path(), Some(&path)).unwrap();

        assert_eq!(resolved.mcp.len(), 1);
        assert_eq!(resolved.mcp["everything"].command.as_deref(), Some("npx"));
    }

    /// A live `/mcp add`/remove rewrites every server from the typed config:
    /// an `oauth.client_secret` must survive that save verbatim (#996) — a
    /// redacted placeholder here would destroy the user's credential.
    #[test]
    fn save_mcp_keeps_an_oauth_client_secret() {
        use entanglement_core::ExposeSecret;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        std::fs::write(
            &path,
            "mcp:\n  kb:\n    url: https://mcp.example/mcp\n    oauth:\n      \
             client_id: cid\n      client_secret: s3cr3t-996\n",
        )
        .unwrap();

        let loaded = Config::load_with(dir.path(), Some(&path)).unwrap().mcp;
        save_mcp(&path, &loaded).unwrap();
        let reloaded = Config::load_with(dir.path(), Some(&path)).unwrap().mcp;

        assert_eq!(reloaded, loaded);
        let oauth = reloaded["kb"].oauth.as_ref().expect("oauth block kept");
        assert_eq!(
            oauth.client_secret.as_ref().map(|s| s.expose_secret()),
            Some("s3cr3t-996")
        );
        // Persisting is the only plaintext path; `Debug` still redacts.
        assert!(!format!("{reloaded:?}").contains("s3cr3t-996"));
    }

    #[test]
    fn save_mcp_preserves_sibling_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        std::fs::write(&path, "provider: anthropic\nverbose: true\n").unwrap();

        let mut servers = HashMap::new();
        servers.insert("srv".to_string(), stdio_cfg("my-server"));
        save_mcp(&path, &servers).unwrap();

        let resolved = Config::load_with(dir.path(), Some(&path)).unwrap();

        assert_eq!(resolved.provider.as_deref(), Some("anthropic"));
        assert!(resolved.verbose);
        assert_eq!(resolved.mcp.len(), 1);
        assert!(resolved.mcp.contains_key("srv"));
    }

    #[test]
    fn save_mcp_round_trips_add_then_remove() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");

        let mut servers = HashMap::new();
        servers.insert("srv".to_string(), stdio_cfg("my-server"));
        save_mcp(&path, &servers).unwrap();
        assert!(Config::load_with(dir.path(), Some(&path))
            .unwrap()
            .mcp
            .contains_key("srv"));

        servers.remove("srv");
        save_mcp(&path, &servers).unwrap();
        let resolved = Config::load_with(dir.path(), Some(&path)).unwrap();

        assert!(
            !resolved.mcp.contains_key("srv"),
            "removed server must not survive reload"
        );
    }

    #[test]
    fn save_mcp_overwrites_a_prior_mcp_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        std::fs::write(&path, "mcp:\n  old:\n    command: old-binary\n").unwrap();

        let mut servers = HashMap::new();
        servers.insert("new".to_string(), stdio_cfg("new-binary"));
        save_mcp(&path, &servers).unwrap();

        let resolved = Config::load_with(dir.path(), Some(&path)).unwrap();

        assert_eq!(resolved.mcp.len(), 1);
        assert!(resolved.mcp.contains_key("new"));
        assert!(!resolved.mcp.contains_key("old"));
    }

    /// A successful live change writes the whole set out.
    #[tokio::test]
    async fn the_writer_saves_the_set_on_a_successful_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        let bus = CodingBus::default();
        let configs: ServerConfigs = Arc::new(Mutex::new(HashMap::new()));
        let writer = spawn_mcp_config_writer(&bus, configs.clone(), Some(path.clone()));

        bus.emit(changed(Some("nope")));
        configs
            .lock()
            .unwrap()
            .insert("srv".to_string(), stdio_cfg("my-server"));
        bus.emit(changed(None));

        let mut saved = false;
        for _ in 0..100 {
            if path.exists() {
                saved = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saved, "the successful add must be written");
        let resolved = Config::load_with(dir.path(), Some(&path)).unwrap();
        assert!(resolved.mcp.contains_key("srv"));
        writer.abort();
    }

    /// The round-trip drops comments, so a lag — or a success that left the
    /// set as it was — must not rewrite the file; a lag over a real change
    /// still saves it.
    #[tokio::test]
    async fn only_a_changed_set_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        let original = "# my notes\nmcp:\n  srv:\n    command: my-server\n    args: [-y]\n";
        std::fs::write(&path, original).unwrap();
        let loaded = Config::load_with(dir.path(), Some(&path)).unwrap().mcp;
        let configs: ServerConfigs = Arc::new(Mutex::new(loaded));
        let bus = CodingBus::default();
        let mut writer = ConfigWriter::new(bus.replies(), configs.clone(), Some(path.clone()));

        writer.on_event(Err(RecvError::Lagged(7))).await;
        writer.on_event(Ok(changed(None))).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        configs
            .lock()
            .unwrap()
            .insert("other".to_string(), stdio_cfg("other-server"));
        writer.on_event(Err(RecvError::Lagged(1))).await;
        let resolved = Config::load_with(dir.path(), Some(&path)).unwrap();
        assert!(
            resolved.mcp.contains_key("other"),
            "a missed change is saved"
        );
    }

    /// A failed write reaches the heads as the change's error, as in 0.7:
    /// the server is live, but only until the process exits.
    #[tokio::test]
    async fn a_failed_write_is_reported_as_the_change_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "").unwrap();
        let path = blocker.join("config.yml");
        let bus = CodingBus::default();
        let mut events = bus.subscribe();
        let configs: ServerConfigs = Arc::new(Mutex::new(HashMap::new()));
        let writer = spawn_mcp_config_writer(&bus, configs.clone(), Some(path));

        configs
            .lock()
            .unwrap()
            .insert("srv".to_string(), stdio_cfg("my-server"));
        bus.emit(changed(None));

        let error = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(CodingEvent::McpChanged {
                    error: Some(error), ..
                }) = events.recv().await
                {
                    return error;
                }
            }
        })
        .await
        .expect("the failed write must be reported");
        assert!(error.contains("this process only"), "{error}");
        writer.abort();
    }
}
