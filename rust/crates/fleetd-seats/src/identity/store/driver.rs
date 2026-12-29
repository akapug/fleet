//! The driver-neutral seam: every SQL capability the identity store needs, and nothing else.
//!
//! The shape (a value type, not a SQL string parser):

use std::path::Path;

use super::StoreError;

/// One SQL value.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteScope {
    /// No table but the writer's own log may be written.
    None,
    Identity,
    /// Fresh project/repository scope and its initial identities, not the ordinary writer or chat tables.
    ScopeIssue,
    /// Terminal effects on the exact issued scope; cannot add a project or touch chat.
    ScopeRetire,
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
pub trait Driver {
    /// Bind the database under `root` read-write, after the store's preflight has checked the root
    /// and created `state.sqlite3` 0600 when it was absent. Refuse when the engine cannot bound
    /// value/SQL lengths.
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

    fn reference_manifest(&mut self, statements: &[&str]) -> Result<Vec<Row>, StoreError>;

    /// Release the engine. Idempotent.
    fn close(&mut self);
}
