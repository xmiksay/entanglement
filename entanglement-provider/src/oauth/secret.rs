//! Serde and equality glue for the OAuth client secret, held as a
//! [`SecretString`] from the moment it is parsed (#996).
//!
//! `SecretString` redacts its own `Debug` and has no `Serialize`, so a struct
//! carrying one cannot leak it into a log line, a panic message or an
//! accidental `to_string`. The structs that *must* write it back to disk opt in
//! field by field through [`serialize_exposed`].

use secrecy::{ExposeSecret, SecretString};
use serde::{Serialize, Serializer};

/// The single plaintext serialization point for a client secret.
///
/// Used only by `serialize_with` on fields whose `Serialize` exists to
/// *persist* the user's own credentials: [`super::OauthConfig`] (skutter writes
/// the `mcp:` section of the user's `config.yml` back on a live `/mcp add`),
/// [`super::StoredAuth`] (the token store) and
/// [`super::PendingWebAuthorization`] (an embedder's pending-flow store). Those
/// files already are the secret's home; writing anything else there (a redacted
/// placeholder) would silently destroy the credential on the next save.
pub(crate) fn serialize_exposed<S: Serializer>(
    secret: &Option<SecretString>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    secret
        .as_ref()
        .map(|s| s.expose_secret())
        .serialize(serializer)
}

/// Value equality for an optional secret — `SecretString` has no `PartialEq`
/// (comparing secrets is a deliberate act), but config structs that hold one
/// still need it.
pub(crate) fn same(a: &Option<SecretString>, b: &Option<SecretString>) -> bool {
    a.as_ref().map(|s| s.expose_secret()) == b.as_ref().map(|s| s.expose_secret())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct Holder {
        #[serde(serialize_with = "serialize_exposed")]
        secret: Option<SecretString>,
    }

    #[test]
    fn serializes_the_plaintext_or_null() {
        let some = Holder {
            secret: Some("s3cr3t".into()),
        };
        assert_eq!(
            serde_json::to_string(&some).unwrap(),
            r#"{"secret":"s3cr3t"}"#
        );
        let none = Holder { secret: None };
        assert_eq!(serde_json::to_string(&none).unwrap(), r#"{"secret":null}"#);
    }

    #[test]
    fn same_compares_the_exposed_values() {
        let a = Some(SecretString::from("x"));
        assert!(same(&a, &Some("x".into())));
        assert!(!same(&a, &Some("y".into())));
        assert!(!same(&a, &None));
        assert!(same(&None, &None));
    }
}
