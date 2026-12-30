//! The vendored rusqlite driver: the engine behind [`super::driver::Driver`].
//!
//! The progress handler that pays VM steps out of the statement budget needs a counter the store
//! owns; the limits that do not need it (payload/result/receipt bytes, items, depth) are enforced in
//! [`super::model`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{params, params_from_iter, Connection, OpenFlags, Transaction, TransactionBehavior};

use super::code;
use super::driver::{Driver, Row, Sql, Tx, WriteScope};
use super::model::Limits;
use super::StoreError;

/// Bound a byte limit to SQLite's positive `i32` domain so values above `i32::MAX` saturate
/// rather than wrapping negative (which `sqlite3_limit` treats as a read-only query).
fn sqlite_limit_i32(bytes: usize) -> i32 {
    i32::try_from(bytes).unwrap_or(i32::MAX)
}

fn writer_table(table: &str) -> bool {
    matches!(table, "operations" | "receipts" | "audit_outbox" | "authority")
}

/// Whether the current scope allows a write to `table`.
fn scope_permits(scope: WriteScope, table: &str) -> bool {
    if writer_table(table) {
        return true;
    }
    match scope {
        WriteScope::Any => true,
        WriteScope::None => false,
        WriteScope::Identity => matches!(
            table,
            "principals"
                | "seats"
                | "seat_incarnations"
                | "sessions"
                | "grants"
                | "identity_keys"
                | "identity_roles"
                | "rooms"
                | "messages"
                | "subscriptions"
                | "cursors"
        ),
        WriteScope::ScopeIssue => matches!(
            table,
            "projects" | "repos" | "principals" | "seats" | "seat_incarnations" | "sessions" | "grants" | "identity_keys"
        ),
        WriteScope::ScopeRetire => matches!(table, "identity_keys" | "grants" | "sessions" | "seat_incarnations"),
        WriteScope::Chat => matches!(table, "rooms" | "messages" | "subscriptions" | "cursors"),
    }
}

/// One `Sql` parameter as a rusqlite value.
fn sql_value(param: &Sql) -> rusqlite::types::Value {
    match param {
        Sql::Null => rusqlite::types::Value::Null,
        Sql::Int(value) => rusqlite::types::Value::Integer(*value),
        Sql::Text(value) => rusqlite::types::Value::Text(value.clone()),
        Sql::Blob(value) => rusqlite::types::Value::Blob(value.clone()),
    }
}

fn bind(params: &[Sql]) -> Vec<rusqlite::types::Value> {
    params.iter().map(sql_value).collect()
}

fn row_of(row: &rusqlite::Row<'_>, columns: usize) -> Result<Row, StoreError> {
    let mut out = Vec::with_capacity(columns);
    for index in 0..columns {
        out.push(match row.get_ref(index).map_err(sql_error)? {
            ValueRef::Null => Sql::Null,
            ValueRef::Integer(value) => Sql::Int(value),
            ValueRef::Real(_) => {
                // A real is never a value this store accepts (`_canonical` refuses floats).
                return Err(StoreError::new(
                    code::SCHEMA_UNSAFE,
                    "the store returned a real; no schema column stores one",
                ));
            }
            ValueRef::Text(bytes) => Sql::Text(
                std::str::from_utf8(bytes)
                    .map_err(|_| StoreError::new(code::SCHEMA_UNSAFE, "a text column is not UTF-8"))?
                    .to_owned(),
            ),
            ValueRef::Blob(bytes) => Sql::Blob(bytes.to_vec()),
        });
    }
    Ok(out)
}

/// The rows `sql` answers on `conn`: every one, or only the first when `first` (`fetchone`/`fetchall`).
fn rows_on(conn: &Connection, sql: &str, params: &[Sql], first: bool) -> Result<Vec<Row>, StoreError> {
    let mut statement = conn.prepare(sql).map_err(sql_error)?;
    let columns = statement.column_count();
    let mut rows = statement.query(params_from_iter(bind(params))).map_err(sql_error)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        out.push(row_of(row, columns)?);
        if first {
            break;
        }
    }
    Ok(out)
}

/// The shared write scope a body may narrow; also what the authorizer reads.
type SharedScope = Arc<Mutex<WriteScope>>;

/// A transaction body sees this engine.
struct TxView<'a> {
    conn: &'a Connection,
    scope: SharedScope,
}

