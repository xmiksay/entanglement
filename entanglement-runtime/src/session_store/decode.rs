//! Typed decoding of one stored log row: [`LogRecord::decode`] tells a
//! pre-0.9 log ([`RecordError::Unsupported`], ADR-0275) from a corrupt row,
//! so a reader branches on a variant, never on error text.

use serde::Deserialize;

use super::payload::{predates_start_mode, PRE_0_9_LOG};
use super::LogRecord;

/// Why a stored row did not decode into a [`LogRecord`].
#[derive(Debug)]
pub enum RecordError {
    /// The row is a pre-0.9 `SessionStarted` — it records no permission
    /// `mode` (ADR-0275). Not corruption: the whole log predates 0.9, which
    /// does not resume it; refuse it, don't cut it as a hole.
    Unsupported,
    /// Anything else that is not a valid row: a torn write, a bit flip, an
    /// unknown frame.
    Corrupt(serde_json::Error),
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str(PRE_0_9_LOG),
            Self::Corrupt(err) => write!(f, "undecodable session-log row: {err}"),
        }
    }
}

impl std::error::Error for RecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unsupported => None,
            Self::Corrupt(err) => Some(err),
        }
    }
}

impl LogRecord {
    /// Decode one stored row (a JSONL line, a DB text column).
    pub fn decode(row: &str) -> Result<Self, RecordError> {
        let value: serde_json::Value = serde_json::from_str(row).map_err(RecordError::Corrupt)?;
        Self::from_value(value)
    }

    /// Decode one stored row already parsed as JSON (a DB `jsonb` column).
    pub fn from_value(value: serde_json::Value) -> Result<Self, RecordError> {
        Self::deserialize(&value).map_err(|err| {
            match value.get("payload").is_some_and(predates_start_mode) {
                true => RecordError::Unsupported,
                false => RecordError::Corrupt(err),
            }
        })
    }
}

/// The error of a row an embedder could not decode, as
/// [`resumable_prefix`][super::resumable_prefix] reads it: only whether the
/// row is a pre-0.9 one ([`Truncation::Unsupported`][super::Truncation]).
/// An error type with no such notion keeps the default — every failed row is
/// [`Truncation::Corrupt`][super::Truncation] — with an empty
/// `impl RowError for MyError {}`.
pub trait RowError {
    /// Whether the row is a pre-0.9 log's `SessionStarted` (ADR-0275).
    fn unsupported(&self) -> bool {
        false
    }
}

impl RowError for RecordError {
    fn unsupported(&self) -> bool {
        matches!(self, Self::Unsupported)
    }
}

/// An `anyhow` chain is unsupported when it wraps a
/// [`RecordError::Unsupported`] anywhere.
impl RowError for anyhow::Error {
    fn unsupported(&self) -> bool {
        self.downcast_ref::<RecordError>()
            .is_some_and(RowError::unsupported)
    }
}

impl RowError for () {}
impl RowError for &str {}
impl RowError for String {}
impl RowError for serde_json::Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::OutEvent;

    const OLD_START: &str = r#"{"ts":1,"session":"r","payload":{"direction":"out","kind":"session_started","session":"r","parent":null,"agent":"general","model":null,"root":true,"ts":1}}"#;

    #[test]
    fn a_pre_0_9_start_is_unsupported_not_corrupt() {
        let err = LogRecord::decode(OLD_START).expect_err("pre-0.9 start");
        assert!(matches!(err, RecordError::Unsupported), "{err:?}");
        assert!(err.unsupported());
        assert_eq!(err.to_string(), PRE_0_9_LOG);
        let wrapped = anyhow::Error::new(err).context("loading");
        assert!(wrapped.unsupported());
    }

    #[test]
    fn a_0_9_start_decodes_and_other_breakage_is_corrupt() {
        let new = OLD_START.replace(r#""root":true"#, r#""mode":"plan","root":true"#);
        let record = LogRecord::decode(&new).expect("a 0.9 start");
        assert!(matches!(
            record.payload,
            super::super::LogPayload::Out(OutEvent::SessionStarted { mode, .. }) if mode == "plan"
        ));
        // A start broken some other way too, a torn line, a foreign frame.
        let broken = OLD_START.replace(r#""root":true"#, r#""root":"yes""#);
        for row in [broken.as_str(), &OLD_START[..40], r#"{"ts":1}"#] {
            let err = LogRecord::decode(row).expect_err("corrupt");
            assert!(matches!(err, RecordError::Corrupt(_)), "{row}: {err:?}");
            assert!(!err.unsupported());
        }
    }
}
