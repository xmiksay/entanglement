//! What the dispatch seam knows about a script-issued call (ADR-0227): the
//! per-run approval cache, the detached flag, the run's clock, which
//! tools a script may never reach, how a background script follows its
//! session's compaction (ADR-0241), and how every script run re-reads its
//! session's mode per call (ADR-0243).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use entanglement_core::SessionId;

use crate::capability::{self, Capability};
use crate::mode::ModeTable;
use crate::tool_names::{MCP_TOOL, SCRIPT_TOOL};
use crate::tool_runner::lock_modes;
use crate::tools::ToolRegistry;

use super::{Dispatcher, Via};

/// One script run's state at the seam.
pub(crate) struct ScriptCall {
    /// Calls the user approved this run, keyed on tool + full input — an
    /// approved `edit` of one file never clears an edit of another.
    approved: Mutex<HashSet<String>>,
    /// Exact calls (graded name + full input) an unattended mode refused
    /// in this run (#1048): the script retrying one is refused again, never
    /// escalated — a different call, even under the same rule, is not a
    /// retry. Recorded only on a refusal, forgotten on a mode change.
    denied: Mutex<HashSet<String>>,
    /// A `background: true` run (#637): no session state transitions.
    pub detached: bool,
    posture: Posture,
    /// The session switched into a mode that read-grades scripts (#1048):
    /// a Run all / trusted posture no longer force-allows anything.
    demoted: AtomicBool,
    /// The script's wall clock — paused while a nested call's card parks
    /// (#1019).
    pub(crate) clock: Arc<crate::script::RunClock>,
}

/// How a script run's nested calls are cleared (ADR-0228).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Posture {
    /// Graded exactly like direct calls; an `Ask` prompts per call.
    AskPerCommand,
    /// The user chose **Run all** on the launch card: every nested `Ask`
    /// passes, except a floored write (its own card).
    RunAll,
    /// A `script.trusted` script: like Run all, floored writes included.
    Trusted,
    /// An embedder's test run (#1042): read-only — a call graded as a
    /// write or exec is refused, as is any call once its session is not
    /// live — then graded like a direct call, but an `Ask` is refused: it
    /// parks no card, records no grant and no denial.
    Test,
    /// Launched read-graded (#1048: in a mode that read-grades scripts):
    /// Ask per command, and **read-confined** for life — while neither the
    /// session's mode nor an ancestor's read-grades scripts, a call graded
    /// as anything but a read is refused: the launch never passed the new
    /// mode's card, so the script must be relaunched to act with its
    /// authority.
    ReadConfined,
}

impl ScriptCall {
    pub(crate) fn new(
        detached: bool,
        posture: Posture,
        clock: Arc<crate::script::RunClock>,
    ) -> Self {
        Self {
            approved: Mutex::default(),
            denied: Mutex::default(),
            detached,
            posture,
            demoted: AtomicBool::new(false),
            clock,
        }
    }

    /// Force-allow this run's nested calls. Explicit denies still win.
    pub(crate) fn run_all(&self) -> bool {
        matches!(self.posture, Posture::RunAll | Posture::Trusted) && !self.is_demoted()
    }

    /// An embedder's test run ([`Posture::Test`]).
    pub(crate) fn testing(&self) -> bool {
        self.posture == Posture::Test
    }

    /// Launched read-graded ([`Posture::ReadConfined`]).
    pub(crate) fn read_confined(&self) -> bool {
        self.posture == Posture::ReadConfined
    }

    pub(crate) fn trusted(&self) -> bool {
        self.posture == Posture::Trusted && !self.is_demoted()
    }

    /// Drop a Run all / trusted posture to Ask per command for the rest of
    /// the run: the session moved into a mode that read-grades a launch,
    /// where neither is ever granted (#1048). One way — the posture
    /// answered a card of a mode that no longer applies.
    pub(crate) fn demote(&self) {
        self.demoted.store(true, Ordering::Relaxed);
    }