impl Tx for TxView<'_> {
    fn execute(&mut self, sql: &str, params: &[Sql]) -> Result<usize, StoreError> {
        self.conn
            .execute(sql, params_from_iter(bind(params)))
            .map_err(sql_error)
    }

    fn query_one(&mut self, sql: &str, params: &[Sql]) -> Result<Option<Row>, StoreError> {
        Ok(rows_on(self.conn, sql, params, true)?.pop())
    }

    fn query_all(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Row>, StoreError> {
        rows_on(self.conn, sql, params, false)
    }

    fn narrow_writes(&mut self, scope: WriteScope) {
        if let Ok(mut held) = self.scope.lock() {
            *held = scope;
        }
    }
}

/// The engine: a vendored rusqlite `Connection`, opened read-write under the store root.
#[derive(Default)]
pub struct Sqlite {
    conn: Option<Connection>,
    limits: Limits,
}

impl Sqlite {
    /// An engine that bounds values and statements by `limits`.
    pub fn new(limits: Limits) -> Self {
        Sqlite {
            conn: None,
            limits,
        }
    }

    fn conn(&self) -> Result<&Connection, StoreError> {
        self.conn
            .as_ref()
            .ok_or_else(|| StoreError::new(code::STORE_CLOSED, "the store is not open"))
    }

    pub(super) fn is_open(&self) -> bool {
        self.conn.is_some()
    }
}

pub(super) fn retire_connection(
    root: &Path,
    bounds: &BTreeMap<String, i64>,
    batch: usize,
) -> Result<(BTreeMap<String, usize>, i64), StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(root.join("state.sqlite3"), flags).map_err(sql_error)?;
    conn.busy_timeout(std::time::Duration::ZERO).map_err(sql_error)?;
    conn.set_prepared_statement_cache_capacity(0);
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=OFF; PRAGMA synchronous=FULL;").map_err(sql_error)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false).map_err(sql_error)?;
    conn.execute_batch(
        "CREATE TEMP TABLE retiring (project_id TEXT NOT NULL, op_id TEXT NOT NULL, PRIMARY KEY (project_id, op_id)) WITHOUT ROWID;",
    ).map_err(sql_error)?;
    let mut retired: BTreeMap<String, usize> = bounds.keys().map(|k| (k.clone(), 0)).collect();
    for (namespace, &keep_count) in bounds {
        loop {
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate).map_err(sql_error)?;
            tx.execute("DELETE FROM temp.retiring", []).map_err(sql_error)?;
            tx.execute(
                "INSERT INTO temp.retiring SELECT project_id, op_id FROM \
                 (SELECT project_id, op_id, commit_seq FROM main.operations WHERE key_namespace=?1 ORDER BY commit_seq DESC LIMIT -1 OFFSET ?2) \
                 WHERE (project_id, op_id) NOT IN (SELECT project_id, op_id FROM main.messages) ORDER BY commit_seq LIMIT ?3",
                params![namespace, keep_count, batch as i64],
            ).map_err(sql_error)?;
            let taken = tx.query_row("SELECT count(*) FROM temp.retiring", [], |r| r.get::<_, i64>(0)).map_err(sql_error)? as usize;
            if taken > 0 {
                for table in ["audit_outbox", "receipts", "operations"] {
                    let sql = format!("DELETE FROM main.{table} WHERE (project_id, op_id) IN (SELECT project_id, op_id FROM temp.retiring)");
                    tx.execute(&sql, []).map_err(sql_error)?;
                }
                for table in ["audit_outbox", "receipts", "messages"] {
                    let mut stmt = tx.prepare(&format!("PRAGMA main.foreign_key_check({table})")).map_err(sql_error)?;
                    if stmt.query([]).map_err(sql_error)?.next().map_err(sql_error)?.is_some() {
                        return Err(StoreError::bare(code::SCHEMA_UNSAFE));
                    }
                }
                tx.commit().map_err(sql_error)?;
            } else {
                tx.rollback().map_err(sql_error)?;
            }
            *retired.entry(namespace.clone()).or_insert(0) += taken;
            if taken < batch { break; }
        }
    }
    if retired.values().any(|&n| n > 0) {
        let _: (i64, i64, i64) = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(sql_error)?;
    }
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).map_err(sql_error)?;
    Ok((retired, free))
}

