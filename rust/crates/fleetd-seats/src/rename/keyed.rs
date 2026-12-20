//! The state files a seat's name keys INSIDE: a JSON object whose keys, or an array whose strings, are seat names (the
//! power-compaction opt-in file is one). A rename moves the seat's key, rooms and rows, and these files with it, or the
//! seat silently drops out of every feature that reads them by name. Which files are the setting
//! `seats.rename_keyed_state_files` (paths under `<global>/.state`), so a new file joins by setting, not by code.
//!
//! Only the top level is touched, and only an entry that is the old name: the value moves under the new name unless the
//! file already holds the new name, whose own value stands (the old entry then just goes). Every other byte of the
//! document is kept as parsed. A file that is absent, or does not name the old name, is not a step.

use super::state::{Image, Publication};
use super::{Error, StepUndo};
use std::io::ErrorKind;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The setting that lists the files, relative to `<global>/.state`.
pub(super) const FILES_SETTING: &str = "seats.rename_keyed_state_files";

struct Edit {
    path: PathBuf,
    original: Image,
    output: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Keyed {
    edits: Vec<Edit>,
}

/// `doc` with the entry named `old` (any case) moved to `new`; None when it holds no such entry.
fn moved(doc: &Value, old: &str, new: &str) -> Option<Value> { moved_noting(doc, old, new).map(|(doc, _)| doc) }

/// [`moved`], and whether the old entry went with no place to go: the new name already held its own, which stands.
fn moved_noting(doc: &Value, old: &str, new: &str) -> Option<(Value, bool)> {
    match doc {
        Value::Object(map) => {
            let key = map.keys().find(|k| k.eq_ignore_ascii_case(old))?.clone();
            let mut map = map.clone();
            let value = map.remove(&key)?;
            let dropped = map.keys().any(|k| k.eq_ignore_ascii_case(new));
            if !dropped { map.insert(new.to_owned(), value); }
            Some((Value::Object(map), dropped))
        }
        Value::Array(items) => {
            if !items.iter().any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(old))) { return None; }
            let mut out = Vec::with_capacity(items.len());
            let mut named = false;
            for item in items {
                if item.as_str().is_some_and(|s| s.eq_ignore_ascii_case(old) || s.eq_ignore_ascii_case(new)) {
                    if !named { out.push(Value::from(new)); }
                    named = true;
                } else {
                    out.push(item.clone());
                }
            }
            Some((Value::Array(out), false))
        }
        _ => None,
    }
}

fn paths(global: &Path) -> Result<Vec<String>, String> {
    // No seat state root is read by this key: the global stands in for the duty's own.
    let settings = crate::duty::DutyHostSettings { global, state_root: global };
    match crate::host::Settings::get(&settings, FILES_SETTING)? {
        Value::Array(items) => Ok(items.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
        other => Err(format!("{FILES_SETTING} is not a list ({other})")),
    }
}

impl Keyed {
    pub(super) fn plan(global: &Path, old: &str, new: &str) -> Result<Self, String> {
        let state = global.join(".state");
        let mut edits = Vec::new();
        for rel in paths(global)? {
            let rel = Path::new(&rel);
            if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
                return Err(format!("{FILES_SETTING}: {} is not a path under .state", rel.display()));
            }
            let path = state.join(rel);
            let Some(original) = Image::optional(&path)? else { continue };
            // An unreadable document is not this rename's to repair: the file is left as it is.
            let Ok(doc) = serde_json::from_slice::<Value>(&original.bytes) else { continue };
            let Some(next) = moved(&doc, old, new) else { continue };
            let mut output = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
            output.push(b'\n');
            edits.push(Edit { path, original, output });
        }
        Ok(Self { edits })
    }

    /// BACKFILL for renames made before this step existed: every old name the lineage holds (`pairs`: old -> current, casefolded
    /// old) moved to its current name in each listed file, by the same [`moved_noting`] a rename uses. The lines say, per
    /// file, what moves and what is DROPPED (the current name already held an entry, which stands). `apply` writes after
    /// those lines are made, each file keeping its prior bytes beside it as `<file>.pre-migrate-keyed` (numbered when one is
    /// there). A second run finds no old name and writes nothing.
    pub(super) fn backfill(global: &Path, pairs: &std::collections::BTreeMap<String, String>, apply: bool) -> Result<Vec<String>, String> {
        let state = global.join(".state");
        let mut lines = Vec::new();
        let mut edits = Vec::new();
        for rel in paths(global)? {
            let rel_path = Path::new(&rel);
            if !rel_path.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
                return Err(format!("{FILES_SETTING}: {rel} is not a path under .state"));
            }
            let path = state.join(rel_path);
            let Some(original) = Image::optional(&path)? else { continue };
            let Ok(mut doc) = serde_json::from_slice::<Value>(&original.bytes) else {
                lines.push(format!("  {rel}: not JSON, left as it is"));
                continue;
            };
            let (mut move_list, mut drop_list) = (Vec::new(), Vec::new());
            for (old, new) in pairs {
                if let Some((next, dropped)) = moved_noting(&doc, old, new) {
                    doc = next;
                    if dropped { drop_list.push(format!("{old} ({new} already has one)")); } else { move_list.push(format!("{old} -> {new}")); }
                }
            }
            if move_list.is_empty() && drop_list.is_empty() { continue; }
            lines.push(format!("  {rel}: would move {}: {}", move_list.len(), move_list.join(", ")));
            if !drop_list.is_empty() { lines.push(format!("  {rel}: would DROP {}: {}", drop_list.len(), drop_list.join(", "))); }
            let mut output = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
            output.push(b'\n');
            edits.push(Edit { path, original, output });
        }
        if lines.is_empty() { lines.push("  no seat-keyed file names a former name".to_owned()); }
        if !apply { lines.push("dry run: nothing written; --apply writes these".to_owned()); return Ok(lines); }
        Self { edits }.apply_backfill(lines)
    }

    fn apply_backfill(&self, mut lines: Vec<String>) -> Result<Vec<String>, String> {
        // Make every backup durable before changing any source. Install rechecks each image
        // at exchange, including a writer that won while we were backing up another file.
        for edit in &self.edits { edit.original.verify(&edit.path)?; }
        let backups = self.edits.iter().map(Edit::backup).collect::<Result<Vec<_>, _>>()?;
        let mut done = Vec::new();
        if let Err(why) = self.install(&mut done) {
            let answer = super::rolled_back("--migrate-keyed", "--apply", "keyed state", &why, done, Vec::new());
            return Err(answer.lines.join("\n"));
        }
        for (edit, backup) in self.edits.iter().zip(backups) {
            lines.push(format!("  wrote {} (prior kept at {})", edit.path.display(), backup.display()));
        }
        lines.push(format!("applied: {} file(s) written", self.len()));
        Ok(lines)
    }

    pub(super) fn len(&self) -> usize { self.edits.len() }

    pub(super) fn install(&self, done: &mut Vec<(&'static str, StepUndo)>) -> Result<(), String> {
        for edit in &self.edits {
            let result = edit.original.replace(&edit.path, &edit.output);
            edit.after_publish(result, done)?;
        }
        Ok(())
    }
}

