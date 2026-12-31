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

/// Whether `err`, or any error in its [`source`][std::error::Error::source]
/// chain, is a [`RecordError::Unsupported`]: the one test for "a pre-0.9 row"
/// through any wrapping — an `anyhow` context (pass `err.as_ref()`), a
/// `thiserror` `#[from]`/`#[source]` variant, a `Box<dyn Error>`, an
/// `io::Error::other(..)`. [`resumable_prefix`][super::resumable_prefix]
/// reads a row error with it.
pub fn is_unsupported(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |e| next_in_chain(*e))
        .any(|e| matches!(e.downcast_ref(), Some(RecordError::Unsupported)))
}

/// The error `err` wraps. An `io::Error`'s `source()` skips the error it
/// wraps (it returns that error's own source), so step into it by hand.
fn next_in_chain<'a>(
    err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a (dyn std::error::Error + 'static)> {
    match err
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::get_ref)
    {
        Some(inner) => Some(inner),
        None => err.source(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::OutEvent;

    const OLD_START: &str = r#"{"ts":1,"session":"r","payload":{"direction":"out","kind":"session_started","session":"r","parent":null,"agent":"general","model":null,"root":true,"ts":1}}"#;

    #[test]
    fn a_pre_0_9_start_is_unsupported_not_corrupt() {
        let err = LogRecord::decode(OLD_START).expect_err("pre-0.9 start");
        assert!(matches!(err, RecordError::Unsupported), "{err:?}");
        assert!(is_unsupported(&err));
        assert_eq!(err.to_string(), PRE_0_9_LOG);
    }

    #[derive(Debug, thiserror::Error)]
    enum StoreError {
        #[error("row {0}")]
        Row(#[from] RecordError),
    }

    fn old_start() -> RecordError {
        LogRecord::decode(OLD_START).expect_err("pre-0.9 start")
    }

    /// Found at any depth of the chain, not only on top (#1110 review).
    #[test]
    fn unsupported_is_found_through_any_wrapping() {
        let typed = StoreError::from(old_start());
        assert!(is_unsupported(&typed));
        let chained = anyhow::Error::new(StoreError::from(old_start()))
            .context("row 7")
            .context("loading");
        assert!(is_unsupported(chained.as_ref()));
        let boxed: Box<dyn std::error::Error + Send + Sync> = chained.into();
        assert!(is_unsupported(&*boxed));
        let corrupt = StoreError::from(LogRecord::decode("{").expect_err("torn"));
        assert!(!is_unsupported(&corrupt));
        assert!(!is_unsupported(&std::io::Error::other("disk")));
        let io = std::io::Error::other(StoreError::from(old_start()));
        assert!(is_unsupported(&io));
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
            assert!(!is_unsupported(&err));
        }
    }

    /// A frame of a variant retired before 0.9 (#1110) is corrupt, not
    /// unsupported: only a mode-less start marks a pre-0.9 log, and the
    /// retired-kind tolerance is gone.
    #[test]
    fn a_retired_kind_is_corrupt() {
        let row = r#"{"ts":1,"session":"s","payload":{"direction":"in","kind":"set_agent","session":"s","agent":"plan"}}"#;
        let err = LogRecord::decode(row).expect_err("retired kind");
        assert!(matches!(err, RecordError::Corrupt(_)), "{err:?}");
        assert!(!is_unsupported(&err));
    }
}