    fn is_demoted(&self) -> bool {
        self.demoted.load(Ordering::Relaxed)
    }

    pub(super) fn was_approved(&self, tool: &str, input: &str) -> bool {
        self.approved
            .lock()
            .is_ok_and(|set| set.contains(&cache_key(tool, input)))
    }

    /// Forget this run's approvals: the session's mode changed, and each
    /// answered a call graded by the old mode (ADR-0243). Its refusals
    /// stay — they only keep a script's own retry from paging a person
    /// (#1048), never block a call the new mode allows.
    pub(crate) fn forget_decisions(&self) {
        if let Ok(mut set) = self.approved.lock() {
            set.clear();
        }
    }

    /// `input` with `key` set to the whole seconds left of the run, at
    /// least one: a self-bounded call (a shell `timeout`) ends within what
    /// is left of the run now. An input that is no object stays as it is.
    pub(super) fn with_budget(&self, input: &str, key: &str) -> String {
        let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(input) else {
            return input.to_string();
        };
        let left = self.clock.remaining().max(Duration::from_secs(1));
        obj.insert(key.into(), left.as_secs().into());
        serde_json::Value::Object(obj).to_string()
    }

    /// Whether this run was already refused exactly this call (graded
    /// name + input) unattended — a retry, which never escalates (#1048).
    /// Keyed like the session tracker's call repeat (graded name + the
    /// permission argument), so a retry varying only an unscoped field
    /// (a `timeout`) is still a retry.
    pub(super) fn was_refused(&self, graded: &str, arg: Option<&str>) -> bool {
        self.denied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&cache_key(graded, arg.unwrap_or("")))
    }

    /// Record that this run was refused this call unattended.
    pub(super) fn refused(&self, graded: &str, arg: Option<&str>) {
        self.denied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(cache_key(graded, arg.unwrap_or("")));
    }

    pub(super) fn approve(&self, tool: &str, input: &str) {
        if let Ok(mut set) = self.approved.lock() {
            set.insert(cache_key(tool, input));
        }
    }
}

impl Dispatcher {
    /// Before each nested call of a script run. A background run switches
    /// to the live successor of its session once the executor has folded
    /// its mode (ADR-0241), returning the new session on a switch. A blocking
    /// script's turn is parked on its own session, which can't compact under
    /// it, so only a detached run switches. Every run then follows its
    /// ancestors' compactions as the executor's chain does, re-reads its
    /// session's mode and limits, and forgets the run's approvals and
    /// refusals on a mode change (ADR-0243) — and drops its Run all /
    /// trusted posture once the session's mode or an ancestor's read-grades
    /// scripts (#1048). Between calls, never mid-call, so a call
    /// already graded or parked as the predecessor finishes as it began
    /// (ADR-0238 moves its card).
    pub(crate) fn follow_session(&mut self, script: &ScriptCall) -> Option<SessionId> {
        let switched = if script.detached {
            self.followable()
        } else {
            None
        };
        let moves: Vec<_> = self
            .chain
            .iter()
            .enumerate()
            .filter_map(|(i, link)| {
                let to = if i == 0 {
                    switched.clone()
                } else {
                    self.live_successor(link)
                };
                to.map(|to| (link.clone(), to))
            })
            .collect();
        let mode = self.mode_of(switched.as_ref().unwrap_or(&self.session));
        for (from, to) in &moves {
            rekey(&mut self.chain, from, to);
        }
        if let Some(to) = &switched {
            self.session = to.clone();
            // Only a detached run switches. Keeping the predecessor's lease
            // is defensive: the loop is serial and switches between calls,
            // so nothing parked as P is outstanding and nothing emits as P
            // afterwards today; one `Arc` keeps a future P emit safe
            // (ADR-0244).
            self.seq_leases.push(self.holly.seq_lease(to));
        }
        if let Some(mode) = mode {
            if mode != self.mode {
                // Decided under the old mode; the new one grades afresh.
                script.forget_decisions();
                self.limits = self
                    .mode_table
                    .get(&mode)
                    .map(|m| m.limits)
                    .unwrap_or_default();
                self.mode = mode;
            }
        }
        // A read-grading mode never force-allows a run (#1048) — checked per
        // call, as an ancestor's switch changes no mode of this session.
        if self.chain_read_grades() {
            script.demote();
        }
        switched
    }