impl Edit {
    fn backup(&self) -> Result<PathBuf, String> {
        let parent = self.path.parent().ok_or("keyed state file has no parent")?;
        let mut base = self.path.as_os_str().to_owned();
        base.push(".pre-migrate-keyed");
        for n in 1..=usize::MAX {
            let mut name = base.clone();
            if n > 1 { name.push(format!(".{n}")); }
            let path = PathBuf::from(name);
            // The link itself claims the name. A competing migration or an existing
            // symlink counts as a collision, never a destination to overwrite.
            match super::state::publish(&path, &self.original.bytes, self.original.mode) {
                Ok(image) => {
                    fleetd_infra::fs::sync_dir(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
                    image.verify(&path)?;
                    return Ok(path);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err(format!("{}: no free backup name", self.path.display()))
    }

    fn after_publish(&self, result: Result<Publication, String>, done: &mut Vec<(&'static str, StepUndo)>) -> Result<(), String> {
        let (installed, synced) = match result? {
            Publication::Installed(image, synced) => (image, synced),
            Publication::Uncertain(why) => {
                let stuck = Error::refused(why.clone());
                done.push(("keyed state", Box::new(move || Err(stuck))));
                return Err(why);
            }
        };
        let path = self.path.clone();
        let checked = synced.and_then(|()| installed.verify(&path));
        // Enrol even on a sync failure. Only the staged inode may be undone, never a
        // replacement that happened to have the same bytes at the first read-back.
        let bytes = self.original.bytes.clone();
        done.push(("keyed state", Box::new(move || {
            installed.replace(&path, &bytes).and_then(|restored| restored.verify(&path)).map_err(Error::refused)
        })));
        checked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_object_key_moves_and_the_new_names_own_entry_stands() {
        assert_eq!(moved(&json!({"old-a": {"n": 1}, "b": true}), "old-a", "new-a"), Some(json!({"new-a": {"n": 1}, "b": true})));
        assert_eq!(moved(&json!({"old-a": 1, "new-a": 2}), "OLD-A", "new-a"), Some(json!({"new-a": 2})));
        assert_eq!(moved(&json!({"b": 1}), "old-a", "new-a"), None);
    }

    fn fixture() -> (PathBuf, Keyed) {
        let dir = std::env::temp_dir().join(format!("keyed-{}", crate::record::hex_token_pub(12)));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, b"[\"old\"]\n").unwrap();
        let original = Image::optional(&path).unwrap().unwrap();
        let edit = Edit { path: path.clone(), original, output: b"[\"new\"]\n".to_vec() };
        (path, Keyed { edits: vec![edit] })
    }

    #[test]
    fn backfill_does_not_leave_an_earlier_file_migrated_when_a_later_image_is_stale() {
        let (path, mut plan) = fixture();
        let (other, second) = fixture();
        plan.edits.extend(second.edits);
        std::fs::write(&other, b"[\"another\"]\n").unwrap();
        assert!(plan.apply_backfill(Vec::new()).is_err());
        assert_eq!(std::fs::read(&other).unwrap(), b"[\"another\"]\n");
        assert_eq!(std::fs::read(&path).unwrap(), plan.edits[0].original.bytes);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(other.parent().unwrap()).unwrap();
    }

    #[test]
    fn backfill_rolls_back_if_an_image_changes_after_the_backups() {
        let (path, mut plan) = fixture();
        // Two entries for the same file both pass preflight. The first exchange
        // makes the second snapshot stale, deterministically, without sleeps.
        let original = Image::optional(&path).unwrap().unwrap();
        plan.edits.push(Edit { path: path.clone(), original, output: b"[]\n".to_vec() });
        let why = plan.apply_backfill(Vec::new()).unwrap_err();
        assert!(why.contains("put back: keyed state"), "{why}");
        assert_eq!(std::fs::read(&path).unwrap(), plan.edits[0].original.bytes);
        assert_eq!(std::fs::read(path.with_file_name("state.json.pre-migrate-keyed.2")).unwrap(), plan.edits[0].original.bytes);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn backfill_keeps_prior_backups_and_never_follows_a_link() {
        let (path, plan) = fixture();
        let backup = path.with_file_name("state.json.pre-migrate-keyed");
        let link = path.with_file_name("state.json.pre-migrate-keyed.2");
        std::fs::write(&backup, b"prior").unwrap();
        std::os::unix::fs::symlink(&backup, &link).unwrap();
        plan.apply_backfill(Vec::new()).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), b"prior");
        assert_eq!(std::fs::read_link(link).unwrap(), backup);
        assert_eq!(std::fs::read(path.with_file_name("state.json.pre-migrate-keyed.3")).unwrap(), plan.edits[0].original.bytes);
        assert_eq!(std::fs::read(&path).unwrap(), plan.edits[0].output);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn install_and_undo_restore_the_original_bytes() {
        let (path, plan) = fixture();
        let mut done = Vec::new();
        plan.install(&mut done).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), plan.edits[0].output);
        done.pop().unwrap().1().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), plan.edits[0].original.bytes);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn same_content_swap_before_registration_is_not_our_undo_target() {
        let (path, plan) = fixture();
        let edit = &plan.edits[0];
        let result = edit.original.replace(&path, &edit.output);
        assert!(result.is_ok());
        let other = path.with_extension("other");
        std::fs::write(&other, &edit.output).unwrap();
        std::fs::rename(other, &path).unwrap();
        let mut done = Vec::new();
        let registered = edit.after_publish(result, &mut done);
        let undo = done.pop().unwrap().1();
        let kept = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert!(registered.is_err(), "a same-content swap went unnoticed");
        assert!(undo.is_err());
        assert_eq!(kept, edit.output);
    }

    #[test]
    fn failure_after_publication_still_enrols_undo() {
        let (path, plan) = fixture();
        let edit = &plan.edits[0];
        let mut done = Vec::new();
        let Publication::Installed(installed, Ok(())) = edit.original.replace(&path, &edit.output).unwrap() else {
            panic!("fixture must publish cleanly");
        };
        let failed = Err("directory sync failed".to_owned());
        let why = edit.after_publish(Ok(Publication::Installed(installed, failed)), &mut done).unwrap_err();
        assert!(why.contains("directory sync failed"), "{why}");
        done.pop().unwrap().1().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), edit.original.bytes);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn stale_plan_does_not_publish_or_register_undo() {
        let (path, plan) = fixture();
        std::fs::write(&path, b"[\"another\"]\n").unwrap();
        let mut done = Vec::new();
        assert!(plan.install(&mut done).is_err());
        assert!(done.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"[\"another\"]\n");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn rollback_preserves_an_intervening_write() {
        let (path, plan) = fixture();
        let mut done = Vec::new();
        plan.install(&mut done).unwrap();
        std::fs::write(&path, b"[\"another\"]\n").unwrap();
        let result = done.pop().unwrap().1();
        let kept = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert!(result.is_err(), "undo must report a changed destination as stuck");
        assert_eq!(kept, b"[\"another\"]\n");
    }

    #[test]
    fn rollback_preserves_a_new_inode_even_when_bytes_match() {
        let (path, plan) = fixture();
        let mut done = Vec::new();
        plan.install(&mut done).unwrap();
        let other = path.with_extension("next");
        std::fs::write(&other, &plan.edits[0].output).unwrap();
        std::fs::rename(other, &path).unwrap();
        let result = done.pop().unwrap().1();
        let kept = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert!(result.is_err(), "replacement inode belongs to a different writer");
        assert_eq!(kept, plan.edits[0].output);
    }

    #[test]
    fn unrelated_array_duplicates_survive_a_rename() {
        let doc = json!(["other", "old-a", "other", 1, 1, "new-a", "OLD-A"]);
        assert_eq!(moved(&doc, "old-a", "new-a"), Some(json!(["other", "new-a", "other", 1, 1])));
    }

    #[test]
    fn an_array_name_is_replaced_once() {
        assert_eq!(moved(&json!(["old-a", "b", "new-a"]), "old-a", "new-a"), Some(json!(["new-a", "b"])));
        assert_eq!(moved(&json!("old-a"), "old-a", "new-a"), None);
    }
}
