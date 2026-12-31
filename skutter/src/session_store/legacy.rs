//! Reporting the pre-0.9 layout (#1108): root logs and the old `backups/`
//! directly under the store. This release cannot read them and never
//! modifies, prunes or deletes them — it only says so, once per surface:
//! `skutter sessions` prints [`SessionStore::legacy_notice`], the TUI resume
//! modal shows it as a status line, the startup prune logs it at debug, and
//! `run --resume`/`inspect session` of such an id fail with
//! [`SessionStore::missing_session`].

use std::path::Path;

use anyhow::{anyhow, Result};
use entanglement_core::SessionId;

use super::layout::Legacy;
use super::SessionStore;

impl Legacy {
    /// The one-line notice for what was found under `dir`; `None` when
    /// nothing was.
    pub fn notice(&self, dir: &Path) -> Option<String> {
        let dir = dir.display();
        let tail = "use the pre-0.9 layout this release cannot read; left untouched, \
                    delete them by hand";
        Some(match (self.logs, self.backups) {
            (0, false) => return None,
            (0, true) => format!(
                "the old backups/ directory at {dir} uses the pre-0.9 layout this release \
                 cannot read; left untouched, delete it by hand"
            ),
            (1, false) => format!(
                "1 log at {dir} uses the pre-0.9 layout this release cannot read; left \
                 untouched, delete it by hand"
            ),
            (n, false) => format!("{n} logs at {dir} {tail}"),
            (n, true) => format!("{n} log(s) and the old backups/ directory at {dir} {tail}"),
        })
    }
}

impl SessionStore {
    /// The pre-0.9 notice for this store, if it holds old-layout files.
    pub fn legacy_notice(&self) -> Result<Option<String>> {
        let layout = self.require_layout()?;
        Ok(layout.legacy()?.notice(layout.store()))
    }

    /// The error for a session id no conversation holds: the pre-0.9 one
    /// when `<store>/<id>.jsonl` exists (the old layout's root log), else
    /// "no session log".
    pub fn missing_session(&self, id: &SessionId) -> anyhow::Error {
        let legacy = self
            .layout()
            .and_then(|l| l.legacy_log(id).ok())
            .filter(|p| p.is_file());
        match legacy {
            Some(path) => anyhow!(
                "session `{id}` is a pre-0.9 log at {} this release cannot read; left \
                 untouched, delete it by hand",
                path.display()
            ),
            None => anyhow!("no session log for `{id}` in this directory — run `skutter sessions`"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(logs: usize, backups: bool) -> Option<String> {
        Legacy { logs, backups }.notice(Path::new("/s"))
    }

    #[test]
    fn notice_counts_logs_and_names_old_backups() {
        assert_eq!(legacy(0, false), None);
        assert_eq!(
            legacy(1, false).unwrap(),
            "1 log at /s uses the pre-0.9 layout this release cannot read; left untouched, \
             delete it by hand"
        );
        assert_eq!(
            legacy(3, false).unwrap(),
            "3 logs at /s use the pre-0.9 layout this release cannot read; left untouched, \
             delete them by hand"
        );
        assert!(legacy(2, true)
            .unwrap()
            .starts_with("2 log(s) and the old backups/ directory at /s use"));
        assert!(legacy(0, true)
            .unwrap()
            .starts_with("the old backups/ directory at /s uses"));
    }

    #[test]
    fn missing_session_names_a_pre_09_log_and_never_touches_it() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::at(temp.path());
        let old = temp.path().join("old.jsonl");
        std::fs::write(&old, "{}\n").unwrap();

        let err = store.missing_session(&SessionId::new("old")).to_string();
        assert!(err.contains("pre-0.9 log at"), "{err}");
        assert!(err.contains("delete it by hand"), "{err}");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "{}\n");

        let err = store.missing_session(&SessionId::new("nope")).to_string();
        assert!(err.starts_with("no session log for `nope`"), "{err}");
        // An escaping id is never joined onto the store to probe.
        let err = store.missing_session(&SessionId::new("../old")).to_string();
        assert!(err.starts_with("no session log"), "{err}");
    }

    #[test]
    fn legacy_notice_reports_the_store() {
        let temp = tempfile::tempdir().unwrap();
        let store = SessionStore::at(temp.path());
        assert_eq!(store.legacy_notice().unwrap(), None);
        std::fs::write(temp.path().join("a.jsonl"), "").unwrap();
        std::fs::write(temp.path().join("b.jsonl"), "").unwrap();
        let notice = store.legacy_notice().unwrap().unwrap();
        assert!(
            notice.starts_with(&format!("2 logs at {} use", temp.path().display())),
            "{notice}"
        );
    }
}
