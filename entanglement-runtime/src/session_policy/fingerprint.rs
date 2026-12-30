//! [`SessionPolicy::fingerprint`]: SHA-256 over a canonical, length-prefixed
//! encoding of every field, so neither map iteration order nor a field
//! boundary can make two different policies hash alike.

use sha2::{Digest, Sha256};

use super::SessionPolicy;

struct Hasher(Sha256);

impl Hasher {
    fn put(&mut self, bytes: impl AsRef<[u8]>) {
        let bytes = bytes.as_ref();
        self.0.update((bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }
}

pub(super) fn of(policy: &SessionPolicy) -> String {
    let mut h = Hasher(Sha256::new());
    h.put("session-policy/1");
    match &policy.skills {
        None => h.put("skills:live"),
        Some(registry) => {
            h.put("skills");
            for skill in registry.iter() {
                h.put(&skill.name);
                h.put(&skill.description);
                h.put(&skill.body);
                h.put(
                    skill
                        .root_dir
                        .as_ref()
                        .map_or(String::new(), |d| d.to_string_lossy().into_owned()),
                );
                h.put(skill.lib.as_ref().map_or("", |lib| &*lib.source));
            }
        }
    }
    match &policy.mcp {
        None => h.put("mcp:none"),
        Some(scope) => {
            h.put("mcp");
            h.put(&scope.key);
            h.put(if scope.token_store.is_some() {
                "store"
            } else {
                ""
            });
            let mut names: Vec<&String> = scope.servers.keys().collect();
            names.sort();
            for name in names {
                h.put(name);
                // Secrets go into the digest only: a changed credential is a
                // changed policy, and SHA-256 does not give it back.
                let config = serde_json::to_value(&scope.servers[name])
                    .map(|v| canonical(&v))
                    .unwrap_or_default();
                h.put(config);
            }
        }
    }
    h.put("libraries");
    for lib in &policy.script_libraries {
        h.put(&lib.name);
        h.put(&*lib.source);
    }
    h.put("skill-sets");
    for set in &policy.skill_sets {
        h.put(set);
    }
    match &policy.script_limits {
        None => h.put("limits:default"),
        Some(l) => h.put(format!(
            "limits:{}:{}:{:?}",
            l.instructions, l.memory, l.wall_clock
        )),
    }
    format!("{:x}", h.0.finalize())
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
