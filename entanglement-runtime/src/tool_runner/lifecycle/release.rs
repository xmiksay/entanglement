//! What the executor lets go of when a session ends or hibernates.

use entanglement_core::SessionId;

use crate::tool_runner::ladder::LadderCtx;

impl LadderCtx {
    /// Release `session`'s executor-side bookkeeping: it ended, or
    /// `hibernated` (#318) — torn down just like an ended one, so it is
    /// equally moot. Its persisted "always" grants survive; a resume
    /// rebuilds the rest.
    pub(in crate::tool_runner) fn release(&self, session: &SessionId, hibernated: bool) {
        // Fold the lifecycle transition into the agent registry
        // (#609, ADR-0162 §4) so `agent_send` can refuse a closed
        // or hibernated child instead of letting the supervisor's
        // lazy-`Prompt` path silently respawn it blank. A no-op
        // for a session this registry never tracked.
        if hibernated {
            self.registry.mark_hibernated(session);
        } else {
            self.registry.mark_closed(session);
            self.attendance.forget_session(session);
            self.interrupted.forget_session(session);
        }
        // Drop the closed session's in-memory grants (#174); persisted
        // "always" grants survive.
        self.grants.forget_session(session);
        // Its in-flight tool bookkeeping is moot once the session ends.
        self.cancels.forget_session(session);
        // Unwind the cards of its turn (ADR-0232): a parked spawn
        // would otherwise pin its `max_agents` slot forever, and a
        // resume re-offers a parked `ToolExec` (the loop clears the
        // dedupe set), which parks a fresh card. Unlike a `Stop`,
        // a background script's card stays: the script outlives the
        // session (a compaction successor inherits it, ADR-0231) and
        // nothing re-offers it.
        self.pending.stop_attached(session);
        // The active-skill posture tracking is moot once the
        // session is gone too (#400) — no `Done` will follow to
        // clear it otherwise.
        self.active_skill
            .lock()
            .expect("active-skill mutex poisoned")
            .remove(session);
        // `perm_modes`' entry is left in place like `active`'s — a
        // resume re-emits `ModeChanged` before anything reads it.
        // The plan-file staleness binding (#513) is moot too.
        self.plan_files.forget_session(session);
        self.workdirs.forget(session);
        // And its surface snapshot, delivered-schema set and
        // `<env>` date (ADR-0226, ADR-0202 §5) — a resume
        // re-snapshots at its first round.
        self.advertising.forget(session);
        // The loop-breaker's last-call tracker (#560, ADR-0196
        // §6) is equally session-scoped — nothing to break a
        // loop against once the session is gone.
        self.validation.forget(session);
        // The repeat-denial tracker (ADR-0207 §11) is per-turn
        // scoped, so it's moot once the session itself is gone.
        self.denials.clear(session);
    }
}
