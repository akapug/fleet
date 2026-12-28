//! Same-seat identity change, for the front's authorized rename transaction only.
use super::*;

use std::path::PathBuf;

/// Opaque, root-bound plan. No public constructor for an arbitrary list of handoffs.
pub struct SeatRenamePlan {
    root: PathBuf,
    old: String,
    new: String,
    rows: BTreeMap<String, Change>,
}

/// A receipt covers only rows this apply published, never everything now held by `new`.
#[must_use = "retain until the seat transaction commits"]
pub struct SeatRenameUndo(SeatRenamePlan);

#[derive(PartialEq)]
struct Change {
    ledger: Option<PathBuf>,
    owner: String,
    claim: Option<String>,
}

fn claim(row: &Row) -> Result<Option<String>, String> {
    let id = s(row, "id");
    if !s(row, "force_receipt").is_empty() { return Err(format!("{id}: resolve forced custody before renaming")); }
    let Some(refs) = row.get("refs").filter(|v| !v.is_null()) else { return Ok(None) };
    let mut claims = refs.as_array().ok_or_else(|| format!("{id}: malformed refs"))?.iter()
        .filter_map(Value::as_str).filter(|r| r.starts_with(CLAIM_REF));
    let first = claims.next();
    if claims.next().is_some() {
        return Err(format!("{id}: resolve ambiguous custody before renaming"));
    }
    Ok(first.map(str::to_owned))
}

/// The front proves the rename and validates both names. This is not a task verb.
/// native-only: with the routed rows beside it
pub fn plan_seat_rename(t: &Tasks, old: &str, new: &str) -> Result<SeatRenamePlan, String> {
    if old.eq_ignore_ascii_case(new) || [old, new].iter().any(|n| n.is_empty() || n.contains(char::is_whitespace) || *n == "-" || n.eq_ignore_ascii_case("unowned")) {
        return Err("seat rename requires two distinct seat names".into());
    }
    let st = Settings::load(t.root())?;
    let paths = crate::union::Paths::of(&st)?;
    let union = t.folds.union_rows(t.root(), &st, false)?;
    let rows = t.with_record(|record| {
        record.refresh()?;
        if record.unread() != 0 { return Err("seat rename: unread native records".into()); }
        let mut rows = BTreeMap::new();
        let mut add = |row: &Row, ledger| -> Result<(), String> {
            let id = s(row, "id");
            let change = Change { ledger, owner: s(row, "owner").to_owned(), claim: claim(row)? };
            if id.is_empty() || rows.insert(id.to_owned(), change).is_some() {
                return Err(format!("ambiguous task id {id:?}"));
            }
            Ok(())
        };
        for row in record.records().filter(|r| !closed(r) && owner_of(r).eq_ignore_ascii_case(old)) {
            invariants(row)?;
            add(row, None)?;
        }
        for (id, row) in &union.rows {
            if !legacy::open(row) || !owner_of(row).eq_ignore_ascii_case(old)
                || legacy::pick(record.get(id), Some(row)) != Home::Legacy { continue; }
            let (ledger, held) = legacy::home(&union, &paths, id)?;
            if held != *id || s(row, "id") != id { return Err(format!("{id}: ambiguous migrated task")); }
            add(row, Some(ledger))?;
        }
        Ok(rows)
    })?;
    Ok(SeatRenamePlan { root: t.root().into(), old: old.into(), new: new.into(), rows })
}

impl SeatRenamePlan {
    pub fn ids(&self) -> Vec<String> { self.rows.keys().cloned().collect() }

    pub fn apply(mut self, t: &Tasks) -> Result<SeatRenameUndo, String> {
        if t.root() != self.root || plan_seat_rename(t, &self.old, &self.new)?.rows != self.rows {
            return Err("task custody changed since rename plan; plan again".into());
        }
        let st = Settings::load(t.root())?;
        let pending = std::mem::take(&mut self.rows);
        let result = (|| {
            for (id, change) in pending {
                let mut published = false;
                let result = change.write(t, &st, &id, &self.new, false, &mut published);
                // Store replacement can fail *after* the native append. Compensate that row too.
                if published { self.rows.insert(id.clone(), change); }
                result.map_err(|e| format!("{id}: {e}"))?;
            }
            let remaining = plan_seat_rename(t, &self.old, &self.new)?.ids();
            if !remaining.is_empty() { return Err(format!("additional tasks during rename: {remaining:?}")); }
            Ok(())
        })();
        let undo = SeatRenameUndo(self);
        match result {
            Ok(()) => Ok(undo),
            Err(e) => match undo.rollback(t) {
                Ok(()) => Err(e),
                Err(why) => Err(format!("{e}; {why}")),
            },
        }
    }
}

