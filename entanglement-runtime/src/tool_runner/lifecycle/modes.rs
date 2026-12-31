//! The executor's per-session permission-mode fold, which `ModeResolver`
//! and a running script (before each nested call, ADR-0243) read.

use std::collections::HashMap;
use std::sync::Mutex;

use entanglement_core::{OutEvent, SessionId};

/// Fold `ev` into `perm_modes`: a session's `SessionStarted` carries the
/// mode it starts under (ADR-0275), so a start-up `ModeChanged` lost to a
/// lagged broadcast never leaves the gate without one; every later
/// `ModeChanged` (an `InMsg::SetMode`, ADR-0207 stage 4) folds over it.
pub(super) fn fold(perm_modes: &Mutex<HashMap<SessionId, String>>, ev: &OutEvent) {
    let (session, mode) = match ev {
        OutEvent::SessionStarted { session, mode, .. }
        | OutEvent::ModeChanged { session, mode } => (session, mode),
        _ => return,
    };
    crate::tool_runner::lock_modes(perm_modes).insert(session.clone(), mode.clone());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(mode: &str) -> OutEvent {
        OutEvent::SessionStarted {
            session: SessionId::new("s"),
            parent: None,
            predecessor: None,
            agent: "general".into(),
            mode: mode.into(),
            model: None,
            root: true,
            ts: 0,
            user: None,
        }
    }

    #[test]
    fn the_start_seeds_the_mode_and_a_change_folds_over_it() {
        let modes = Mutex::new(HashMap::new());
        let sid = SessionId::new("s");
        let mode = |modes: &Mutex<HashMap<SessionId, String>>| modes.lock().unwrap()[&sid].clone();
        // No `ModeChanged` follows (lagged away): the start alone sets it.
        fold(&modes, &started("plan"));
        assert_eq!(mode(&modes), "plan");
        let changed = OutEvent::ModeChanged {
            session: sid.clone(),
            mode: "auto".into(),
        };
        fold(&modes, &changed);
        assert_eq!(mode(&modes), "auto");
        fold(
            &modes,
            &OutEvent::Done {
                session: sid.clone(),
                seq: 1,
            },
        );
        assert_eq!(mode(&modes), "auto", "other events leave it");
    }
}
