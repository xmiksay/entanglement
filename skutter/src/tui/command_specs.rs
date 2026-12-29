//! The clap-derived arg structs for every slash command that takes arguments
//! (Issue 2). Split out of [`super::command_args`] when that file crossed the
//! 400-line cap; the parsing entry points, tokenization, and `help_text`
//! rendering stay there and re-export these, so every existing
//! `command_args::…Args` import keeps working.
//!
//! Each struct is a pure **parser + help generator** — never wired into the
//! binary's own clap CLI in `args.rs`. **Core hygiene:** `clap` stays in
//! `skutter` (`tui/`), never the runtime or core (`make tree`/`check-lean`).

use clap::Parser;

/// `/compact [--keep N] [instructions…]` (#397, ADR-0102). `--keep` preserves the
/// trailing `N` messages verbatim before summarizing the rest; `instructions`
/// is free text passed through to the summarizer. A bare `/compact` summarizes
/// the whole history (`kept = 0`, no instructions).
#[derive(Parser, Debug)]
#[command(name = "/compact", disable_help_flag = false)]
pub struct CompactArgs {
    /// Number of trailing messages to preserve verbatim (default 0).
    #[arg(long)]
    pub keep: Option<u64>,
    /// Free-text instructions for the summarizer.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub instructions: Vec<String>,
}

/// The recognised `/set` keys (Issue 2): each maps onto one field of
/// [`entanglement_provider::GenerationParams`]. Clap's `ValueEnum` kebab-cases
/// variant names by default; explicit `name`s + aliases accept every spelling
/// the pre-Issue-2 parser did: `thinking_budget` == `thinking_budget_tokens`,
/// `max_tokens` == `max_output_tokens` (both the underscore form, which clap's
/// kebab-casing would otherwise reject).
#[derive(clap::ValueEnum, Clone, Debug, PartialEq)]
pub enum SetKey {
    Temperature,
    Effort,
    #[value(name = "thinking_budget", alias = "thinking_budget_tokens")]
    ThinkingBudget,
    #[value(name = "max_tokens", alias = "max_output_tokens")]
    MaxTokens,
}

/// Set one generation parameter for this session (bare `/set` opens the tabbed
/// settings dialog instead).
// The `value` stays a raw string: `commands::parse_set_args` converts it to the
// field's typed value, keeping the friendly per-key error messages (#376).
#[derive(Parser, Debug)]
#[command(name = "/set")]
pub struct SetArgs {
    pub key: SetKey,
    pub value: String,
}

/// `/mcp add <name> -- <command> [args…]` (stdio) **or**
/// `/mcp add <name> --url <url> [--header KEY:VALUE]…` (streamable HTTP).
/// One of `--`/`--url` must be present; clap's `required_unless_present` keeps
/// the two forms mutually exclusive without a custom validator.
// No derived `Debug`: `command` and `url` can carry credentials.
#[derive(Parser, PartialEq)]
#[command(name = "/mcp add")]
pub struct McpAddArgs {
    /// Server name (the `mcp__<name>__*` tool-namespace prefix).
    pub name: String,
    /// `--url <url>` selects the streamable-HTTP transport.
    #[arg(long)]
    pub url: Option<String>,
    /// Remaining tokens after `--` are the stdio command + its args.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

impl std::fmt::Debug for McpAddArgs {
    /// Never prints a trailing token's text: in the HTTP form they are header
    /// args (a value split by a space, `--header=K:V` or `-H K:V` lands
    /// anywhere), in the stdio form a program's args can carry a secret too.
    /// Shows only the key part of each `--header KEY:VALUE` (HTTP) or a
    /// non-flag program name (stdio), plus a count; the URL only its origin.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("McpAddArgs");
        out.field("name", &self.name);
        if let Some(url) = &self.url {
            out.field("url", &redact_url(url));
            let keys: Vec<&str> = self
                .command
                .windows(2)
                .filter(|pair| pair[0] == "--header")
                .filter_map(|pair| pair[1].split_once(':').map(|(key, _)| key))
                .collect();
            out.field("header_keys", &keys);
        } else if let Some(program) = self.command.first() {
            // A dash-led "program" is a mis-ordered `--header` (B2), not a name.
            let program = if program.starts_with('-') {
                "<redacted>"
            } else {
                program
            };
            out.field("program", &program);
        }
        out.field("tokens", &self.command.len()).finish()
    }
}

/// `url` reduced to `scheme://host[:port]`: userinfo, path, query and
/// fragment can all carry a credential, so none of them is ever shown.
fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => match (parsed.host_str(), parsed.port()) {
            (Some(host), Some(port)) => format!("{}://{host}:{port}", parsed.scheme()),
            (Some(host), None) => format!("{}://{host}", parsed.scheme()),
            (None, _) => UNPARSEABLE_URL.to_string(),
        },
        Err(_) => UNPARSEABLE_URL.to_string(),
    }
}