    /// Whether `mode` read-grades a script launch
    /// ([`crate::mode::Mode::read_grades_scripts`], #1048: a rule of the mode
    /// denies the write or the exec class — the built-in `research`,
    /// `plan`): a launch is then graded on its read capability alone, runs
    /// read-confined and is never force-allowed. The mode's own class rules
    /// decide, so an agent's `disallowed_tools` or the ceiling denying
    /// `write` still refuses a launch in a mode that lets scripts write (a
    /// script carries write).
    pub(crate) fn read_grades(&self, mode: &str) -> bool {
        any_read_grades(&self.mode_table, [mode])
    }

    /// Whether the session's mode or any ancestor's — the chain the
    /// resolver grades every call across — read-grades scripts: what drops
    /// a running script's Run all / trusted posture and what a read-confined
    /// run must stay under to act beyond reads. An ancestor with no folded
    /// mode does not count; the resolver fails closed on it anyway.
    pub(crate) fn chain_read_grades(&self) -> bool {
        let ancestors: Vec<String> = self
            .chain
            .iter()
            .skip(1)
            .filter_map(|s| self.mode_of(s))
            .collect();
        let modes = std::iter::once(self.mode.as_str()).chain(ancestors.iter().map(String::as_str));
        any_read_grades(&self.mode_table, modes)
    }

    /// The session an approval's session grant and `http` host unlock are
    /// recorded under. A background script's card can be parked as the
    /// predecessor and answered after the compaction; recorded there, the
    /// grant would be lost with it, so it goes where the script's next call
    /// will be graded: [`followable`](Self::followable), else its session.
    pub(super) fn earner(&self, via: Via<'_>) -> SessionId {
        match via {
            Via::Script(sc) if sc.detached => {
                self.followable().unwrap_or_else(|| self.session.clone())
            }
            _ => self.session.clone(),
        }
    }

    /// The session a background script switches to (ADR-0241): the end of
    /// its session's compaction chain (`successor_of` already walks to the
    /// last link), once that is live and the executor has folded its mode.
    /// `None` when it never compacted; when the successor is not live (not
    /// started yet — a card there would carry seq 0 — or hibernated); or
    /// while its mode is unfolded — the resolver fails closed on an unseen
    /// session, and the serial fold handled its `SessionStarted` (which
    /// moves the predecessor's cards) first. One condition for the switch
    /// and for where a grant is recorded, so a grant always lands where the
    /// next call looks it up.
    fn followable(&self) -> Option<SessionId> {
        self.live_successor(&self.session)
    }

    /// [`followable`](Self::followable)'s condition for any `session`: the
    /// live end a detached card is homed on too (ADR-0242).
    fn live_successor(&self, session: &SessionId) -> Option<SessionId> {
        live_successor(&self.holly, &self.perm_modes, session)
    }

    /// What a run's pure embedder binding asks at call time for the session
    /// it acts as (ADR-0272): a detached run's successor the way
    /// [`follow_session`](Self::follow_session) finds it, `None` for a
    /// blocking run, which never switches.
    pub(crate) fn successor_probe(&self, detached: bool) -> Option<SuccessorProbe> {
        let (holly, modes) = (self.holly.clone(), self.perm_modes.clone());
        detached.then(|| -> SuccessorProbe {
            Arc::new(move |session: &SessionId| live_successor(&holly, &modes, session))
        })
    }

    /// `session`'s mode as the executor last folded it.
    fn mode_of(&self, session: &SessionId) -> Option<String> {
        lock_modes(&self.perm_modes).get(session).cloned()
    }
}

