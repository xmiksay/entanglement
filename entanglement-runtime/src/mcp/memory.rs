//! The in-memory [`TokenStore`] (#966): the library never touches the
//! filesystem for MCP credentials, so a scope without a store of its own can
//! use this one — a credential lasts as long as the process. `skutter` plugs
//! in its managed `mcp-tokens.yml` instead.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use anyhow::Result;
use entanglement_core::{StoredAuth, TokenStore};

/// A [`TokenStore`] whose credentials last until the process exits.
#[derive(Default)]
pub struct InMemoryTokenStore {
    servers: Mutex<HashMap<String, StoredAuth>>,
}

impl InMemoryTokenStore {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, StoredAuth>> {
        self.servers.lock().expect("MCP token store mutex poisoned")
    }
}

impl TokenStore for InMemoryTokenStore {
    fn load(&self, server: &str) -> Result<Option<StoredAuth>> {
        Ok(self.lock().get(server).cloned())
    }

    fn save(&self, server: &str, auth: &StoredAuth) -> Result<()> {
        self.lock().insert(server.to_string(), auth.clone());
        Ok(())
    }

    fn delete(&self, server: &str) -> Result<()> {
        self.lock().remove(server);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::TokenSet;

    #[test]
    fn the_token_store_saves_loads_and_deletes() {
        let store = InMemoryTokenStore::default();
        let auth = StoredAuth {
            client_id: "cid".into(),
            client_secret: None,
            token_endpoint: "https://as.example/token".into(),
            revocation_endpoint: None,
            resource: None,
            tokens: TokenSet {
                access_token: "a".into(),
                refresh_token: None,
                token_type: "Bearer".into(),
                expires_at: None,
                scope: None,
            },
        };
        assert!(store.load("kb").unwrap().is_none());
        store.save("kb", &auth).unwrap();
        assert_eq!(store.load("kb").unwrap().unwrap().client_id, "cid");
        store.delete("kb").unwrap();
        store.delete("kb").unwrap();
        assert!(store.load("kb").unwrap().is_none());
    }
}
