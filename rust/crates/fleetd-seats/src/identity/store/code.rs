//! `StoreError`: gen3's stable, non-sensitive refusal codes (`storage.py:103-133`).
//!
//! A code is what a dispatcher branches on and what a caller reads; the optional detail is a
//! caller-safe sentence and never a dump of an exception, a request, a context or a credential.
//! gen3's rule is kept word for word: "Only caller-safe, owner-authored diagnostics belong here,
//! never an exception, request or context dump."

use std::fmt;

/// Every refusal code this store can answer (`fleetd/storage.py`, `fleetd/seatauth.py`).
///
/// The first nine are the store's own (open, durability, space, schema, fence, I/O); the rest are
/// the identity writer's. A code this list does not name cannot be built, so a typo is a compile
/// error rather than a new wire word.
/// The engine cannot bound SQL/row sizes or has no driver (gen3 `RUNTIME_UNSUPPORTED`).
pub const RUNTIME_UNSUPPORTED: &str = "RUNTIME_UNSUPPORTED";
/// The journal is not WAL, or FULL sync did not take (gen3 `DURABILITY_UNAVAILABLE`).
pub const DURABILITY_UNAVAILABLE: &str = "DURABILITY_UNAVAILABLE";
/// The store hit its page or disk budget (gen3 `BACKPRESSURE`).
pub const BACKPRESSURE: &str = "BACKPRESSURE";
/// The on-disk schema is not the exact reference, or a receipt does not decode (gen3 `SCHEMA_UNSAFE`).
pub const SCHEMA_UNSAFE: &str = "SCHEMA_UNSAFE";
/// Another opening holds `writer.lock` (gen3 `WRITER_LOCKED`).
pub const WRITER_LOCKED: &str = "WRITER_LOCKED";
/// A marked inode moved under this opening, or the writer epoch is not ours (gen3 `FENCED`).
pub const FENCED: &str = "FENCED";
/// An I/O error the store cannot classify (gen3 `STORAGE_IO`).
pub const STORAGE_IO: &str = "STORAGE_IO";
/// The engine is busy or locked (gen3 `STORAGE_BUSY`).
pub const STORAGE_BUSY: &str = "STORAGE_BUSY";
/// The root path is not absolute, private, or is reached through a symlink (gen3 `UNSAFE_PATH`).
pub const UNSAFE_PATH: &str = "UNSAFE_PATH";
/// A limit or the settings policy is not what this release can prove (gen3 `INVALID_CONFIGURATION`).
pub const INVALID_CONFIGURATION: &str = "INVALID_CONFIGURATION";
/// A value the store cannot accept as written (gen3 `INVALID_INPUT`).
pub const INVALID_INPUT: &str = "INVALID_INPUT";
/// A payload, result or receipt is over its bound (gen3 `INPUT_LIMIT`).
pub const INPUT_LIMIT: &str = "INPUT_LIMIT";
/// The caller's capability, session or scope is not authorized (gen3 `AUTH_DENIED`).
pub const AUTH_DENIED: &str = "AUTH_DENIED";
/// A write body touched something its verb may not (gen3 `MUTATION_DENIED`).
pub const MUTATION_DENIED: &str = "MUTATION_DENIED";
/// A budget handler interrupted the statement (gen3 `QUERY_LIMIT`).
pub const QUERY_LIMIT: &str = "QUERY_LIMIT";
/// The commit's outcome is unknown; retry the SAME namespace/key (gen3 `COMMIT_UNKNOWN`).
pub const COMMIT_UNKNOWN: &str = "COMMIT_UNKNOWN";
/// The store is closed or poisoned (gen3 `STORE_CLOSED`).
pub const STORE_CLOSED: &str = "STORE_CLOSED";
/// The same idempotency key carried a different payload (gen3 `PAYLOAD_CONFLICT`).
pub const PAYLOAD_CONFLICT: &str = "PAYLOAD_CONFLICT";
/// The public key already names an identity, revoked or not (gen3 `KEY_TAKEN`).
pub const KEY_TAKEN: &str = "KEY_TAKEN";
/// The label already names a live identity in the project (gen3 `NAME_TAKEN`).
pub const NAME_TAKEN: &str = "NAME_TAKEN";

/// A committed relabel the store's own read does not answer (gen3 `STALE_RENAME_KEY`, `seatauth.py:477-478`).
pub const STALE_RENAME_KEY: &str = "STALE_RENAME_KEY";
/// No live identity of that label (gen3 `UNKNOWN_NAME`).
pub const UNKNOWN_NAME: &str = "UNKNOWN_NAME";
/// `kind` is neither `seat` nor `human` (gen3 `invalid_kind`, `seatauth.py:700`).
pub const INVALID_KIND: &str = "invalid_kind";
/// The handler's own request refusals, each gen3's word (`seatauth.py` `build`: `add` :690-718, `revoke` :905-911).
pub const INVALID_NAME: &str = "invalid_name";
pub const INVALID_KEY: &str = "invalid_key";
pub const INVALID_ROLE: &str = "invalid_role";
pub const INVALID_CAPABILITIES: &str = "invalid_capabilities";
pub const INVALID_PROJECT: &str = "invalid_project";
pub const INVALID_CAPABILITY_POLICY: &str = "invalid_capability_policy";
pub const CAPABILITY_NOT_HELD: &str = "capability_not_held";
pub const INVALID_DRY_RUN: &str = "invalid_dry_run";
pub const REVOKE_SELF: &str = "revoke_self";
/// Not a refusal: an `identity.add` that asks for exactly what holds rolls its operation back under this code and
/// answers `unchanged` (gen3 raises `Unchanged` inside the mutate, `seatauth.py:735-738`). Never sent.
pub const UNCHANGED: &str = "UNCHANGED";


/// A refusal with gen3's stable code and an optional caller-safe detail.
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

    /// A refusal carrying `code` and gen3's default sentence for it (`storage.py:113-121`): the
    /// scope refusal every `AUTH_DENIED` without its own detail answers with.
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
