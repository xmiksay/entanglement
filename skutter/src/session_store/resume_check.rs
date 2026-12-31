//! The pre-resume checks every in-tree resume path shares (`skutter run
//! --resume`, both TUI resume entry points and `serve`'s rejoin): refuse a
//! gapped log (#104), and name each rebuilt session whose agent the catalog
//! no longer carries.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{bail, Result};
use entanglement_core::{Holly, InMsg, OutEvent, SessionId, DEFAULT_AGENT};
use entanglement_runtime::session_store::pair_records;

use super::succession::predecessors;
use super::{integrity_gap, LogPayload, LogRecord};

/// One resumed session whose agent the catalog no longer carries — a user
/// or project agent removed since the log was written. Replay folds only a
/// known agent, so the session resumes under a fallback; the head says so.
/// Its mode is unaffected: it rides the log (ADR-0275).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fallback {
    pub session: SessionId,
    pub root: bool,
    /// The agent the session last named.
    pub missing: String,
    /// What replay actually resumes it as: the last agent it named that the
    /// catalog still carries, else `general` (replay's base seed).
    pub resumed_as: String,
}

impl Fallback {
    /// The one line a resume head prints for this session.
    pub fn note(&self) -> String {
        let who = if self.root {
            "session".to_string()
        } else {
            format!("session `{}`", self.session)
        };
        format!(
            "note: {who} used agent `{}`, which is no longer defined; resuming as `{}`",
            self.missing, self.resumed_as
        )
    }
}

/// What resuming a log entails beyond the replay itself.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResumeCheck {
    /// Sessions resume will rebuild under a fallback agent, in log order.
    pub fallbacks: Vec<Fallback>,
}

/// The root a resume of `records` targets: the last root no later
/// `SessionStarted` names as its compaction predecessor — a conversation's
/// merged stream carries its compacted-away roots' records (ADR-0234), and
/// none of them is the one resumed (ADR-0243).
fn resumed_root(records: &[LogRecord], succeeded: &HashSet<SessionId>) -> Option<SessionId> {
    let mut roots: Vec<&SessionId> = Vec::new();
    for record in records {
        if let LogPayload::Out(OutEvent::SessionStarted { session, root, .. }) = &record.payload {
            if *root && !roots.contains(&session) {
                roots.push(session);
            }
        }
    }
    roots
        .into_iter()
        .rev()
        .find(|r| !succeeded.contains(*r))
        .cloned()
}

#[derive(Default)]
struct Seen {
    root: bool,
    live: bool,
    last_named: Option<String>,
    effective: Option<String>,
}

/// Checks a root log before resume: refuses a log with a gap tombstone
/// (#104 — replay would fold an incomplete conversation), and lists every
/// session resume will rebuild whose last-named agent `known` does not
/// carry. `known` mirrors replay, which folds a `SessionStarted`/
/// `AgentChanged` only for a known agent.
pub fn check_for_resume(
    records: &[LogRecord],
    known: impl Fn(&str) -> bool,
) -> Result<ResumeCheck> {
    if let Some(dropped) = integrity_gap(records) {
        anyhow::bail!(
            "its session log is missing {dropped} record(s) dropped during recording, so \
             replay would reconstruct an incomplete conversation. Start a fresh session instead."
        );
    }
    let mut order: Vec<SessionId> = Vec::new();
    let mut seen: HashMap<SessionId, Seen> = HashMap::new();
    for record in records {
        let LogPayload::Out(ev) = &record.payload else {
            continue;
        };
        let (sid, name) = match ev {
            OutEvent::SessionStarted { session, agent, .. }
            | OutEvent::AgentChanged { session, agent } => (session, agent),
            OutEvent::SessionEnded { session, .. }
            | OutEvent::SessionHibernated { session, .. } => {
                if let Some(s) = seen.get_mut(session) {
                    s.live = false;
                }
                continue;
            }
            _ => continue,
        };
        if !seen.contains_key(sid) {
            order.push(sid.clone());
        }
        let s = seen.entry(sid.clone()).or_default();
        if let OutEvent::SessionStarted { root, .. } = ev {
            s.root = *root;
            s.live = true;
        }
        s.last_named = Some(name.clone());
        if known(name) {
            s.effective = Some(name.clone());
        }
    }
    // `resume_with_mode` also revives each child the root's hibernate put
    // down (ADR-0247): it is rebuilt like a live one, so it gets the same
    // note.
    let succeeded = predecessors(records);
    let revived = resumed_root(records, &succeeded)
        .map(|root| super::revived_with(records, &root))
        .unwrap_or_default();
    let mut check = ResumeCheck::default();
    for sid in order {
        let Some(s) = seen.remove(&sid) else {
            continue;
        };
        // Resume rebuilds the root plus every still-live child (ADR-0112) —
        // never a compacted-away root the merged stream carries.
        if succeeded.contains(&sid) || !(s.root || s.live || revived.contains(&sid)) {
            continue;
        }
        let Some(missing) = s.last_named.filter(|name| !known(name)) else {
            continue;
        };
        check.fallbacks.push(Fallback {
            session: sid,
            root: s.root,
            missing,
            resumed_as: s.effective.unwrap_or_else(|| DEFAULT_AGENT.to_string()),
        });
    }
    Ok(check)
}

/// A head's launch-time mode choice (#752): `--mode`, else config `mode:`.
/// Every head — `run`, the implicit one-shot, the TUI — resolves it once, the
/// same way, and applies it to a fresh session and to a resume alike.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchMode {
    pub mode: Option<String>,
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
            mode: cli.or(config),
        })
    }
}

/// Resumes `root` from `records` under `mode` (`--mode` > config `mode:`),
/// then each descendant its own hibernate put down ([`super::revived_with`],
/// ADR-0247), parents first, from the same records — core's cascade skips a
/// child its log shows hibernated, so its parked card would never come back.
/// `mode` then goes out as an ordinary `SetMode` on the root, cascading as
/// usual and keeping the model's "changed from" mode notice. It is sent
/// after `Holly::resume`, so a re-offered parked call is graded under the
/// replayed mode first; a narrower `--mode`/config mode applies after.
pub async fn resume_with_mode(
    holly: &Holly,
    root: &SessionId,
    records: &[LogRecord],
    mode: Option<String>,
) -> Result<()> {
    // One shared slice: each child's resume clones the `Arc`, not the log.
    let replay: Arc<[_]> = pair_records(records).into();
    holly.resume(root.clone(), replay.clone()).await?;
    // Before the `SetMode` below, so its cascade reaches them too.
    for child in super::revived_with(records, root) {
        holly.resume(child, replay.clone()).await?;
    }
    if let Some(mode) = mode {
        holly
            .send(InMsg::SetMode {
                session: root.clone(),
                mode,
            })
            .await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "resume_check_tests.rs"]
mod tests;
