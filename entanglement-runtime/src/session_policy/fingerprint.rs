//! [`SessionPolicy::fingerprint`]: HMAC-SHA256 under the engine's key over a
//! canonical encoding of every field — every value length-prefixed, every
//! list count-prefixed, maps in sorted order — so neither iteration order
//! nor a value or list boundary can make two different policies encode
//! alike. Keyed because the digest is persisted and broadcast while the
//! encoding holds MCP headers and tokens: without the key, a weak secret
//! could be guessed offline against it. HMAC is written out over `sha2`
//! (RFC 2104) rather than pulling in another crate for twenty lines.

use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::SessionPolicy;

/// SHA-256's block size, the HMAC pad length.
const BLOCK: usize = 64;

/// An HMAC-SHA256 computation fed incrementally.
pub(super) struct Hmac {
    inner: Sha256,
    outer_key: [u8; BLOCK],
}

impl Hmac {
    pub(super) fn new(key: &[u8]) -> Self {
        let mut padded = [0u8; BLOCK];
        if key.len() > BLOCK {
            padded[..32].copy_from_slice(&Sha256::digest(key));
        } else {
            padded[..key.len()].copy_from_slice(key);
        }
        let mut inner = Sha256::new();
        inner.update(padded.map(|b| b ^ 0x36));
        Self {
            inner,
            outer_key: padded.map(|b| b ^ 0x5c),
        }
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        self.inner.update(bytes);
    }

    pub(super) fn hex(self) -> String {
        let mut outer = Sha256::new();
        outer.update(self.outer_key);
        outer.update(self.inner.finalize());
        format!("{:x}", outer.finalize())
    }
}

struct Encoder(Hmac);

impl Encoder {
    fn count(&mut self, n: usize) {
        self.put((n as u64).to_le_bytes());
    }

    fn put(&mut self, bytes: impl AsRef<[u8]>) {
        let bytes = bytes.as_ref();
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }
}

pub(super) fn of(policy: &SessionPolicy, key: &[u8]) -> String {
    let mut h = Encoder(Hmac::new(key));
    h.put("session-policy/4");
    match &policy.skills {
        None => h.put("skills:live"),
        Some(registry) => {
            h.put("skills");
            h.count(registry.iter().count());
            for skill in registry.iter() {
                h.put(&skill.name);
                h.put(&skill.description);
                h.put(&skill.body);
                match &skill.root_dir {
                    None => h.put("root:none"),
                    Some(dir) => h.put(dir.as_os_str().as_encoded_bytes()),
                }
            }
        }
    }
    match &policy.mcp {
        None => h.put("mcp:none"),
        Some(scope) => {
            h.put("mcp");
            h.put(&scope.key);
            // The store's identity, not its content (reading it would be
            // I/O): a swapped store is a changed policy. Its own stable
            // `identity()` when it has one; else its address, stable only
            // within one process.
            match &scope.token_store {
                None => h.put("store:none"),
                Some(store) => match store.identity() {
                    Some(id) => {
                        h.put("store:id");
                        h.put(id);
                    }
                    None => {
                        h.put("store:addr");
                        h.put((Arc::as_ptr(store) as *const () as usize).to_le_bytes());
                    }
                },
            }
            let mut names: Vec<&String> = scope.servers.keys().collect();
            names.sort();
            h.count(names.len());
            for name in names {
                h.put(name);
                match serde_json::to_value(&scope.servers[name]) {
                    Ok(config) => h.put(canonical(&config)),
                    Err(e) => h.put(format!("config:unserializable:{e}")),
                }
            }
        }
    }
    h.put("libraries");
    h.count(policy.script_libraries.len());
    for lib in &policy.script_libraries {
        h.put(&lib.name);
        h.put(lib.source());
        match &lib.description {
            None => h.put("desc:none"),
            Some(d) => {
                h.put("desc");
                h.put(d);
            }
        }
    }
    match &policy.binding_sets {
        None => h.put("binding-sets:default"),
        Some(sets) => {
            // The selection is a set (`BindingSets::select` sorts and
            // dedups), so order and repeats must not move the digest.
            let sets: std::collections::BTreeSet<&String> = sets.iter().collect();
            h.put("binding-sets");
            h.count(sets.len());
            for set in sets {
                h.put(set);
            }
        }
    }
    match &policy.script_limits {
        None => h.put("limits:default"),
        Some(l) => {
            h.put("limits");
            h.put((l.instructions as u64).to_le_bytes());
            h.put((l.memory as u64).to_le_bytes());
            match l.wall_clock {
                None => h.put("wall:none"),
                Some(d) => h.put(d.as_nanos().to_le_bytes()),
            }
        }
    }
    h.0.hex()
}

/// `value` as JSON with every object's keys sorted, whatever map type
/// `serde_json` was built with.
fn canonical(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&map[k])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"test-key";

    fn with_sets(sets: Option<&[&str]>) -> String {
        let policy = SessionPolicy {
            binding_sets: sets.map(|s| s.iter().map(|n| n.to_string()).collect()),
            ..SessionPolicy::default()
        };
        of(&policy, KEY)
    }

    /// The binding-set selection hashes as the set it selects: order and
    /// repeats leave the digest alone; none (the defaults) and an empty
    /// selection still differ.
    #[test]
    fn binding_sets_hash_as_a_sorted_set() {
        let ab = with_sets(Some(&["a", "b"]));
        assert_eq!(ab, with_sets(Some(&["b", "a"])));
        assert_eq!(ab, with_sets(Some(&["b", "a", "b"])));
        assert_ne!(ab, with_sets(Some(&["a"])));
        assert_ne!(with_sets(None), with_sets(Some(&[])));
    }
}
