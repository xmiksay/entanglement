//! `/mcp` subcommand parsing + wire dispatch (#373): kept in its own module
//! rather than folded into `tui/commands.rs` (name/description/dispatch) or
//! `tui/event_loop.rs` (the `Enter`-key send helpers) — both already past the
//! 400-line cap — mirroring how `CommandPalette` was split out of
//! `commands.rs` once it crossed the cap (#376). Issue 2: the `list`/`add`/
//! `remove` subcommand grammar is now clap-derived
//! ([`crate::tui::command_args::parse_mcp_via_clap`]); this module maps the
//! parsed `McpSub` onto the [`McpCommand`] + `McpServerSpec` the coding
//! protocol's frames (#939) need.

use std::collections::HashMap;

use entanglement_core::{mint_id, IdKind, SecretString};

use super::app::App;
use super::command_args::{parse_mcp_via_clap, tokens_after_slash, McpSub};
use super::commands::Command;
use crate::protocol::{CodingMsg, McpAuthAction, McpServerSpec};

/// One parsed `/mcp` subcommand: `List` needs no further data; `Add`/
/// `Remove` carry exactly what `CodingMsg::McpAdd`/`McpRemove` need.
#[derive(Debug, Clone, PartialEq)]
pub enum McpCommand {
    List,
    Add {
        name: String,
        spec: McpServerSpec,
    },
    Remove {
        name: String,
    },
    /// OAuth management (ADR-0153) — `connect`/`check`/`disconnect`, all three
    /// carried by the single trusted-only `CodingMsg::McpAuth`.
    Auth {
        name: String,
        action: McpAuthAction,
    },
}

const MCP_USAGE: &str = "usage: /mcp list | /mcp add <name> -- <command> [args...] | \
     /mcp add <name> --url <url> [--header KEY:VALUE]... | /mcp remove <name> | \
     /mcp connect [--device-code]|check|disconnect <name>";

/// Parse `/mcp <subcommand> ...` — Issue 2 delegates to clap
/// ([`parse_mcp_via_clap`]) and maps the parsed [`McpSub`] onto [`McpCommand`],
/// building the [`McpServerSpec`] for `add`. A bare `/mcp` (no subcommand)
/// defaults to `list`, so both a plain Enter and a command-palette pick (which
/// carries no trailing text) do something useful. Clap's "unrecognized
/// subcommand" wording is normalized to the friendlier "unknown subcommand"
/// the pre-Issue-2 parser used.
pub fn parse_mcp_args(text: &str) -> Result<McpCommand, String> {
    let sub = parse_mcp_via_clap(text)
        .map_err(|e| e.replace("unrecognized subcommand", "unknown subcommand"))?;
    match sub {
        None | Some(McpSub::List) => Ok(McpCommand::List),
        Some(McpSub::Remove { name }) => Ok(McpCommand::Remove { name }),
        Some(McpSub::Add(add)) => build_mcp_add_spec(add, explicit_stdio(text)),
        Some(McpSub::Connect { name, device_code }) => Ok(McpCommand::Auth {
            name,
            action: if device_code {
                McpAuthAction::ConnectDeviceCode
            } else {
                McpAuthAction::Connect
            },
        }),
        Some(McpSub::Check { name }) => Ok(McpCommand::Auth {
            name,
            action: McpAuthAction::Check,
        }),
        Some(McpSub::Disconnect { name }) => Ok(McpCommand::Auth {
            name,
            action: McpAuthAction::Disconnect,
        }),
    }
}

/// Build the [`McpServerSpec`] from clap's parsed `McpAddArgs`: the `command`
/// vec carries the stdio command + args (the tokens after `--`); `url` selects
/// the streamable-HTTP transport with optional repeated `--header KEY:VALUE`s
/// — but clap's standard `Vec<String>` can't collect a repeatable `--header`
/// alongside a `trailing_var_arg` command, so headers are re-extracted from the
/// raw tokens here (mirroring the pre-Issue-2 behavior exactly).
fn build_mcp_add_spec(
    add: super::command_args::McpAddArgs,
    explicit_stdio: bool,
) -> Result<McpCommand, String> {
    let name = add.name;
    if let Some(url) = add.url {
        // HTTP form: re-scan the original tokens for `--header KEY:VALUE` pairs.
        // clap captured `name` + `url`; headers ride the same raw text.
        let headers = parse_headers_from_remaining(&add.command)?;
        Ok(McpCommand::Add {
            name,
            spec: McpServerSpec {
                command: None,
                args: Vec::new(),
                env: HashMap::new(),
                url: Some(url),
                headers,
                disabled: false,
            },
        })
    } else if add.command.is_empty() {
        Err(MCP_USAGE.to_string())
    } else if misplaced_http_form(&add.command, explicit_stdio) {
        // A `--header`/`-H` before `--url` makes clap fold everything into the
        // stdio `command`; spawning or persisting it would carry the header
        // value as a program/arg, so refuse — without echoing any token.
        Err(MISPLACED_URL.to_string())
    } else {
        let command = add.command[0].clone();
        let args = add.command[1..].to_vec();
        Ok(McpCommand::Add {
            name,
            spec: McpServerSpec {
                command: Some(command),
                args,
                env: HashMap::new(),
                url: None,
                headers: HashMap::new(),
                disabled: false,
            },
        })
    }
}

