//! [`resumable_prefix`]: the embedder-side "cut a loaded log at its first
//! hole" helper (#723), so a DB-backed store stops re-implementing gap
//! truncation.

use super::{is_unsupported, LogPayload, LogRecord};

/// Where and why [`resumable_prefix`] cut a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truncation {
    /// The row at `index` is a [`LogPayload::Gap`] tombstone for `dropped`
    /// lost records.
    Gap { index: usize, dropped: u64 },
    /// The row at `index` could not be decoded by the embedder.
    Corrupt { index: usize },
    /// The row at `index` is a pre-0.9 log's `SessionStarted` (its error
    /// chain holds a [`RecordError::Unsupported`][super::RecordError],
    /// ADR-0275): the log predates 0.9 and is not supported. Refuse it —
    /// resuming the prefix (at most the opening `Prompt` of a prompt-started
    /// root, logged ahead of its start; empty for a `Spawn`-started one)
    /// would not resume that session.
    Unsupported { index: usize },
}

impl Truncation {
    /// Index (in the input rows) of the first row not in the prefix.
    pub fn index(&self) -> usize {
        match *self {
            Self::Gap { index, .. } | Self::Corrupt { index } | Self::Unsupported { index } => {
                index
            }
        }
    }
}

/// The part of a log that is safe to replay.
#[derive(Debug, Clone)]
pub struct ResumablePrefix {
    /// Every record before the first hole, in order.
    pub records: Vec<LogRecord>,
    /// `None` when the whole log was intact.
    pub truncation: Option<Truncation>,
}

impl ResumablePrefix {
    pub fn truncated(&self) -> bool {
        self.truncation.is_some()
    }
}

/// Cuts loaded log rows down to the prefix that is safe to resume from.
///
/// `rows` is the log as an embedder loaded it, one item per stored row: `Ok`
/// for a decoded [`LogRecord`], `Err` for a row it could not decode, in any
/// error type that converts into a `Box<dyn Error + Send + Sync>`
/// (`anyhow::Error`, `io::Error`, a driver's error, `String`, `&str`, a box;
/// `Infallible` for rows that never fail). The error is only asked
/// [`is_unsupported`] — a pre-0.9 row, a
/// [`RecordError::Unsupported`][super::RecordError] anywhere in its source
/// chain, cuts as [`Truncation::Unsupported`], any other as
/// [`Truncation::Corrupt`]; decode with [`LogRecord::decode`] to get the
/// typed error, and log it before passing it in if you need it.
/// The prefix ends just before the first `Gap` tombstone or undecodable row:
/// everything after a hole was recorded against a history replay can no
/// longer reconstruct, so it is dropped too. A `Retired` record (#720) is no
/// hole — it was decoded and retired on purpose — so it stays in the prefix
/// for `pair_records`/replay to skip like they always do.
///
/// This is the *truncate* policy, for embedders that prefer resuming the
/// intact head over refusing. The in-tree heads keep #104's stricter *refuse*
/// policy (`skutter`'s `session_store::check_for_resume`): both use
/// [`LogPayload::gap_dropped`] to decide what a gap is.
///
/// **Before a resumed session writes again, remove the hole.** Its new rows
/// land after the old tombstone, so the next load would cut at that same
/// first gap and silently drop everything done since. Either delete the
/// stored rows from [`Truncation::index`] onward before resuming under the
/// same id, or resume the prefix into a fresh session id with
/// `Holly::resume_copy` (a copy of the log's root, its sub-agents left out;
/// a plain `Holly::resume` refuses a log that never starts the id, #1025).
pub fn resumable_prefix<E: Into<Box<dyn std::error::Error + Send + Sync>>>(
    rows: impl IntoIterator<Item = Result<LogRecord, E>>,
) -> ResumablePrefix {
    let mut records = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        let record = match row {
            Ok(record) => record,
            Err(err) => {
                let truncation = match is_unsupported(&*err.into()) {
                    true => Truncation::Unsupported { index },
                    false => Truncation::Corrupt { index },
                };
                return ResumablePrefix {
                    records,
                    truncation: Some(truncation),
                };
            }
        };
        if let Some(dropped) = record.payload.gap_dropped() {
            return ResumablePrefix {
                records,
                truncation: Some(Truncation::Gap { index, dropped }),
            };
        }
        records.push(record);
    }
    ResumablePrefix {
        records,
        truncation: None,
    }
}