impl SeatRenameUndo {
    pub fn rollback(self, t: &Tasks) -> Result<(), String> {
        if t.root() != self.0.root { return Err("wrong task root for rename rollback".into()); }
        let st = Settings::load(t.root())?;
        let mut errors = Vec::new();
        for (id, change) in self.0.rows.into_iter().rev() {
            if let Err(e) = change.write(t, &st, &id, &self.0.new, true, &mut false) {
                errors.push(format!("{id}: {e}"));
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(format!("task rename rollback failed: {}", errors.join("; "))) }
    }
}

impl Change {
    fn write(&self, t: &Tasks, st: &Settings, id: &str, new: &str, undo: bool, published: &mut bool) -> Result<(), String> {
        let (from, to) = if undo { (new, self.owner.as_str()) } else { (self.owner.as_str(), new) };
        let renamed = self.claim.as_ref().map(|r| {
            if r[CLAIM_REF.len()..].trim().eq_ignore_ascii_case(self.owner.trim()) { format!("{CLAIM_REF}{new}") } else { r.clone() }
        });
        let (expected, replacement) = if undo { (&renamed, &self.claim) } else { (&self.claim, &renamed) };
        // Derive from the locked latest row, never replace comments, evidence or unrelated refs from a snapshot.
        let amend = |row: &mut Row| -> Result<(), String> {
            if s(row, "owner") != from || &claim(row)? != expected {
                return Err("owner or claim changed during seat rename".into());
            }
            if let (Some(before), Some(after)) = (expected, replacement) {
                if let Some(refs) = row.get_mut("refs").and_then(Value::as_array_mut) {
                    for r in refs.iter_mut().filter(|r| r.as_str() == Some(before.as_str())) { *r = json!(after); }
                }
            }
            Ok(())
        };
        if let Some(ledger) = &self.ledger {
            *published = t.legacy_amend(st, ledger, id, |prev| {
                if !legacy::open(prev) { return Err("legacy row closed during rename".into()); }
                let mut row = legacy::derived(prev, crate::clock::now());
                amend(&mut row)?;
                row.insert("owner".into(), json!(to));
                Ok(Some(row))
            })?;
            if !*published { return Err("legacy rename not written".into()); }
            return Ok(());
        }
        let store = Store::open(t.root(), st);
        store.task_handoff(id, from, to, || {
            let doc = store.doc()?;
            if doc["leases"].get(id).is_some() || doc["overrides"]["items"].as_object().is_some_and(|items|
                items.values().any(|v| v["row_id"] == id && v["active"] == true)) {
                return Err("resolve active lease or force before seat rename".into());
            }
            t.with_record(|r| r.locked(|record| {
                let prev = record.get(id).filter(|r| !closed(r)).ok_or("native row closed or missing")?.clone();
                let mut row = prev.clone();
                amend(&mut row)?;
                revise_owner(&mut row, to, from, format!("seat rename {from} to {to}"), crate::clock::now())?;
                record.publish(row, Expect::Row(&prev))?;
                *published = true;
                Ok(((), true))
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    fn fixture(name: &str) -> Tasks {
        let dir = std::env::temp_dir().join(format!("rename-{name}-{}-{}", std::process::id(), crate::clock::now()));
        fs::create_dir(&dir).unwrap();
        let fab = dir.join("fab");
        fs::create_dir_all(fab.join("_global")).unwrap();
        fs::write(dir.join("settings.json"), json!({"tasks.fab_home": fab}).to_string()).unwrap();
        let native = json!({"id":"task/2","kind":"task","state":"active","owner":"old","refs":["claimed:old","keep"],"rev":3,"due":42,"next":"test",
            "told":{"at":43,"page_at":50},"led":{"at":50,"page_at":60},"paged":{"at":60}});
        let closed = json!({"id":"task/3","kind":"task","state":"done","owner":"old"});
        let unrelated = json!({"id":"task/4","kind":"goal","state":"open","owner":"new"});
        fs::write(dir.join("follow.jsonl"), format!("{native}\n{closed}\n{unrelated}\n")).unwrap();
        let legacy = json!({"id":"task/1","status":"in_progress","owner":"old","refs":["claimed:old","keep"],"comments":[{"text":"history"}]});
        let shadow = json!({"id":"task/2","status":"open","owner":"old"});
        fs::write(fab.join("_global/tasks.jsonl"), format!("{legacy}\n{shadow}\n")).unwrap();
        Tasks::open(&dir).with_seat_state(Arc::new(|_| panic!("a rename is not recipient admission")))
    }

    fn native_owner(t: &Tasks, id: &str) -> Option<String> {
        t.with_record(|r| r.refresh().map(|_| r.get(id).map(|row| owner_of(row).to_owned()))).unwrap()
    }

    fn legacy_row(t: &Tasks) -> Row {
        t.union_rows(&Settings::load(t.root()).unwrap()).unwrap().get("task/1").unwrap().clone()
    }

    #[test]
    fn native_same_seat_changes_owner_and_claim_without_notices() {
        let t = fixture("native");
        let undo = plan_seat_rename(&t, "old", "new").unwrap().apply(&t).unwrap();
        let rows = t.rows().unwrap();
        let row = rows.iter().find(|r| r["id"] == "task/2").unwrap();
        assert_eq!(row["owner"], "new");
        assert_eq!(row["rev"], 4);
        assert_eq!(row["refs"], json!(["claimed:new", "keep"]));
        assert_eq!(native_owner(&t, "task/3").unwrap(), "old");
        undo.rollback(&t).unwrap();
        let restored = t.rows().unwrap().into_iter().find(|r| r["id"] == "task/2").unwrap();
        assert_eq!(restored["owner"], "old");
        for snapshot in [row, &restored] {
            assert_eq!(snapshot["told"], json!({"at":43,"page_at":50}));
            assert_eq!(snapshot["led"], json!({"at":50,"page_at":60}));
            assert_eq!(snapshot["paged"], json!({"at":60}));
        }
        assert_eq!(native_owner(&t, "task/4").unwrap(), "new");
        assert!(!t.root().join(Settings::load(t.root()).unwrap().chat_dir).exists());
        fs::remove_dir_all(t.root()).unwrap();
    }

    #[test]
    fn legacy_in_place_undo_preserves_other_fields_and_native_shadow_wins() {
        let t = fixture("legacy");
        let plan = plan_seat_rename(&t, "old", "new").unwrap();
        assert_eq!(plan.ids(), ["task/1", "task/2"]);
        let undo = plan.apply(&t).unwrap();
        assert_eq!(legacy_row(&t)["owner"], "new");
        assert_eq!(legacy_row(&t)["refs"], json!(["claimed:new", "keep"]));
        assert!(native_owner(&t, "task/1").is_none(), "a routed row is renamed where it lives");
        let st = Settings::load(t.root()).unwrap();
        let paths = crate::union::Paths::of(&st).unwrap();
        t.legacy_amend(&st, &paths.ledger, "task/1", |prev| {
            let mut row = prev.clone();
            row.insert("title".into(), json!("concurrent edit"));
            Ok(Some(row))
        }).unwrap();
        undo.rollback(&t).unwrap();
        let row = legacy_row(&t);
        assert_eq!(row["owner"], "old");
        assert_eq!(row["title"], "concurrent edit");
        assert_eq!(row["comments"][0]["text"], "history");
        assert_eq!(row["refs"], json!(["claimed:old", "keep"]));
        fs::remove_dir_all(t.root()).unwrap();
    }

    #[test]
    fn rollback_reports_conflicting_owner_and_continues() {
        let t = fixture("conflict");
        let undo = plan_seat_rename(&t, "old", "new").unwrap().apply(&t).unwrap();
        let st = Settings::load(t.root()).unwrap();
        let rec = t.with_record(|r| Ok(r.get("task/2").unwrap().clone())).unwrap();
        let moved = move_native(&t, &st, &rec, "other", "new", Authority::Sweep, "another move".into(), crate::clock::now()).unwrap().unwrap();
        for key in ["told", "led", "paged"] {
            assert!(moved[key].is_null());
        }
        assert!(undo.rollback(&t).unwrap_err().contains("task/2"));
        assert_eq!(native_owner(&t, "task/2").unwrap(), "other");
        assert_eq!(legacy_row(&t)["owner"], "old");
        fs::remove_dir_all(t.root()).unwrap();
    }

    #[test]
    fn later_fence_failure_compensates_legacy_append() {
        let t = fixture("failure");
        let plan = plan_seat_rename(&t, "old", "new").unwrap();
        fs::write(t.root().join("custody.json"), "not json").unwrap();
        assert!(plan.apply(&t).is_err());
        assert_eq!(legacy_row(&t)["owner"], "old");
        assert!(legacy_row(&t).contains_key("read_root"));
        fs::remove_dir_all(t.root()).unwrap();
    }
}
