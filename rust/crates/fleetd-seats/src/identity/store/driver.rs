//! The driver-neutral seam: every SQL capability the identity store needs, and nothing else.
//!
//! Why a seam at all. gen3 `fleetd/storage.py` talks to `sqlite3` directly. gen5 decided SQLite
//! through a vendored `rusqlite` (bundled) (`PLAN.md`, "DECIDED SQLite via vendored rusqlite
//! (bundled) for the identity, chat-search, fab and front stores"), and `rust/.cargo/config.toml`
//! replaces crates-io with `rust/vendor`. [`super::sqlite::Sqlite`] is that binding's driver; the
//! seam keeps the store's policy (open/migrate, the PRAGMA sequence, the one-transaction writer)
//! independent of any one engine and testable without one.
//!
//! The shape (a value type, not a SQL string parser):
//!
//! * [`Driver::open`] binds the database under the store root that the preflight already checked.
//!   A driver that cannot bound SQL and row sizes the way gen3's `setlimit` does
//!   (`storage.py:265-276`) must refuse `RUNTIME_UNSUPPORTED` here, exactly as gen3 does when the
//!   runtime has no `setlimit`: an unbounded engine is not this store.
//! * [`Driver::execute_in_tx`] runs the body inside `BEGIN IMMEDIATE` and `COMMIT`s only when the
//!   body returns `Ok`; on `Err` (or a panic unwinding through it) it rolls the whole transaction
//!   back. A commit that fails after the body succeeded is `COMMIT_UNKNOWN` (gen3 `storage.py:600-604`):
//!   retry the SAME namespace/key, never mint a new one.
//! * [`Tx`] is what a write body gets: the sole transaction's statement surface. gen3 additionally
//!   installed a SQLite authorizer that narrowed which tables a callback could write
//!   (`_callback_authorizer`, `storage.py:882-891`); [`Tx::narrow_writes`] carries that narrowing to
//!   a driver that can enforce it (the vendored rusqlite driver does, in [`super::sqlite`]), while a
//!   scripted fake ignores it. The writer narrows every `validate` body to [`WriteScope::None`] and
//!   every `mutate` body to the verb's own tables, so a body written outside its scope is refused by
//!   the engine, not merely by convention.
//! * [`Driver::reference_manifest`] builds a scratch database from the given statements in the
//!   driver's own memory and returns its `sqlite_schema` manifest, so the schema check stays in
//!   `open.rs` (gen3 `storage.py:151-154`, `_manifest`).
//!
//! [`Unlinked`] is what a build with no SQLite driver binds: every call refuses
//! `RUNTIME_UNSUPPORTED` and names what to link. It is not a silent success and not a fake store.

use std::path::Path;

use super::code;
use super::StoreError;

/// One SQL value. The store's schema stores text and integers; blobs are the encoded receipts and
/// audit events. A real is never written or accepted (gen3 `_canonical` refuses floats).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sql {
    /// SQL NULL.
    Null,
    /// A 64-bit integer.
    Int(i64),
    /// Text.
    Text(String),
    /// Bytes (receipts, audit events).
    Blob(Vec<u8>),
}

impl Sql {
    /// The text, when this is text.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Sql::Text(value) => Some(value),
            _ => None,
        }
    }

    /// The integer, when this is an integer.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Sql::Int(value) => Some(*value),
            _ => None,
        }
    }

    /// The bytes, when this is a blob.
    pub fn as_blob(&self) -> Option<&[u8]> {
        match self {
            Sql::Blob(value) => Some(value),
            _ => None,
        }
    }
}

/// One result row, in the column order the statement named.
pub type Row = Vec<Sql>;

/// Which tables a transaction body may write, mirroring gen3's authorizer
/// (`_callback_authorizer`, `storage.py:882-891`): reads and non-`load_extension` functions are always
/// allowed; a write is allowed only to the tables the scope names, plus the writer's own log tables.
///
/// The opening runs under [`WriteScope::Any`]; a verb's transaction starts under
/// [`WriteScope::None`] (so a read-only `validate` callback writes nothing, as gen3's `_writable =
/// frozenset()` does) and [`Tx::narrow_writes`] raises it to the verb's own tables before `mutate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteScope {
    /// No table but the writer's own log may be written.
    None,
    /// gen3's `_IDENTITY_VERBS` set: the identity tables (and, as gen3 unions it, the chat tables).
    Identity,
    /// Fresh project/repository scope and its initial identities, not the ordinary writer or chat tables.
    ScopeIssue,
    /// Terminal effects on the exact issued scope; cannot add a project or touch chat.
    ScopeRetire,
    /// gen3's `_CHAT_TABLES` set: the chat tables only.
    Chat,
    /// Anything (the opening's create-or-migrate).
    Any,
}