impl LogPayload {
    /// `Some(dropped)` for a [`LogPayload::Gap`] tombstone — the one
    /// definition of "a hole" every integrity check shares.
    pub fn gap_dropped(&self) -> Option<u64> {
        match self {
            Self::Gap { dropped } => Some(*dropped),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::{InMsg, SessionId};
    use std::convert::Infallible;

    /// A record whose session id doubles as its label, so a test can name
    /// which rows survived.
    fn prompt(label: &str) -> LogRecord {
        let sid = SessionId::new(label);
        LogRecord::new(sid.clone(), LogPayload::In(InMsg::prompt(sid, "hi")))
    }

    fn texts(prefix: &ResumablePrefix) -> Vec<String> {
        prefix
            .records
            .iter()
            .map(|r| r.session.to_string())
            .collect()
    }

    fn rec(p: LogPayload) -> Result<LogRecord, &'static str> {
        Ok(LogRecord::new(SessionId::new("root"), p))
    }

    #[test]
    fn intact_log_is_kept_whole() {
        let rows = vec![Ok::<_, Infallible>(prompt("a")), Ok(prompt("b"))];
        let prefix = resumable_prefix(rows);
        assert!(!prefix.truncated());
        assert_eq!(texts(&prefix), ["a", "b"]);
    }

    #[test]
    fn cuts_at_the_first_gap() {
        let rows = vec![
            Ok(prompt("a")),
            rec(LogPayload::Gap { dropped: 2 }),
            Ok(prompt("b")),
            rec(LogPayload::Gap { dropped: 5 }),
        ];
        let prefix = resumable_prefix(rows);
        assert_eq!(texts(&prefix), ["a"]);
        assert_eq!(
            prefix.truncation,
            Some(Truncation::Gap {
                index: 1,
                dropped: 2
            })
        );
    }

    #[test]
    fn cuts_at_the_first_corrupt_row() {
        let rows = vec![
            Ok(prompt("a")),
            Ok(prompt("b")),
            Err("bad json"),
            Ok(prompt("c")),
        ];
        let prefix = resumable_prefix(rows);
        assert_eq!(texts(&prefix), ["a", "b"]);
        assert_eq!(prefix.truncation, Some(Truncation::Corrupt { index: 2 }));
        assert_eq!(prefix.truncation.map(|t| t.index()), Some(2));
    }

    #[test]
    fn retired_records_are_not_gaps() {
        let rows = vec![
            Ok(prompt("a")),
            rec(LogPayload::Retired {
                kind: "set_agent".into(),
            }),
            Ok(prompt("b")),
        ];
        let prefix = resumable_prefix(rows);
        assert!(!prefix.truncated());
        assert_eq!(prefix.records.len(), 3);
        assert!(matches!(
            prefix.records[1].payload,
            LogPayload::Retired { .. }
        ));
    }

    /// A pre-0.9 log's opening `Prompt` precedes its mode-less start, so
    /// the prefix keeps that one row and names the log unsupported.
    #[test]
    fn a_pre_0_9_start_cuts_as_unsupported() {
        let old = r#"{"ts":1,"session":"r","payload":{"direction":"out","kind":"session_started","session":"r","parent":null,"agent":"general","model":null,"root":true,"ts":1}}"#;
        let opening = serde_json::to_string(&prompt("r")).expect("encode");
        let rows = [opening.as_str(), old, "not json"].map(LogRecord::decode);
        let prefix = resumable_prefix(rows);
        assert_eq!(texts(&prefix), ["r"]);
        assert_eq!(
            prefix.truncation,
            Some(Truncation::Unsupported { index: 1 })
        );
        let torn = resumable_prefix([opening.as_str(), "not json"].map(LogRecord::decode));
        assert_eq!(torn.truncation, Some(Truncation::Corrupt { index: 1 }));
    }

    /// A foreign row error (an I/O or driver error, a box) needs no impl of
    /// ours: corrupt unless a `RecordError::Unsupported` is in its chain.
    #[test]
    fn foreign_row_errors_cut_by_their_chain() {
        let io = [Ok(prompt("a")), Err(std::io::Error::other("disk"))];
        let prefix = resumable_prefix(io);
        assert_eq!(prefix.truncation, Some(Truncation::Corrupt { index: 1 }));
        type Boxed = Box<dyn std::error::Error + Send + Sync>;
        let old = r#"{"ts":1,"session":"r","payload":{"direction":"out","kind":"session_started","session":"r","parent":null,"agent":"general","model":null,"root":true,"ts":1}}"#;
        let unsupported = std::io::Error::other(LogRecord::decode(old).expect_err("pre-0.9"));
        let rows: [Result<LogRecord, Boxed>; 2] = [Err(Box::new(unsupported)), Ok(prompt("a"))];
        let prefix = resumable_prefix(rows);
        assert_eq!(
            prefix.truncation,
            Some(Truncation::Unsupported { index: 0 })
        );
        let rows: [Result<LogRecord, Boxed>; 1] = [Err("torn".into())];
        let prefix = resumable_prefix(rows);
        assert_eq!(prefix.truncation, Some(Truncation::Corrupt { index: 0 }));
    }

    #[test]
    fn hole_at_the_head_yields_an_empty_prefix() {
        let prefix = resumable_prefix(vec![Err::<LogRecord, _>("torn"), Ok(prompt("a"))]);
        assert!(prefix.records.is_empty());
        assert_eq!(prefix.truncation, Some(Truncation::Corrupt { index: 0 }));
    }
}