/// Extract `KEY:VALUE` header pairs from the leftover tokens clap didn't
/// consume (the `--header` flag isn't a clap field on `McpAddArgs`; it rides
/// the same `command` trailing-var-arg vec when `--url` is used). Each
/// `--header` must be followed by a `KEY:VALUE` token.
///
/// No error ever echoes a token's text: the TUI splits on whitespace, so a
/// value with a space (`Authorization:Bearer ghp_…`) or a `--header=K:V` /
/// `-H K:V` spelling leaves a credential in a stray token.
fn parse_headers_from_remaining(
    tokens: &[String],
) -> Result<HashMap<String, SecretString>, String> {
    let mut headers = HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] != "--header" {
            return Err(UNEXPECTED_ADD_TOKEN.to_string());
        }
        let kv = tokens.get(i + 1).ok_or_else(|| HEADER_HINT.to_string())?;
        let (k, v) = kv
            .split_once(':')
            .ok_or_else(|| format!("invalid --header value: no ':' found ({HEADER_HINT})"))?;
        headers.insert(k.to_string(), v.into());
        i += 2;
    }
    Ok(headers)
}

/// Whether a stdio-form `command` is really a mis-ordered HTTP form: a
/// dash-led program (`--header=…`/`-H …` before `--url`) or — unless the
/// user wrote an explicit `--`, after which a `--url` is the program's own
/// arg (`-- npx proxy --url …`) — a `--url` among the tokens.
fn misplaced_http_form(command: &[String], explicit_stdio: bool) -> bool {
    command.first().is_some_and(|p| p.starts_with('-'))
        || (!explicit_stdio
            && command
                .iter()
                .any(|t| t == "--url" || t.starts_with("--url=")))
}

/// Whether the raw `/mcp add <name> …` text puts a literal `--` right after
/// the name: clap drops that `--`, so only the raw text can tell an explicit
/// stdio command from tokens clap folded into `command`.
fn explicit_stdio(text: &str) -> bool {
    tokens_after_slash(text, &Command::Mcp)
        .unwrap_or_default()
        .iter()
        .skip_while(|t| *t != "add")
        .nth(2)
        .is_some_and(|t| t == "--")
}

const HEADER_HINT: &str =
    "only `--header KEY:VALUE` is accepted after --url, and a header value cannot contain spaces";

const UNEXPECTED_ADD_TOKEN: &str = "unexpected /mcp add argument after --url: \
     only `--header KEY:VALUE` is accepted, and a header value cannot contain spaces";

const MISPLACED_URL: &str = "/mcp add: put --url <url> before any --header \
     (`/mcp add <name> --url <url> --header KEY:VALUE`), or use `-- <command>` for a stdio server";

/// Send `/mcp list|add|remove ...`: `list` records the query's correlation id
/// (so only its own reply opens the panel, `App::handle_mcp_list`) and sends
/// `CodingMsg::McpList`; `add`/`remove` send `CodingMsg::McpAdd`/`McpRemove`
/// directly — their confirmation arrives as `CodingEvent::McpChanged`,
/// rendered as a status line by `App::handle_mcp_changed`. A parse error
/// (unknown subcommand, malformed add/remove) is rendered as a status line
/// instead of sending anything, mirroring `event_loop::send_set`.
pub(super) fn send_mcp(app: &mut App, text: &str) {
    match parse_mcp_args(text) {
        Ok(McpCommand::List) => send_mcp_list(app),
        Ok(McpCommand::Add { name, spec }) => {
            app.coding().send(CodingMsg::McpAdd { name, config: spec });
        }
        Ok(McpCommand::Remove { name }) => app.coding().send(CodingMsg::McpRemove { name }),
        Ok(McpCommand::Auth { name, action }) => send_mcp_auth(app, name, action),
        Err(message) => app.record_mcp_error(message),
    }
}