/// The sole transaction's statement surface, handed to a write body.
pub trait Tx {
    /// Run one statement; the rows it changed.
    fn execute(&mut self, sql: &str, params: &[Sql]) -> Result<usize, StoreError>;
    /// The first row, or `None`.
    fn query_one(&mut self, sql: &str, params: &[Sql]) -> Result<Option<Row>, StoreError>;
    /// Every row.
    fn query_all(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Row>, StoreError>;
    /// Set what the rest of this body may write. A driver that enforces a write allowlist honours it;
    /// the default ignores it (a scripted fake, or a build with no engine).
    fn narrow_writes(&mut self, _scope: WriteScope) {}
}

/// A SQL engine the identity store can run on.
///
/// Implementors map their engine's errors onto [`StoreError`] with gen3's codes
/// (`storage.py:113-128`): busy/locked is `STORAGE_BUSY`, full is `BACKPRESSURE`, corrupt/not-a-db/
/// schema is `SCHEMA_UNSAFE`, authorization/constraint is `MUTATION_DENIED`, interrupt is
/// `QUERY_LIMIT`, too-big is `INPUT_LIMIT`, and anything else is `STORAGE_IO`.
pub trait Driver {
    /// Bind the database under `root` read-write, after the store's preflight has checked the root
    /// and created `state.sqlite3` 0600 when it was absent. Refuse `RUNTIME_UNSUPPORTED` when the
    /// engine cannot bound value/SQL lengths.
    fn open(&mut self, root: &Path) -> Result<(), StoreError>;

    /// `BEGIN IMMEDIATE`; run `body`; `COMMIT` only on `Ok`, else roll back everything.
    fn execute_in_tx(
        &mut self,
        body: &mut dyn FnMut(&mut dyn Tx) -> Result<(), StoreError>,
    ) -> Result<(), StoreError>;

    /// One statement outside a transaction (PRAGMAs, `_validate_schema`'s reads).
    fn execute(&mut self, sql: &str, params: &[Sql]) -> Result<usize, StoreError>;

    /// The first row outside a transaction.
    fn query_one(&mut self, sql: &str, params: &[Sql]) -> Result<Option<Row>, StoreError>;

    /// Every row outside a transaction.
    fn query_all(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Row>, StoreError>;

    /// Build a scratch database from `statements` in the driver's own memory and return its
    /// `sqlite_schema` manifest (`storage.py:151-154`). Only the schema check calls this.
    fn reference_manifest(&mut self, statements: &[&str]) -> Result<Vec<Row>, StoreError>;

    /// Release the engine. Idempotent.
    fn close(&mut self);
}

/// The driver a build with no SQLite binding has. Every call is a refusal that names the gap; a
/// caller that reaches it learns what to link instead of reading an empty store as an enrolled one.
#[derive(Debug, Default)]
pub struct Unlinked;

impl Unlinked {
    fn refuse(what: &str) -> StoreError {
        StoreError::new(
            code::RUNTIME_UNSUPPORTED,
            format!(
                "{what}: no SQLite driver is linked into this build; link the vendored rusqlite \
                 binding (PLAN.md, the SQLite decision) and open the store on it"
            ),
        )
    }
}

impl Driver for Unlinked {
    fn open(&mut self, _root: &Path) -> Result<(), StoreError> {
        Err(Self::refuse("identity store open"))
    }

    fn execute_in_tx(
        &mut self,
        _body: &mut dyn FnMut(&mut dyn Tx) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        Err(Self::refuse("identity store transaction"))
    }

    fn execute(&mut self, _sql: &str, _params: &[Sql]) -> Result<usize, StoreError> {
        Err(Self::refuse("identity store statement"))
    }

    fn query_one(&mut self, _sql: &str, _params: &[Sql]) -> Result<Option<Row>, StoreError> {
        Err(Self::refuse("identity store read"))
    }

    fn query_all(&mut self, _sql: &str, _params: &[Sql]) -> Result<Vec<Row>, StoreError> {
        Err(Self::refuse("identity store read"))
    }

    fn reference_manifest(&mut self, _statements: &[&str]) -> Result<Vec<Row>, StoreError> {
        Err(Self::refuse("identity store schema check"))
    }

    fn close(&mut self) {}
}
