//! The file-backed stores `skutter`'s live engine runs on (#966), built and
//! wired in one place. The library defaults every seam to memory, so a head
//! that forgot one would lose credentials or `Always` grants at exit with no
//! error — [`Stores`] is the single value boot hands to the MCP scope
//! (`tokens`) and the executor (`grants`).

use std::path::Path;
use std::sync::Arc;

use crate::config::state_dir::{GRANTS_FILE, MCP_TOKENS_FILE};

use super::{FileGrantStore, McpTokenStore};

/// `skutter`'s managed-state files behind the library's in-memory seams.
pub struct Stores {
    pub grants: Arc<FileGrantStore>,
    pub tokens: Arc<McpTokenStore>,
}

impl Stores {
    /// The managed files in the state dir (`ENTANGLEMENT_STATE_DIR`).
    pub fn load() -> Self {
        Self {
            grants: Arc::new(FileGrantStore::load()),
            tokens: Arc::new(McpTokenStore::load()),
        }
    }

    /// The managed files under an explicit `dir` — the injection seam (#747).
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            grants: Arc::new(FileGrantStore::at(Some(dir.join(GRANTS_FILE)))),
            tokens: Arc::new(McpTokenStore::at(Some(dir.join(MCP_TOKENS_FILE)))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use entanglement_core::{ApprovalScope, SessionId, StoredAuth, TokenSet, TokenStore};
    use entanglement_runtime::policy::GrantStore;

    fn auth() -> StoredAuth {
        StoredAuth {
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
        }
    }

    /// What one process stored, the next one's token and grant stores see:
    /// every seam is backed by its file under the state dir.
    #[tokio::test]
    async fn tokens_and_grants_are_file_backed() {
        let dir = tempfile::tempdir().unwrap();
        let before = Stores::in_dir(dir.path());
        before.tokens.save("kb", &auth()).unwrap();
        before
            .grants
            .record(
                &SessionId::new("s"),
                "grep",
                None,
                ApprovalScope::Always,
                "build",
            )
            .await;

        let after = Stores::in_dir(dir.path());
        assert!(after.tokens.load("kb").unwrap().is_some());
        assert!(after
            .grants
            .is_granted(&SessionId::new("other"), "grep", None, "build"));
    }
}