impl Driver for Sqlite {
    fn open(&mut self, root: &Path) -> Result<(), StoreError> {
        let db = root.join("state.sqlite3");
        let conn = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql_error)?;
        conn.busy_timeout(std::time::Duration::ZERO)
            .map_err(sql_error)?;
        // Every statement re-prepares, so the authorizer sees each one (`cached_statements=0`).
        conn.set_prepared_statement_cache_capacity(0);
        let length = self
            .limits
            .max_payload_bytes
            .max(self.limits.max_result_bytes)
            .max(self.limits.max_receipt_bytes);
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, sqlite_limit_i32(length));
        conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, sqlite_limit_i32(self.limits.max_sql_bytes));
        self.conn = Some(conn);
        Ok(())
    }

    fn execute_in_tx(
        &mut self,
        body: &mut dyn FnMut(&mut dyn Tx) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let scope: SharedScope = Arc::new(Mutex::new(WriteScope::Any));
        let denied: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        {
            let scope = Arc::clone(&scope);
            let denied = Arc::clone(&denied);
            tx.authorizer(Some(
                move |context: rusqlite::hooks::AuthContext<'_>| {
                    use rusqlite::hooks::{AuthAction, Authorization};
                    let table = match context.action {
                        AuthAction::Insert { table_name }
                        | AuthAction::Update { table_name, .. }
                        | AuthAction::Delete { table_name } => Some(table_name),
                        AuthAction::Function { function_name } => {
                            return if function_name == "load_extension" {
                                Authorization::Deny
                            } else {
                                Authorization::Allow
                            };
                        }
                        _ => return Authorization::Allow,
                    };
                    let Some(table) = table else {
                        return Authorization::Allow;
                    };
                    let scope = scope.lock().map(|s| *s).unwrap_or(WriteScope::None);
                    if scope_permits(scope, table) {
                        Authorization::Allow
                    } else {
                        if let Ok(mut held) = denied.lock() {
                            *held = Some(table.to_owned());
                        }
                        Authorization::Deny
                    }
                },
            ));
        }
        let mut view = TxView {
            conn: &tx,
            scope: Arc::clone(&scope),
        };
        let outcome = body(&mut view);
        // `commit`/`rollback` consume the transaction, so the body's view must release its borrow
        // first. The authorizer is per-connection state: clear it before either way, so a later
        // transaction cannot inherit this body's scope.
        drop(view);
        tx.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>);
        let blocked = denied.lock().ok().and_then(|held| held.clone());
        match outcome {
            Ok(()) if blocked.is_none() => tx.commit().map_err(|err| {
                StoreError::new(
                    code::COMMIT_UNKNOWN,
                    format!(
                        "the commit did not report back ({}); retry the same key",
                        sql_error(err).text()
                    ),
                )
            }),
            Ok(()) => {
                let _ = tx.rollback();
                Err(StoreError::new(
                    code::MUTATION_DENIED,
                    format!("this verb may not write {}", blocked.unwrap_or_default()),
                ))
            }
            Err(err) => {
                let _ = tx.rollback();
                match blocked {
                    Some(table) => Err(StoreError::new(
                        code::MUTATION_DENIED,
                        format!("this verb may not write {table}"),
                    )),
                    None => Err(err),
                }
            }
        }
    }

    fn execute(&mut self, sql: &str, params: &[Sql]) -> Result<usize, StoreError> {
        self.conn()?
            .execute(sql, params_from_iter(bind(params)))
            .map_err(sql_error)
    }

    fn query_one(&mut self, sql: &str, params: &[Sql]) -> Result<Option<Row>, StoreError> {
        Ok(rows_on(self.conn()?, sql, params, true)?.pop())
    }

    fn query_all(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Row>, StoreError> {
        rows_on(self.conn()?, sql, params, false)
    }

    fn reference_manifest(&mut self, statements: &[&str]) -> Result<Vec<Row>, StoreError> {
        let scratch = Connection::open_in_memory().map_err(sql_error)?;
        for statement in statements {
            scratch.execute_batch(statement).map_err(sql_error)?;
        }
        rows_on(
            &scratch,
            "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' \
             ORDER BY type,name",
            &[],
            false,
        )
    }

    fn close(&mut self) {
        self.conn = None;
    }
}

