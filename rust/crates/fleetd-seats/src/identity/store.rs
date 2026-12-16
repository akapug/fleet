//! The identity store: schema, open/migrate, the one-transaction writer, and `identity.add`.
//!
//! This is the port of gen3 `fleetd/storage.py` and the store half of `fleetd/seatauth.py` into the
//! crate that owns identity. gen5 decided SQLite through a vendored `rusqlite` (bundled) for the
//! identity store (PLAN.md), and [`sqlite::Sqlite`] is that binding's [`driver::Driver`]. The store's
//! policy — preflight and fences, the PRAGMA and durability sequence, schema validation and
//! migration, the single-transaction operation log with its receipt and audit chain, and the
//! enrolment write — is ported against the seam so it is testable without an engine; the engine is
//! the trait's real implementation. [`driver::Unlinked`] is the driver a caller binds when it has no
//! engine: it refuses `RUNTIME_UNSUPPORTED` and names the gap, never a silent success.
//!
//! Modules:
//!
//! * [`code`] — gen3's stable refusal codes and [`StoreError`].
//! * [`model`] — the limits, identifiers, and the canonical payload encoding.
//! * [`splitter`] — the pure-Rust statement splitter (gen3 used `sqlite3.complete_statement`).
//! * [`driver`] — the seam: `open`, `execute_in_tx` under `BEGIN IMMEDIATE`, `query_one`,
//!   `query_all`, `reference_manifest`, and the per-body write scope.
//! * [`sqlite`] — the vendored rusqlite engine: `setlimit`, the WAL/FULL open, the authorizer, and
//!   gen3's error-code mapping.
//! * [`open`] — `storage.py:190-474`: preflight, PRAGMAs, schema/reference validation, migration.
//! * [`write`] — `storage.py:913-1040`: authorize, dedup, operation row, mutate, result, receipt,
//!   audit; and `seatauth._enrol`.
//! * [`add`] — `identity.add` (`seatauth.py:685-751`).
//! * [`revoke`] — `identity.revoke` (`seatauth.py:903-939`) and its preview (`_preview_revoke`).
//! * [`reconcile`] — `identity.reconcile` (`seatauth.py:834-901`), with the legacy integrator stamp.
//! * [`promote`] — `identity.promote` (`seatauth.py:552-617`), the `fleet seat role` and `fleet seat grant` writer.
//! * [`bootstrap`] — the first administrator on a cold root (`Store.bootstrap`, `storage.py:757-820`), and the import
//!   of gen3's identities export.
//! * [`shared`] — the one opening a process holds per root, which the front, duty 2's handlers and the rename share.
//!
//! The schema lives in `schema.sql` beside this module, `include_str!`d byte for byte from gen3
//! `53b388d0:fleetd/schema.sql` (git blob `ec8968bb1df8c07656abe6d0d8ef82bc9374293b`).
//!
//! Naming: the schema's noun "store" reads as "identity store" here, so a path that calls this
//! module reaches `identity::store::open(...)` with no second meaning.
#![allow(clippy::module_inception)]

pub mod add;
pub mod bind;
pub mod bootstrap;
pub mod code;
pub mod driver;
pub mod grant;
pub mod model;
pub mod open;
pub mod promote;
pub mod reconcile;
pub mod rename;
pub mod retire;
pub mod revoke;
pub(crate) mod scope;
pub use scope::{ISSUE as SCOPE_ISSUE, RETIRE as SCOPE_RETIRE};
pub mod shared;
pub mod splitter;
pub mod sqlite;
pub mod write;

pub use code::StoreError;
pub use driver::{Driver, Row, Sql, Tx, Unlinked, WriteScope};
pub use model::Limits;
pub use open::{open, schema_statements, Opened, Opening};
pub use sqlite::Sqlite;
pub use rename::{enrolled, EnrolledRow, Renamed};
pub use write::{Context, Enrolment, Receipt};

/// Project IDs in this namespace can only be minted by the scoped writer, never imported.
/// The namespace may deny an import; it is not proof of scope ownership for any writer.
const ISSUED_PROJECT_PREFIX: &str = "fleetd-scope-v1:";