/// Whether any of `modes` read-grades scripts; a name not in `table` does not.
fn any_read_grades<'a>(table: &ModeTable, modes: impl IntoIterator<Item = &'a str>) -> bool {
    modes.into_iter().any(|m| {
        table
            .get(m)
            .is_some_and(crate::mode::Mode::read_grades_scripts)
    })
}

/// A session's live compaction successor, for a run that follows it.
pub(crate) type SuccessorProbe = Arc<dyn Fn(&SessionId) -> Option<SessionId> + Send + Sync>;

/// `session`'s live end when it is another session the executor has folded
/// a mode for — the successor a detached run follows.
fn live_successor(
    holly: &entanglement_core::Holly,
    modes: &Mutex<HashMap<SessionId, String>>,
    session: &SessionId,
) -> Option<SessionId> {
    Some(crate::pending::live_end(holly, session))
        .filter(|s| s != session && lock_modes(modes).contains_key(s))
}

/// Re-key `from` to its compaction successor `to`: its slot in the
/// ancestor chain.
fn rekey(chain: &mut [SessionId], from: &SessionId, to: &SessionId) {
    for link in chain.iter_mut().filter(|s| *s == from) {
        *link = to.clone();
    }
}

/// How much of the script's budget is left for it after a nested call is cut.
const GRACE: Duration = Duration::from_millis(300);

fn cache_key(tool: &str, input: &str) -> String {
    format!("{tool}\u{0}{input}")
}

impl Via<'_> {
    /// The timeout a nested call runs under: the script's remaining budget
    /// less a grace margin, so the script still gets to handle the error
    /// before its own deadline ends it. Exempt: a tool
    /// that declares itself [`script_unbounded`](crate::tools::Tool::script_unbounded).
    pub(super) fn budget(&self, unbounded: bool) -> Option<Duration> {
        match self {
            Via::Script(sc) if !unbounded => Some(sc.clock.remaining().saturating_sub(GRACE)),
            _ => None,
        }
    }
}

