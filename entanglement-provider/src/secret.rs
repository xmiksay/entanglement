//! Serde and equality glue for credentials held as [`SecretString`] from the
//! moment they are parsed (#996, #997): OAuth client secrets and tokens, MCP
//! server headers and env, `http_auth` headers and cookies.
//!
//! `SecretString` redacts its own `Debug` and has no `Serialize`, so a struct
//! carrying one cannot leak it into a log line, a panic message or an
//! accidental `to_string`. The structs that *must* write it back to disk opt in
//! field by field through [`serialize_exposed`]; the ones that need value
//! equality use [`same`]. A URL that may embed one is shown only through
//! [`redact_url`].

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

use secrecy::{ExposeSecret, SecretString};
use serde::{Serialize, Serializer};

mod origin;

pub use origin::redact_url;
pub(crate) use origin::{send_redacted, shown_origin, url_origin};

/// A field shape holding secrets: a bare [`SecretString`], an `Option` of one,
/// or a `HashMap`/`BTreeMap` whose *values* are secrets (the keys — header or
/// variable names — are not).
pub trait SecretField {
    /// Serialize in plaintext, in exactly the shape the same type with
    /// `String` in place of `SecretString` would have.
    fn serialize_exposed<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    /// Compare the exposed values.
    fn same(&self, other: &Self) -> bool;
}

impl SecretField for SecretString {
    fn serialize_exposed<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.expose_secret())
    }
    fn same(&self, other: &Self) -> bool {
        self.expose_secret() == other.expose_secret()
    }
}

impl<T: SecretField> SecretField for Option<T> {
    fn serialize_exposed<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().map(Exposed).serialize(serializer)
    }
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Some(a), Some(b)) => a.same(b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl<K: Serialize + Eq + Hash, V: SecretField> SecretField for HashMap<K, V> {
    fn serialize_exposed<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(k, v)| (k, Exposed(v))))
    }
    fn same(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(k, v)| other.get(k).is_some_and(|o| v.same(o)))
    }
}

impl<K: Serialize + Ord, V: SecretField> SecretField for BTreeMap<K, V> {
    fn serialize_exposed<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(k, v)| (k, Exposed(v))))
    }
    fn same(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(k, v)| other.get(k).is_some_and(|o| v.same(o)))
    }
}

/// Borrowed adapter giving a [`SecretField`] a plaintext `Serialize`.
struct Exposed<'a, T>(&'a T);

impl<T: SecretField> Serialize for Exposed<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_exposed(serializer)
    }
}

/// The single plaintext serialization point for a secret, for
/// `#[serde(serialize_with = "…")]`.
///
/// Used only on fields whose `Serialize` exists to *persist* the user's own
/// credentials: the OAuth config, MCP server headers/env (skutter writes the
/// `mcp:` section of the user's `config.yml` back on a live `/mcp add`), the
/// token store's `StoredAuth`/`TokenSet` and an embedder's pending web-flow
/// entry. Those files already are the secret's home; writing anything else
/// there (a redacted placeholder) would silently destroy the credential on the
/// next save.
pub fn serialize_exposed<T: SecretField, S: Serializer>(
    secret: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    secret.serialize_exposed(serializer)
}

/// Value equality for a secret field — `SecretString` has no `PartialEq`
/// (comparing secrets is a deliberate act), but config structs that hold one
/// still need it.
pub fn same<T: SecretField>(a: &T, b: &T) -> bool {
    a.same(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct Holder {
        #[serde(serialize_with = "serialize_exposed")]
        secret: Option<SecretString>,
    }

    #[derive(Serialize)]
    struct Maps {
        #[serde(serialize_with = "serialize_exposed")]
        bare: SecretString,
        #[serde(serialize_with = "serialize_exposed")]
        tree: BTreeMap<String, SecretString>,
        #[serde(serialize_with = "serialize_exposed")]
        hash: HashMap<String, SecretString>,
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
    fn serializes_bare_and_map_values_in_plaintext() {
        let maps = Maps {
            bare: "b".into(),
            tree: [("A".to_string(), "1".into()), ("B".to_string(), "2".into())].into(),
            hash: [("H".to_string(), "h".into())].into(),
        };
        assert_eq!(
            serde_json::to_string(&maps).unwrap(),
            r#"{"bare":"b","tree":{"A":"1","B":"2"},"hash":{"H":"h"}}"#
        );
    }

    #[test]
    fn same_compares_the_exposed_values() {
        let a = Some(SecretString::from("x"));
        assert!(same(&a, &Some("x".into())));
        assert!(!same(&a, &Some("y".into())));
        assert!(!same(&a, &None));
        assert!(same::<Option<SecretString>>(&None, &None));
    }

    #[test]
    fn same_compares_maps_by_key_and_value() {
        let map = |pairs: &[(&str, &str)]| -> HashMap<String, SecretString> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), SecretString::from(*v)))
                .collect()
        };
        assert!(same(&map(&[("A", "1")]), &map(&[("A", "1")])));
        assert!(!same(&map(&[("A", "1")]), &map(&[("A", "2")])));
        assert!(!same(&map(&[("A", "1")]), &map(&[("B", "1")])));
        assert!(!same(&map(&[("A", "1")]), &map(&[("A", "1"), ("B", "2")])));
    }
}
