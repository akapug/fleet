//! The store's two writes that run outside the operation log, before the front serves: the first administrator on a
//! cold root (`Store.bootstrap`, `storage.py:757-805`; `Store.is_bootstrapped`, `:807-820`), and the import of
//! gen3's identities export into a store that does not hold them yet ([`adopt`]).
//!
//! gen3 decides cold or warm by the store (`compose.py` `_identity`: `store.is_bootstrapped()`), never by a file: a
//! cold root mints the admin key and bootstraps ONE human principal holding every capability, bound to that key under
//! the label `admin`, in one transaction.
//!
//! [`adopt`] has no gen3 counterpart: gen3's store is the source and its export (`fleetd/rustkeys.py` `rows`) the copy a
//! Rust front proved callers against. Gen5's front proves callers against this store, so an estate seeded from gen3
//! (staging's `--seed gen5=gen3`, a cutover from a live gen3 home) brings gen3's standing identities in through the
//! export: each row's own ids, its project and team, its session and incarnation, its key under its label and its
//! grants, written once. A key the store already names, revoked or not, is never written again (one key names one
//! identity, and a revoked key never comes back: `seatauth._enrol`'s `KEY_TAKEN`).

use serde_json::Value;

use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model;
use super::open::Opened;
use super::StoreError;

/// Whether the store holds any session (`Store.is_bootstrapped`, `storage.py:807-820`): a warm root.
pub fn is_bootstrapped<D: Driver>(store: &mut Opened<D>) -> Result<bool, StoreError> {
    Ok(store.driver.query_one("SELECT 1 FROM sessions LIMIT 1", &[])?.is_some())
}

/// Whether `public_key_hex` is a live key the store holds (an administrator the export enrolled, compose's warm check).
pub fn holds_key<D: Driver>(store: &mut Opened<D>, public_key_hex: &str) -> Result<bool, StoreError> {
    let found = store.driver.query_one(
        "SELECT 1 FROM identity_keys WHERE public_key_hex=? AND revoked=0",
        &[Sql::Text(public_key_hex.to_owned())],
    )?;
    Ok(found.is_some())
}

/// The first administrator (`Store.bootstrap` with `identity=(public, label)` and no project: a new team, project and
/// repository, one seatless principal with an ACTIVE session, `capabilities` granted in that repository, and the key
/// bound under `label`). The caller decides the root is cold, as gen3's compose does (`_identity`); gen3 refuses
/// only once the store serves (`BOOTSTRAP_CLOSED`), which a front never asks after its start.
pub fn bootstrap<D: Driver>(
    store: &mut Opened<D>,
    capabilities: &[&str],
    public_key_hex: &str,
    label: &str,
) -> Result<(), StoreError> {
    if capabilities.is_empty() {
        return Err(StoreError::bare(code::INVALID_INPUT));
    }
    let mut caps: Vec<&str> = capabilities.to_vec();
    caps.sort_unstable();
    caps.dedup();
    let (team, project, repo) = (model::fresh_id()?, model::fresh_id()?, model::fresh_id()?);
    let (principal, session) = (model::fresh_id()?, model::fresh_id()?);
    let mut grant_ids = Vec::with_capacity(caps.len());
    for _ in &caps {
        grant_ids.push(model::fresh_id()?);
    }
    let text = |v: &str| Sql::Text(v.to_owned());
    store.driver.execute_in_tx(&mut |tx| {
        tx.execute("INSERT INTO teams VALUES (?)", &[text(&team)])?;
        tx.execute("INSERT INTO projects VALUES (?,?)", &[text(&project), text(&team)])?;
        tx.execute("INSERT INTO repos VALUES (?,?)", &[text(&project), text(&repo)])?;
        tx.execute("INSERT INTO principals VALUES (?)", &[text(&principal)])?;
        tx.execute(
            "INSERT INTO sessions VALUES (?,?,?,?,'ACTIVE')",
            &[text(&project), text(&session), text(&principal), Sql::Null],
        )?;
        for (cap, id) in caps.iter().zip(&grant_ids) {
            tx.execute(
                "INSERT INTO grants VALUES (?,?,?,?,?,0)",
                &[text(id), text(&principal), text(&project), text(&repo), text(cap)],
            )?;
        }
        tx.execute(
            "INSERT INTO identity_keys VALUES (?,?,?,?,?,?,?,0)",
            &[text(public_key_hex), text(label), text(&project), text(&repo), text(&principal), text(&session), Sql::Null],
        )?;
        Ok(())
    })
}

/// What [`adopt`] did with an export.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Adopted {
    /// Keys written into the store.
    pub added: usize,
    /// Keys the store already named (revoked or not), left as the store has them.
    pub held: usize,
    /// Rows that could not be written, each with why; nothing of such a row was kept.
    pub refused: Vec<String>,
}