fn sql_error(err: rusqlite::Error) -> StoreError {
    use rusqlite::ffi::ErrorCode;
    let rusqlite::Error::SqliteFailure(error, detail) = &err else {
        return StoreError::new(code::STORAGE_IO, detail_text(&err));
    };
    match error.code {
        ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StoreError::bare(code::STORAGE_BUSY),
        ErrorCode::DiskFull => StoreError::bare(code::BACKPRESSURE),
        ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase | ErrorCode::SchemaChanged => {
            StoreError::bare(code::SCHEMA_UNSAFE)
        }
        ErrorCode::AuthorizationForStatementDenied | ErrorCode::ConstraintViolation => {
            StoreError::bare(code::MUTATION_DENIED)
        }
        ErrorCode::OperationInterrupted => StoreError::bare(code::QUERY_LIMIT),
        ErrorCode::TooBig => StoreError::bare(code::INPUT_LIMIT),
        _ => {
            // SQLite's own sentence names a table or a constraint, never a value; a short one is
            // caller-safe and more useful than a bare code.
            let _ = detail;
            StoreError::new(code::STORAGE_IO, detail_text(&err))
        }
    }
}

fn detail_text(err: &rusqlite::Error) -> String {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(detail)) if detail.len() <= 120 => {
            format!("the engine refused: {detail}")
        }
        _ => "the engine refused".to_owned(),
    }
}

fn check_ro_store_files(root: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::MetadataExt;
    let uid = fleetd_infra::peer::effective_uid();
    let rmeta = std::fs::symlink_metadata(root).map_err(|_| StoreError::bare(code::FENCED))?;
    if !rmeta.is_dir() || rmeta.uid() != uid || rmeta.mode() & 0o077 != 0 {
        return Err(StoreError::bare(code::UNSAFE_PATH));
    }
    for (name, required) in [
        ("state.sqlite3", true),
        ("state.sqlite3-wal", false),
        ("state.sqlite3-shm", false),
        ("state.sqlite3-journal", false),
    ] {
        match std::fs::symlink_metadata(root.join(name)) {
            Ok(m) => {
                if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o077 != 0 {
                    return Err(StoreError::bare(code::UNSAFE_PATH));
                }
            }
            Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(StoreError::bare(code::STORAGE_IO)),
        }
    }
    Ok(())
}

/// A read-only SQLite opening of the store at `root` (`mode=ro`, `query_only`, never taking `writer.lock`), bounded by
/// the same limits as the writer's connection. Any path or open error is `Err`, so callers fail closed.
pub(super) fn open_ro(root: &Path, limits: &Limits) -> Result<Connection, StoreError> {
    check_ro_store_files(root)?;
    let db = root.join("state.sqlite3");
    let conn = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_error)?;
    conn.busy_timeout(std::time::Duration::from_millis(250))
        .map_err(sql_error)?;
    conn.set_prepared_statement_cache_capacity(0);
    let length = limits
        .max_payload_bytes
        .max(limits.max_result_bytes)
        .max(limits.max_receipt_bytes);
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, sqlite_limit_i32(length));
    conn.set_limit(
        Limit::SQLITE_LIMIT_SQL_LENGTH,
        sqlite_limit_i32(limits.max_sql_bytes),
    );
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .map_err(sql_error)?;
    Ok(conn)
}

impl Sqlite {
    /// Open a read-only `Driver` over `root` (`mode=ro`, `query_only=ON`, never taking `writer.lock`) so
    /// handover pre-warm can run `open::validate_schema` before `wait_gate` to fault pages into RAM.
    pub(super) fn open_ro_driver(root: &Path, limits: &Limits) -> Result<Self, StoreError> {
        let conn = open_ro(root, limits)?;
        Ok(Sqlite { conn: Some(conn), limits: *limits })
    }
}

/// The store's projects, each with its repository (`None` for a project with none), read through [`open_ro`]: a reader that never takes `writer.lock`, for a caller that runs while another opening (a front being replaced) holds the writer.
pub(super) fn project_repos_ro(root: &Path, limits: &Limits) -> Result<Option<super::shared::ProjectRepos>, StoreError> {
    if std::fs::symlink_metadata(root.join("state.sqlite3")).is_err() {
        return Ok(None);
    }
    let conn = open_ro(root, limits)?;
    let rows = rows_on(
        &conn,
        "SELECT p.project_id,r.repo_id FROM projects p LEFT JOIN repos r ON r.project_id=p.project_id",
        &[],
        false,
    )?;
    Ok(Some(
        rows.iter()
            .filter_map(|row| {
                let project = row.first().and_then(Sql::as_text)?;
                Some((project.to_owned(), row.get(1).and_then(Sql::as_text).map(str::to_owned)))
            })
            .collect(),
    ))
}