const UNPARSEABLE_URL: &str = "<unparseable url>";

/// `/mcp` subcommands (#373). A bare `/mcp` defaults to `list`, handled by the
/// caller before reaching clap (clap requires a subcommand).
#[derive(clap::Subcommand, Debug, PartialEq)]
pub enum McpSub {
    /// List configured MCP servers (the default).
    List,
    /// Add a server (stdio via `--` or HTTP via `--url`).
    Add(McpAddArgs),
    /// Remove a server by name.
    Remove { name: String },
    /// Authorize a server over OAuth in the browser (ADR-0153), or with
    /// `--device-code` via RFC 8628 for a host with no browser and no reachable
    /// loopback port (#631).
    Connect {
        name: String,
        #[arg(long)]
        device_code: bool,
    },
    /// Report (and refresh if needed) a server's stored credential.
    Check { name: String },
    /// Revoke and drop a server's stored credential.
    Disconnect { name: String },
}

#[derive(Parser, Debug)]
#[command(name = "/mcp")]
pub struct McpArgs {
    #[command(subcommand)]
    pub cmd: Option<McpSub>,
}

/// `/stop`'s `--all`/`-a` flag (#6).
#[derive(Parser, Debug)]
#[command(name = "/lifecycle")]
pub struct LifecycleArgs {
    /// Fan out to every live session (default: active session only).
    #[arg(long, short)]
    pub all: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_args(command: &[&str]) -> McpAddArgs {
        McpAddArgs {
            name: "srv".into(),
            url: Some("https://example.test/mcp".into()),
            command: command.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn mcp_add_args_debug_omits_header_values() {
        let cases: [&[&str]; 5] = [
            &[
                "--header",
                "Authorization:Bearer s3cr3t",
                "--header",
                "bare-s3cr3t",
            ],
            &["--header", "Authorization:Bearer", "s3cr3t"],
            &["--header=Authorization:s3cr3t"],
            &["-H", "Authorization:s3cr3t"],
            &[
                "--header",
                "X-Api-Key:s3cr3t",
                "--header",
                "Authorization:s3cr3t",
            ],
        ];
        for command in cases {
            let debug = format!("{:?}", http_args(command));
            assert!(!debug.contains("s3cr3t"), "{debug}");
        }
        let debug = format!("{:?}", http_args(cases[4]));
        assert!(
            debug.contains("[\"X-Api-Key\", \"Authorization\"]"),
            "{debug}"
        );
        assert!(debug.contains("tokens: 4"), "{debug}");
    }

    #[test]
    fn mcp_add_args_debug_stdio_shows_program_not_args() {
        let args = McpAddArgs {
            name: "srv".into(),
            url: None,
            command: ["node", "server.js", "--token", "s3cr3t"]
                .map(String::from)
                .to_vec(),
        };
        let debug = format!("{args:?}");
        assert!(debug.contains("\"node\""), "{debug}");
        assert!(debug.contains("tokens: 4"), "{debug}");
        assert!(!debug.contains("s3cr3t"), "{debug}");
    }

    #[test]
    fn mcp_add_args_debug_header_before_url_redacts_program() {
        for first in ["--header=Authorization:s3cr3t", "-H"] {
            let args = McpAddArgs {
                name: "srv".into(),
                url: None,
                command: [first, "Authorization:s3cr3t", "--url", "https://x"]
                    .map(String::from)
                    .to_vec(),
            };
            let debug = format!("{args:?}");
            assert!(!debug.contains("s3cr3t"), "{debug}");
            assert!(debug.contains("\"<redacted>\""), "{debug}");
        }
    }

    #[test]
    fn redact_url_keeps_only_scheme_host_and_port() {
        for (url, want) in [
            (
                "https://user:s3cr3t@example.test:8443/mcp?key=s3cr3t#frag",
                "https://example.test:8443",
            ),
            ("https://example.test/s3cr3t/mcp", "https://example.test"),
            ("https://t@example.test", "https://example.test"),
            ("https://u:pa/ss@host/mcp", UNPARSEABLE_URL),
            ("https://u:p?ss@host", UNPARSEABLE_URL),
            ("u:s3cr3t@host/mcp", UNPARSEABLE_URL),
            ("https:u:s3cr3t@host", "https://host"),
            ("not a url?k=v", UNPARSEABLE_URL),
        ] {
            let got = redact_url(url);
            assert!(
                !got.contains("s3cr3t") && !got.contains("ss"),
                "{url} -> {got}"
            );
            assert_eq!(got, want, "{url}");
        }
    }

    #[test]
    fn mcp_add_args_debug_redacts_url() {
        let mut args = http_args(&[]);
        args.url = Some("https://u:s3cr3t@example.test/mcp?token=s3cr3t".into());
        let debug = format!("{args:?}");
        assert!(!debug.contains("s3cr3t"), "{debug}");
        assert!(debug.contains("\"https://example.test\""), "{debug}");
    }
}