/// A recording fake driver for the teeth that need no SQLite: it answers from a scripted table set and
/// remembers every statement, so a test can assert the EXACT SQL sequence a branch emits (the order
/// of the one-transaction write, the PRAGMAs of the open, the statements of the schema check) without
/// an engine. It is not a SQL engine and it is not the store: the teeth that need a real engine run
/// in [`super::engine`] on the vendored rusqlite driver.
#[cfg(test)]
#[allow(dead_code)]
mod fake {
    use std::collections::VecDeque;
    use std::path::Path;

    use super::driver::{Driver, Row, Sql, Tx};
    use super::StoreError;

    /// What the fake answers for the next `query_one`/`query_all` call, keyed by a substring of the SQL.
    #[derive(Debug, Default, Clone)]
    pub struct Script {
        /// Substring → rows to answer, consumed in order per call.
        answers: Vec<(String, VecDeque<Vec<Row>>)>,
        /// Substring → the refusal to answer instead.
        refusals: Vec<(String, StoreError)>,
        /// Substring → the number of rows an `execute` reports.
        affected: Vec<(String, usize)>,
    }

    impl Script {
        /// A fresh script with no answers (every query is `None`/empty).
        pub fn new() -> Self {
            Self::default()
        }

        /// Answer the next query whose SQL contains `needle` with `rows` for its next call, then the next.
        pub fn answers(&mut self, needle: &str, rows: Vec<Row>) -> &mut Self {
            match self.answers.iter_mut().find(|(n, _)| n == needle) {
                Some((_, queue)) => queue.push_back(rows),
                None => {
                    let mut queue = VecDeque::new();
                    queue.push_back(rows);
                    self.answers.push((needle.to_owned(), queue));
                }
            }
            self
        }

        /// Refuse the next query/execute whose SQL contains `needle` with `error`.
        pub fn refuse(&mut self, needle: &str, error: StoreError) -> &mut Self {
            self.refusals.push((needle.to_owned(), error));
            self
        }

        /// Report `n` affected rows for the next `execute` whose SQL contains `needle`.
        pub fn affected(&mut self, needle: &str, n: usize) -> &mut Self {
            self.affected.push((needle.to_owned(), n));
            self
        }

        fn rows(&mut self, sql: &str) -> Result<Vec<Row>, StoreError> {
            self.refusal(sql)?;
            if let Some((_, queue)) = self
                .answers
                .iter_mut()
                .find(|(n, _)| sql.contains(n.as_str()))
            {
                return Ok(queue.pop_front().unwrap_or_default());
            }
            Ok(Vec::new())
        }

        /// Whether this exact statement was scripted to refuse; consumes the one-shot refusal.
        fn refusal(&mut self, sql: &str) -> Result<(), StoreError> {
            if let Some((_, error)) = self
                .refusals
                .iter()
                .find(|(n, _)| sql.contains(n.as_str()))
                .cloned()
            {
                self.refusals.retain(|(n, _)| !sql.contains(n.as_str()));
                return Err(error);
            }
            Ok(())
        }
    }