/// Why `tool` is out of a script's reach, or `None` when it may be called:
/// a nested `script`, the `mcp` envelope (a script calls `mcp::<server>::<tool>`
/// instead), and every runtime-owned/`Control` tool — those orchestrate the
/// session, and a script is not the session.
pub(super) fn unreachable(tool: &str, tools: &ToolRegistry) -> Option<String> {
    let owned = tool == SCRIPT_TOOL
        || tool == MCP_TOOL
        || capability::runtime_owned(tool).is_some()
        || crate::plan_tasks::is_state_tool(tool)
        || crate::tool_names::DISCOVERY_TOOLS.contains(&tool)
        || capability::capability_of(tool, tools) == Some([Capability::Control].as_slice());
    owned.then(|| format!("`{tool}` cannot be called from a script"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(secs: u64) -> Arc<crate::script::RunClock> {
        Arc::new(crate::script::RunClock::start(Duration::from_secs(secs)))
    }

    #[tokio::test]
    async fn the_cache_keys_on_the_full_input() {
        let sc = ScriptCall::new(false, Posture::AskPerCommand, clock(5));
        sc.approve("edit", r#"{"path":"a"}"#);
        assert!(sc.was_approved("edit", r#"{"path":"a"}"#));
        assert!(!sc.was_approved("edit", r#"{"path":"b"}"#));
        assert!(!sc.was_approved("write", r#"{"path":"a"}"#));
    }

    /// #1048: a switch into a read-grading mode drops a force-allowing
    /// posture for good; a test run never had one.
    #[tokio::test]
    async fn a_demoted_run_force_allows_nothing() {
        for posture in [Posture::RunAll, Posture::Trusted] {
            let sc = ScriptCall::new(false, posture, clock(5));
            assert!(sc.run_all());
            sc.demote();
            assert!(!sc.run_all() && !sc.trusted(), "{posture:?}");
        }
        let test = ScriptCall::new(false, Posture::Test, clock(5));
        test.demote();
        assert!(test.testing() && !test.run_all());
    }

    /// #1048: a retry is the exact call refused — another call under the
    /// same rule is not one; a mode change or a new run starts clean.
    #[tokio::test]
    async fn a_retry_is_the_exact_call_refused() {
        let sc = ScriptCall::new(false, Posture::AskPerCommand, clock(5));
        let (build, dist) = (Some("rm -r build"), Some("rm -r dist"));
        assert!(!sc.was_refused("bash", build));
        sc.refused("bash", build);
        assert!(sc.was_refused("bash", build));
        assert!(!sc.was_refused("bash", dist), "same rule, another call");
        assert!(!sc.was_refused("read", build), "another graded name");
        let fresh = ScriptCall::new(false, Posture::AskPerCommand, clock(5));
        assert!(!fresh.was_refused("bash", build), "a new run starts clean");
        sc.approve("bash", r#"{"command":"rm -r dist"}"#);
        sc.forget_decisions();
        assert!(!sc.was_approved("bash", r#"{"command":"rm -r dist"}"#));
        assert!(
            sc.was_refused("bash", build),
            "a mode change keeps refusals"
        );
    }

    #[tokio::test]
    async fn only_a_read_graded_launch_is_read_confined() {
        let confined = ScriptCall::new(false, Posture::ReadConfined, clock(5));
        assert!(confined.read_confined() && !confined.run_all() && !confined.testing());
        for posture in [Posture::AskPerCommand, Posture::RunAll, Posture::Test] {
            assert!(!ScriptCall::new(false, posture, clock(5)).read_confined());
        }
    }

    #[tokio::test]
    async fn the_budget_is_filled_with_whole_seconds_left() {
        let sc = ScriptCall::new(false, Posture::AskPerCommand, clock(5));
        let filled: serde_json::Value =
            serde_json::from_str(&sc.with_budget(r#"{"command":"ls"}"#, "timeout")).unwrap();
        assert_eq!(filled["command"], "ls");
        assert!(filled["timeout"]
            .as_u64()
            .is_some_and(|t| (1..=5).contains(&t)));
        assert_eq!(sc.with_budget("[1]", "timeout"), "[1]");
    }

    /// #1048: one read-grading mode anywhere on the chain is enough — the
    /// session's own or an ancestor's.
    #[test]
    fn any_mode_on_the_chain_read_grades() {
        let table = ModeTable::builtin().expect("built-in modes");
        assert!(any_read_grades(&table, ["build", "research"]));
        assert!(any_read_grades(&table, ["plan"]));
        assert!(!any_read_grades(&table, ["build", "auto"]));
        assert!(!any_read_grades(&table, ["unknown"]));
        assert!(!any_read_grades(&table, []));
    }

    #[test]
    fn rekey_moves_the_chain_slot() {
        let (p, s, child) = (
            SessionId::new("p"),
            SessionId::new("s"),
            SessionId::new("child"),
        );
        let mut chain = vec![child.clone(), p.clone()];
        rekey(&mut chain, &p, &s);
        assert_eq!(chain, vec![child, s]);
    }

    #[test]
    fn runtime_owned_tools_and_envelopes_are_unreachable() {
        let tools = ToolRegistry::new();
        for tool in [
            "script",
            "mcp",
            "agent",
            "agent_send",
            "poll",
            "ask_user",
            "propose_plan",
            "request_mode",
            "update_tasks",
            "list_mcp",
            "mcp_tools",
            "load_skill",
        ] {
            assert!(unreachable(tool, &tools).is_some(), "{tool}");
        }
        for tool in ["read", "bash", "http", "mcp__gh__search"] {
            assert!(unreachable(tool, &tools).is_none(), "{tool}");
        }
    }

    #[tokio::test]
    async fn an_unbounded_tool_keeps_its_own_timeout() {
        let sc = ScriptCall::new(false, Posture::AskPerCommand, clock(5));
        let via = Via::Script(&sc);
        assert!(via.budget(true).is_none());
        assert!(via
            .budget(false)
            .is_some_and(|d| d <= Duration::from_secs(5)));
        assert!(Via::Model.budget(false).is_none());
    }
}