/// The live row of `public_key_hex` (unrevoked key, ACTIVE session, ACTIVE incarnation if any), `None` when there is
/// none, via a read-only SQLite open (`mode=ro`, never taking `writer.lock`). Any path, open, or query error returns
/// `Err` so callers fail closed.
pub(super) fn live_key_ro(root: &Path, limits: &Limits, public_key_hex: &str) -> Result<Option<super::shared::LiveKey>, StoreError> {
    let conn = open_ro(root, limits)?;
    let row = rows_on(
        &conn,
        "SELECT k.principal_id,k.session_id,s.incarnation_id,replace(k.label,' (new key)',''),k.seat_id \
         FROM identity_keys k JOIN sessions s USING (project_id,session_id) \
         JOIN projects p ON p.project_id=k.project_id \
         WHERE k.public_key_hex=? AND k.revoked=0 AND s.state='ACTIVE' \
         AND (s.incarnation_id IS NULL OR EXISTS (SELECT 1 FROM seat_incarnations i \
         WHERE i.project_id=s.project_id AND i.incarnation_id=s.incarnation_id \
         AND i.principal_id=s.principal_id AND i.state='ACTIVE'))",
        &[Sql::Text(public_key_hex.to_owned())],
        true,
    )?
    .pop();
    let text = |row: &[Sql], n: usize| row.get(n).and_then(Sql::as_text).map(str::to_owned);
    Ok(row.map(|r| super::shared::LiveKey { principal_id: text(&r, 0), session_id: text(&r, 1), incarnation_id: text(&r, 2), label: text(&r, 3), seat_id: text(&r, 4) }))
}

/// Whether another live key stands for `(project_id, principal_id, session_id)` with matching active
/// incarnation (if any), via a read-only SQLite open (`mode=ro`, never taking `writer.lock`). Any path,
/// open, or query error returns `Err` so callers fail closed.
pub(super) fn has_renewed_key_ro(
    root: &Path,
    limits: &Limits,
    public_key_hex: &str,
    project_id: &str,
    principal_id: &str,
    session_id: &str,
    incarnation_id: Option<&str>,
) -> Result<bool, StoreError> {
    let conn = open_ro(root, limits)?;
    let inc = incarnation_id.map_or(Sql::Null, |v| Sql::Text(v.to_owned()));
    let row = rows_on(
        &conn,
        "SELECT 1 FROM identity_keys k JOIN sessions s USING (project_id,session_id) \
         JOIN projects p ON p.project_id=k.project_id \
         WHERE k.project_id=? AND k.principal_id=? AND k.session_id=? \
         AND k.public_key_hex<>? AND k.revoked=0 AND s.state='ACTIVE' \
         AND s.incarnation_id IS ? \
         AND (s.incarnation_id IS NULL OR EXISTS (SELECT 1 FROM seat_incarnations i \
         WHERE i.project_id=s.project_id AND i.incarnation_id=s.incarnation_id \
         AND i.principal_id=s.principal_id AND i.state='ACTIVE'))",
        &[
            Sql::Text(project_id.to_owned()),
            Sql::Text(principal_id.to_owned()),
            Sql::Text(session_id.to_owned()),
            Sql::Text(public_key_hex.to_owned()),
            inc,
        ],
        true,
    )?
    .pop();
    Ok(row.is_some())
}

#[cfg(test)]
mod tests {
    use super::sqlite_limit_i32;

    #[test]
    fn sqlite_limit_i32_saturates_instead_of_wrapping_negative() {
        assert_eq!(sqlite_limit_i32(0), 0);
        assert_eq!(sqlite_limit_i32(65_536), 65_536);
        assert_eq!(sqlite_limit_i32(i32::MAX as usize), i32::MAX);
        assert_eq!(sqlite_limit_i32((i32::MAX as usize).saturating_add(1)), i32::MAX);
        assert_eq!(sqlite_limit_i32(usize::MAX), i32::MAX);
    }
}