/// Write each export row the store does not hold yet, one transaction a row (`fleetd/rustkeys.py` FIELDS: the context
/// gen3 proved for the key). A row that cannot be written (no key or principal, a label a live key in its project
/// already reads, ids that clash with rows the store holds) is refused whole and named, never half written.
pub fn adopt<D: Driver>(store: &mut Opened<D>, rows: &[Value]) -> Result<Adopted, StoreError> {
    let mut out = Adopted::default();
    for row in rows {
        let key = row.get("public_key_hex").and_then(Value::as_str).unwrap_or("");
        if store.driver.query_one("SELECT 1 FROM identity_keys WHERE public_key_hex=?", &[Sql::Text(key.to_owned())])?.is_some() {
            out.held += 1;
            continue;
        }
        let mut ids = Vec::new();
        for _ in 0..row.get("capabilities").and_then(Value::as_array).map_or(0, Vec::len) + 3 {
            ids.push(model::fresh_id()?);
        }
        match store.driver.execute_in_tx(&mut |tx| adopt_row(tx, row, &ids)) {
            Ok(()) => out.added += 1,
            Err(err) => out.refused.push(format!("{}: {}", key.get(..16).unwrap_or(key), err.text())),
        }
    }
    Ok(out)
}

fn adopt_row(tx: &mut dyn Tx, row: &Value, ids: &[String]) -> Result<(), StoreError> {
    let field = |name: &str| row.get(name).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_owned);
    let (Some(key), Some(principal), Some(label)) = (field("public_key_hex"), field("principal_id"), field("name")) else {
        return Err(StoreError::new(code::INVALID_INPUT, "a row needs its public_key_hex, principal_id and name"));
    };
    if !super::add::is_lower_hex64(&key) || !crate::identity::valid_label(&label) {
        return Err(StoreError::new(code::INVALID_INPUT, "the key is not 64 lowercase hex or the name is not a label"));
    }
    let (repo, seat, incarnation) = (field("repo_id"), field("seat_id"), field("incarnation_id"));
    let text = |v: &str| Sql::Text(v.to_owned());
    let opt = |v: &Option<String>| v.clone().map_or(Sql::Null, Sql::Text);
    // A row from before projects (gen3's bare list, a hand-written fixture) names none: it keeps one of its own.
    let project = field("project_id").unwrap_or_else(|| format!("project-of-{principal}"));
    // Scope-issued projects are never fed by a seed, even while active. On retirement, absent or
    // revoked keys cannot be replaced by a second credential producer after a restart.
    if project.starts_with(super::ISSUED_PROJECT_PREFIX) {
        return Err(StoreError::new(code::AUTH_DENIED, "scope-issued projects do not accept seed identities"));
    }
    let team = match tx.query_one("SELECT team_id FROM projects WHERE project_id=?", &[text(&project)])? {
        Some(found) => found.first().and_then(Sql::as_text).unwrap_or_default().to_owned(),
        None => {
            let team = field("team_id").unwrap_or_else(|| ids[0].clone());
            tx.execute("INSERT OR IGNORE INTO teams VALUES (?)", &[text(&team)])?;
            tx.execute("INSERT INTO projects VALUES (?,?)", &[text(&project), text(&team)])?;
            team
        }
    };
    if let Some(want) = field("team_id") {
        if want != team {
            return Err(StoreError::new(code::INVALID_INPUT, "the row's team is not its project's"));
        }
    }
    let session = field("session_id").unwrap_or_else(|| ids[1].clone());
    if let Some(repo) = &repo {
        tx.execute("INSERT OR IGNORE INTO repos VALUES (?,?)", &[text(&project), text(repo)])?;
    }
    tx.execute("INSERT OR IGNORE INTO principals VALUES (?)", &[text(&principal)])?;
    if let Some(seat) = &seat {
        tx.execute("INSERT OR IGNORE INTO seats VALUES (?,?)", &[text(&project), text(seat)])?;
        let inc = incarnation.clone().unwrap_or_else(|| ids[2].clone());
        tx.execute(
            "INSERT OR IGNORE INTO seat_incarnations VALUES (?,?,?,?,'ACTIVE')",
            &[text(&project), text(&inc), text(seat), text(&principal)],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO sessions VALUES (?,?,?,?,'ACTIVE')",
            &[text(&project), text(&session), text(&principal), text(&inc)],
        )?;
    } else {
        tx.execute(
            "INSERT OR IGNORE INTO sessions VALUES (?,?,?,?,'ACTIVE')",
            &[text(&project), text(&session), text(&principal), opt(&incarnation)],
        )?;
    }
    let held: Vec<String> = tx
        .query_all(
            "SELECT capability FROM grants WHERE principal_id=? AND project_id=? AND repo_id IS ? AND revoked=0",
            &[text(&principal), text(&project), opt(&repo)],
        )?
        .iter()
        .filter_map(|r| r.first().and_then(Sql::as_text).map(str::to_owned))
        .collect();
    let caps: std::collections::BTreeSet<&str> =
        row.get("capabilities").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    for (cap, id) in caps.into_iter().zip(&ids[3..]) {
        if !held.iter().any(|h| h == cap) {
            tx.execute(
                "INSERT INTO grants VALUES (?,?,?,?,?,0)",
                &[text(id), text(&principal), text(&project), opt(&repo), text(cap)],
            )?;
        }
    }
    tx.execute(
        "INSERT INTO identity_keys VALUES (?,?,?,?,?,?,?,0)",
        &[text(&key), text(&label), text(&project), opt(&repo), text(&principal), text(&session), opt(&seat)],
    )?;
    Ok(())
}
