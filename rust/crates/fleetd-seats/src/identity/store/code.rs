
use std::fmt;

pub const RUNTIME_UNSUPPORTED: &str = "RUNTIME_UNSUPPORTED";
pub const DURABILITY_UNAVAILABLE: &str = "DURABILITY_UNAVAILABLE";
pub const BACKPRESSURE: &str = "BACKPRESSURE";
pub const SCHEMA_UNSAFE: &str = "SCHEMA_UNSAFE";
pub const WRITER_LOCKED: &str = "WRITER_LOCKED";
pub const FENCED: &str = "FENCED";
pub const STORAGE_IO: &str = "STORAGE_IO";
pub const STORAGE_BUSY: &str = "STORAGE_BUSY";
pub const UNSAFE_PATH: &str = "UNSAFE_PATH";
pub const INVALID_CONFIGURATION: &str = "INVALID_CONFIGURATION";
pub const INVALID_INPUT: &str = "INVALID_INPUT";
pub const INPUT_LIMIT: &str = "INPUT_LIMIT";
pub const AUTH_DENIED: &str = "AUTH_DENIED";
pub const MUTATION_DENIED: &str = "MUTATION_DENIED";
pub const QUERY_LIMIT: &str = "QUERY_LIMIT";
pub const COMMIT_UNKNOWN: &str = "COMMIT_UNKNOWN";
pub const STORE_CLOSED: &str = "STORE_CLOSED";
pub const PAYLOAD_CONFLICT: &str = "PAYLOAD_CONFLICT";
pub const KEY_TAKEN: &str = "KEY_TAKEN";
pub const NAME_TAKEN: &str = "NAME_TAKEN";

pub const STALE_RENAME_KEY: &str = "STALE_RENAME_KEY";
pub const UNKNOWN_NAME: &str = "UNKNOWN_NAME";
pub const INVALID_KIND: &str = "invalid_kind";
pub const INVALID_NAME: &str = "invalid_name";
pub const INVALID_KEY: &str = "invalid_key";
pub const INVALID_ROLE: &str = "invalid_role";
pub const INVALID_CAPABILITIES: &str = "invalid_capabilities";
pub const INVALID_PROJECT: &str = "invalid_project";
pub const INVALID_CAPABILITY_POLICY: &str = "invalid_capability_policy";
pub const CAPABILITY_NOT_HELD: &str = "capability_not_held";
pub const INVALID_DRY_RUN: &str = "invalid_dry_run";
pub const REVOKE_SELF: &str = "revoke_self";
pub const UNCHANGED: &str = "UNCHANGED";


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    /// One of [`code`].
    pub code: &'static str,
    /// A caller-safe sentence, or `None`.
    pub detail: Option<String>,
}

impl StoreError {
    /// A refusal carrying `code` and `detail`.
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        StoreError {
            code,
            detail: Some(detail.into()),
        }
    }

    pub fn bare(code: &'static str) -> Self {
        if code == AUTH_DENIED {
            return StoreError {
                code,
                detail: Some(
                    "the request's identity or actor/project/repository scope is not authorized; \
                     use your own already-authorized session for that scope, or ask its administrator"
                        .to_owned(),
                ),
            };
        }
        StoreError { code, detail: None }
    }

    /// The one-line form a caller embeds in a diagnostic: `CODE` or `CODE: detail`.
    pub fn text(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{}: {detail}", self.code),
            None => self.code.to_owned(),
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

impl std::error::Error for StoreError {}
