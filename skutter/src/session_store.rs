//! The on-disk session store (#932): a directory per conversation under the
//! project's data dir, a JSONL file per session and a journal (#1106), its
//! listing, resume and retention. The
//! record types and the pure resume helpers stay in the library
//! (`entanglement_runtime::session_store`); callers import them from there.

use std::path::Path;

use entanglement_runtime::session_store::*;

mod id;
pub mod index;
pub mod journal;
pub mod layout;
mod legacy;
mod life;
pub mod line;
mod listing;
pub mod locate;
pub mod lock;
mod repair;
mod resume;
mod resume_check;
mod retention;
mod revive;
mod sink;
mod store;
mod succession;
mod tail;
pub mod writer;
pub use id::path_component;
pub use listing::{first_prompt_snippet, ConversationMeta};
pub use resume::Loaded;
pub use resume_check::{check_for_resume, resume_with_mode, Fallback, LaunchMode, ResumeCheck};
pub use revive::revived_with;
pub use sink::SinkWrite;
pub use store::{Conversations, SessionStore};
pub use succession::compacted_branch;

/// Sanitizes a path for safe filesystem use.
///
/// Replaces `/` and `\` with `-`, trims leading `-`.
/// Leaves all other bytes as-is (including spaces and Unicode).
///
/// # Known limitation
///
/// This is not collision-proof. Two distinct paths can map to the same folder
/// (e.g., `/a-b` and `/a/b`). A future hash-suffix disambiguator can be added
/// without breaking reads.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use skutter::session_store::safe_cwd_name;
/// assert_eq!(safe_cwd_name(Path::new("/mnt/nvme/agent")), "mnt-nvme-agent");
/// assert_eq!(safe_cwd_name(Path::new("/a-b")), "a-b");
/// assert_eq!(safe_cwd_name(Path::new("C:\\Users\\test")), "C:-Users-test");
/// ```
pub fn safe_cwd_name(cwd: &Path) -> String {
    let path_str = cwd.to_string_lossy();
    let mut result = path_str.replace(['/', '\\'], "-");
    result = result.trim_start_matches('-').to_string();
    result
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests_delete_prune;
#[cfg(test)]
mod tests_listing;
#[cfg(test)]
mod tests_log;
#[cfg(test)]
mod tests_meta;
#[cfg(test)]
mod tests_sessions;