/// Send a `CodingMsg::McpAuth` (ADR-0153) on the in-process coding bus — the
/// frame is wire-refused, and the TUI is in-process/trusted exactly like the
/// `/mcp add`/`remove` path.
///
/// A `connect` renders an immediate "opening browser…" line: discovery and
/// dynamic client registration happen before the authorize URL exists, so
/// several seconds can pass before the first `McpAuthChanged` arrives, and
/// silence would read as a hang. Every later update comes from the event.
pub(super) fn send_mcp_auth(app: &mut App, name: String, action: McpAuthAction) {
    match action {
        McpAuthAction::Connect => {
            app.record_mcp_status(format!("mcp: authorizing `{name}` — opening your browser…"));
        }
        McpAuthAction::ConnectDeviceCode => {
            app.record_mcp_status(format!(
                "mcp: authorizing `{name}` — requesting a device code…"
            ));
        }
        McpAuthAction::Check | McpAuthAction::Disconnect => {}
    }
    app.coding().send(CodingMsg::McpAuth { name, action });
}

/// Send a `CodingMsg::McpList` query. Shared by the typed `/mcp list` path above
/// and the command-palette pick
/// (`modal_events::handle_command_palette_event`), which carries no trailing
/// text and so always runs `list`.
pub(super) fn send_mcp_list(app: &mut App) {
    // A correlation id, not a session id (ADR-0164).
    let correlation_id = mint_id(IdKind::Request, None);
    app.record_pending_mcp_list(correlation_id.clone());
    app.coding().send(CodingMsg::McpList { correlation_id });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mcp_args_list() {
        assert_eq!(parse_mcp_args("/mcp list"), Ok(McpCommand::List));
        // Bare `/mcp` defaults to list.
        assert_eq!(parse_mcp_args("/mcp"), Ok(McpCommand::List));
    }

    #[test]
    fn parse_mcp_args_add_stdio() {
        assert_eq!(
            parse_mcp_args("/mcp add myserver -- node server.js --flag"),
            Ok(McpCommand::Add {
                name: "myserver".to_string(),
                spec: McpServerSpec {
                    command: Some("node".to_string()),
                    args: vec!["server.js".to_string(), "--flag".to_string()],
                    env: HashMap::new(),
                    url: None,
                    headers: HashMap::new(),
                    disabled: false,
                },
            })
        );
    }

    #[test]
    fn parse_mcp_args_add_http() {
        assert_eq!(
            parse_mcp_args(
                "/mcp add myserver --url http://localhost:1234 --header Authorization:Bearer123"
            ),
            Ok(McpCommand::Add {
                name: "myserver".to_string(),
                spec: McpServerSpec {
                    command: None,
                    args: Vec::new(),
                    env: HashMap::new(),
                    url: Some("http://localhost:1234".to_string()),
                    headers: HashMap::from([("Authorization".to_string(), "Bearer123".into())]),
                    disabled: false,
                },
            })
        );
    }

    #[test]
    fn parse_mcp_args_add_http_no_headers() {
        assert_eq!(
            parse_mcp_args("/mcp add myserver --url http://localhost:1234"),
            Ok(McpCommand::Add {
                name: "myserver".to_string(),
                spec: McpServerSpec {
                    command: None,
                    args: Vec::new(),
                    env: HashMap::new(),
                    url: Some("http://localhost:1234".to_string()),
                    headers: HashMap::new(),
                    disabled: false,
                },
            })
        );
    }

    #[test]
    fn parse_mcp_args_remove() {
        assert_eq!(
            parse_mcp_args("/mcp remove myserver"),
            Ok(McpCommand::Remove {
                name: "myserver".to_string()
            })
        );
    }

    #[test]
    fn parse_mcp_args_oauth_subcommands() {
        for (text, action) in [
            ("/mcp connect remote", McpAuthAction::Connect),
            ("/mcp check remote", McpAuthAction::Check),
            ("/mcp disconnect remote", McpAuthAction::Disconnect),
        ] {
            assert_eq!(
                parse_mcp_args(text),
                Ok(McpCommand::Auth {
                    name: "remote".to_string(),
                    action,
                }),
                "parsing {text}"
            );
        }
    }

    /// #631: `--device-code` selects `ConnectDeviceCode` instead of `Connect`;
    /// omitting it keeps the existing browser-flow default.
    #[test]
    fn parse_mcp_args_connect_device_code_flag() {
        assert_eq!(
            parse_mcp_args("/mcp connect remote --device-code"),
            Ok(McpCommand::Auth {
                name: "remote".to_string(),
                action: McpAuthAction::ConnectDeviceCode,
            })
        );
        assert_eq!(
            parse_mcp_args("/mcp connect remote"),
            Ok(McpCommand::Auth {
                name: "remote".to_string(),
                action: McpAuthAction::Connect,
            })
        );
    }

    #[test]
    fn parse_mcp_args_oauth_requires_a_server_name() {
        assert!(parse_mcp_args("/mcp connect").is_err());
        assert!(parse_mcp_args("/mcp check").is_err());
        assert!(parse_mcp_args("/mcp disconnect").is_err());
    }

    #[test]
    fn parse_mcp_args_unknown_subcommand() {
        assert!(parse_mcp_args("/mcp bogus")
            .unwrap_err()
            .contains("unknown"));
    }

    #[test]
    fn parse_mcp_args_malformed() {
        assert!(parse_mcp_args("/mcp remove").is_err());
        assert!(parse_mcp_args("/mcp add").is_err());
        assert!(parse_mcp_args("/mcp add myserver").is_err());
        assert!(parse_mcp_args("/mcp add myserver --").is_err());
        assert!(parse_mcp_args("/mcp add myserver --url").is_err());
        assert!(parse_mcp_args("/mcp add myserver --url http://x --header bad").is_err());
        assert!(parse_mcp_args("/mcp add myserver --url http://x --bogus x:y").is_err());
    }

    #[test]
    fn parse_mcp_args_bad_header_error_omits_the_value() {
        let err = parse_mcp_args("/mcp add s --url http://x --header ghp_s3cr3tT0ken").unwrap_err();
        assert!(!err.contains("ghp_s3cr3tT0ken"), "{err}");
        assert!(err.contains("KEY:VALUE"), "{err}");
    }

    #[test]
    fn parse_mcp_args_stray_token_errors_omit_header_values() {
        for line in [
            "/mcp add gh --url https://x --header Authorization:Bearer ghp_tok",
            "/mcp add gh --url https://x --header X-Api-Key: ghp_tok",
            "/mcp add gh --url https://x --header=Authorization:ghp_tok",
            "/mcp add gh --url https://x -H Authorization:ghp_tok",
        ] {
            let err = parse_mcp_args(line).unwrap_err();
            assert!(!err.contains("ghp_tok"), "{line}: {err}");
        }
    }

    #[test]
    fn parse_mcp_args_dash_led_stray_tokens_are_never_echoed() {
        for line in [
            "/mcp add gh --url https://x -HAuthorization:ghp_tok",
            "/mcp add gh --url https://x --header Authorization:Bearer -Zx9ghp_tok",
            "/mcp add gh --url https://x --header=Authorization:ghp_tok",
        ] {
            let err = parse_mcp_args(line).unwrap_err();
            assert!(!err.contains("ghp_tok"), "{line}: {err}");
            assert!(err.contains("--header KEY:VALUE"), "{line}: {err}");
        }
    }

    #[test]
    fn parse_mcp_args_header_before_url_is_refused_without_echo() {
        for line in [
            "/mcp add gh --header=Authorization:ghp_tok --url https://x",
            "/mcp add gh -H Authorization:ghp_tok --url https://x",
            "/mcp add gh --header Authorization:ghp_tok --url https://x",
        ] {
            let err = parse_mcp_args(line).unwrap_err();
            assert!(!err.contains("ghp_tok"), "{line}: {err}");
            assert!(
                err.contains("put --url <url> before any --header"),
                "{line}: {err}"
            );
        }
        // A real stdio server still parses.
        assert!(parse_mcp_args("/mcp add s -- npx mcp-remote https://x").is_ok());
    }

    /// After an explicit `--`, a `--url` is the stdio program's own arg.
    #[test]
    fn parse_mcp_args_explicit_stdio_keeps_a_url_arg() {
        assert_eq!(
            parse_mcp_args("/mcp add s -- npx proxy --url https://x"),
            Ok(McpCommand::Add {
                name: "s".to_string(),
                spec: McpServerSpec {
                    command: Some("npx".to_string()),
                    args: ["proxy", "--url", "https://x"].map(String::from).to_vec(),
                    env: HashMap::new(),
                    url: None,
                    headers: HashMap::new(),
                    disabled: false,
                },
            })
        );
        // A dash-led program is refused even after `--`.
        assert!(parse_mcp_args("/mcp add s -- -H Authorization:t --url https://x").is_err());
    }
}