    /// One statement the fake saw, in order, with whether it ran inside a transaction body.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Seen {
        /// The SQL text.
        pub sql: String,
        /// The bound parameters.
        pub params: Vec<Sql>,
        /// Whether the statement ran inside `execute_in_tx`'s body.
        pub in_tx: bool,
    }

    /// A recording driver: scripted answers, and the statement log.
    #[derive(Debug, Default)]
    pub struct Recording {
        /// What the driver answers.
        pub script: Script,
        /// Every statement this driver saw, in order.
        pub seen: Vec<Seen>,
        /// Bodies run inside a transaction.
        pub tx_calls: usize,
        /// Whether a transaction was rolled back rather than committed.
        pub rolled_back: bool,
        /// Whether the driver was closed.
        pub closed: bool,
        /// A refusal `Driver::open` should answer with, if any.
        pub open_error: Option<StoreError>,
    }

    impl Recording {
        /// A recording driver answering `script`.
        pub fn new(script: Script) -> Self {
            Recording {
                script,
                ..Recording::default()
            }
        }

        /// The SQL of every statement seen, in order.
        pub fn sqls(&self) -> Vec<&str> {
            self.seen.iter().map(|s| s.sql.as_str()).collect()
        }
    }

    struct TxView<'a> {
        driver: &'a mut Recording,
    }

    impl Tx for TxView<'_> {
        fn execute(&mut self, sql: &str, params: &[Sql]) -> Result<usize, StoreError> {
            self.driver.seen.push(Seen {
                sql: sql.to_owned(),
                params: params.to_vec(),
                in_tx: true,
            });
            // An `execute` reports rows affected, never rows: consuming a queued query answer here would
            // starve the next `query_*` of its scripted row.
            self.driver.script.refusal(sql)?;
            Ok(self
                .driver
                .script
                .affected
                .iter()
                .find(|(n, _)| sql.contains(n.as_str()))
                .map(|(_, n)| *n)
                .unwrap_or(0))
        }

        fn query_one(&mut self, sql: &str, params: &[Sql]) -> Result<Option<Row>, StoreError> {
            self.driver.seen.push(Seen {
                sql: sql.to_owned(),
                params: params.to_vec(),
                in_tx: true,
            });
            Ok(self.driver.script.rows(sql)?.into_iter().next())
        }

        fn query_all(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Row>, StoreError> {
            self.driver.seen.push(Seen {
                sql: sql.to_owned(),
                params: params.to_vec(),
                in_tx: true,
            });
            self.driver.script.rows(sql)
        }
    }

    impl Driver for Recording {
        fn open(&mut self, _root: &Path) -> Result<(), StoreError> {
            if let Some(error) = self.open_error.clone() {
                return Err(error);
            }
            Ok(())
        }

        fn execute_in_tx(
            &mut self,
            body: &mut dyn FnMut(&mut dyn Tx) -> Result<(), StoreError>,
        ) -> Result<(), StoreError> {
            self.tx_calls += 1;
            // Two-phase, as a real engine is: the body's writes are collected; a body error rolls back.
            // The fake cannot undo `seen`, which is the log a test reads to prove WHAT was attempted.
            let mut view = TxView { driver: self };
            match body(&mut view) {
                Ok(()) => Ok(()),
                Err(error) => {
                    self.rolled_back = true;
                    Err(error)
                }
            }
        }

        fn execute(&mut self, sql: &str, params: &[Sql]) -> Result<usize, StoreError> {
            self.seen.push(Seen {
                sql: sql.to_owned(),
                params: params.to_vec(),
                in_tx: false,
            });
            // An `execute` (a PRAGMA, say) might share its needle with a scripted READ answer; it must not
            // consume that row, so only a refusal is honoured here.
            self.script.refusal(sql)?;
            Ok(self
                .script
                .affected
                .iter()
                .find(|(n, _)| sql.contains(n.as_str()))
                .map(|(_, n)| *n)
                .unwrap_or(0))
        }

        fn query_one(&mut self, sql: &str, params: &[Sql]) -> Result<Option<Row>, StoreError> {
            self.seen.push(Seen {
                sql: sql.to_owned(),
                params: params.to_vec(),
                in_tx: false,
            });
            Ok(self.script.rows(sql)?.into_iter().next())
        }

        fn query_all(&mut self, sql: &str, params: &[Sql]) -> Result<Vec<Row>, StoreError> {
            self.seen.push(Seen {
                sql: sql.to_owned(),
                params: params.to_vec(),
                in_tx: false,
            });
            self.script.rows(sql)
        }

        fn reference_manifest(&mut self, statements: &[&str]) -> Result<Vec<Row>, StoreError> {
            // The reference manifest is the list of object names the statements create: enough for a
            // test to compare against the fake's own answer without an engine.
            let mut rows = Vec::new();
            for statement in statements {
                let mut words = statement.split_whitespace();
                let kind = words.next().unwrap_or("");
                let _create = words.next();
                let name = words.next().unwrap_or("");
                if matches!(kind, "CREATE") {
                    rows.push(vec![
                        Sql::Text(kind.to_owned()),
                        Sql::Text(name.to_owned()),
                        Sql::Text(name.to_owned()),
                        Sql::Null,
                    ]);
                }
            }
            Ok(rows)
        }

        fn close(&mut self) {
            self.closed = true;
        }
    }
}

#[cfg(test)]
mod teeth;
#[cfg(test)]
mod engine;
