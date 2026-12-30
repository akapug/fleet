//! The console's side of a seat's rest record: the ONE record `fleet seat rest` writes and the seats, wake and hooks readers read, at `fleetd_seats::lifecycle::rest_path` (`<global>/.state/seat-rest/<seat>.json`).

use fleetd_seats::lifecycle::{rest_dir, rest_path};
use fleetd_seats::record::valid_name;
use fleetd_seats::wake::{read::rest_record_in, rest, Reader};
use crate::decisions::DecisionStore;
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Resolve the seat rest directory (`<global>/.state/seat-rest`).
pub(crate) fn cached_rest_dir(global: &Path) -> PathBuf {
    rest_dir(global)
}

/// The retired console-private folder, `<global>/rest/`, and where it is set aside once imported (kept, never deleted).
const LEGACY_DIR: &str = "rest";
const LEGACY_ASIDE: &str = "rest.imported";

/// The why the page writes on a rest he gave no reason for (assets/console_seats.js, crate::look_seats::more): no reason.
const UNSAID: &str = "Rested from the console";

/// A standing rest's line ([`rest::phrase_named`]) in the words of a page: "at rest since T, by you". Its times stay stamps,
/// which the page draws in the reader's zone. None when `phrase` is no such line.
pub(crate) fn plain(phrase: &str) -> Option<String> {
    // An archived agent's line (fleetd_seats::record::archive_phrase): when and why; who recorded it is a seat's name.
    if let Some((at, line)) = phrase.strip_prefix("ARCHIVED (since ").and_then(|line| line.split_once(": \"")) {
        let because = line.rsplit_once("\"; recorded by ")?.0;
        return Some(format!("archived since {at}{}", if because.is_empty() { String::new() } else { format!(": \"{because}\"") }));
    }
    if rest::says_answers(phrase) { return phrase.split_once(": \"").map(|(words, _)| words.to_owned()); }
    let (kind, line) = phrase.strip_prefix("RESTING (")?.split_once(" since ")?;
    let (at, line) = line.split_once(": \"")?;
    let (because, line) = line.rsplit_once("\"; recorded by ")?;
    let who = match kind.strip_prefix("rest set by ").or_else(|| kind.strip_prefix("derived rest by ")) {
        Some(who) => format!("by {who}"),
        None if kind == "owner pause" => "by you".to_owned(),
        None => kind.to_owned(),
    };
    let until = line.trim_end_matches(')').rsplit_once("; until ").map(|(_, t)| format!(", until {t}")).unwrap_or_default();
    let why = if because.is_empty() || because == UNSAID { String::new() } else { format!(": \"{because}\"") };
    Some(format!("at rest since {at}, {who}{until}{why}"))
}

/// Why an agent whose program does not run stands still ([`fleetd_seats::state`]'s "[stop; ]saved, ...") in the words of a
/// page: what happened, when, by whom, and what Resume does. None when `reason` is no such line.
pub(crate) fn stopped(reason: &str) -> Option<String> {
    // One that should run and does not (fleetd_seats::state's CRASHED line): the same words as one nobody stopped.
    if let Some((_, note)) = reason.strip_prefix("meant to be awake (").and_then(|r| r.split_once("and its program is dead")) {
        return match note.strip_prefix("; ") {
            None => Some("Its program ended; nobody stopped it through fleet.".to_owned()),
            Some("saved with its settings kept, so a wake restores it exactly") => stopped("saved, and the settings it ran with are kept"),
            Some("saved, but a wake lands on today's defaults") => stopped("saved, but its settings are not kept"),
            Some(kept) => stopped(kept),
        };
    }
    let at = ["saved, ", "nothing is saved to resume"].iter().filter_map(|w| reason.rfind(w)).max()?;
    let (stop, kept) = reason.split_at(at);
    let ended = "the expert's time ran out";
    let what = match stop.trim_end_matches("; ").strip_prefix("stopped on purpose") {
        None if stop.is_empty() => "Its program ended; nobody stopped it through fleet".to_owned(),
        None => return None,
        Some("") => "Stopped on purpose".to_owned(),
        Some(by) => {
            let (who, rest) = by.strip_prefix(" by ")?.split_once(" at ")?;
            let (when, why) = rest.split_once(" (").map_or((rest, ""), |(when, why)| (when, why.trim_end_matches(')')));
            if why == ended { format!("Its time as an expert ended {when}") }
            else { format!("Stopped {when}, by {who}{}", if why.is_empty() { String::new() } else { format!(": \"{why}\"") }) }
        }
    };
    let next = match kept.strip_prefix("saved, ") {
        None => "Nothing of it is saved, so there is nothing to resume.".to_owned(),
        Some(_) if stop.contains(ended) => "Resume opens it again for a while, where it left off.".to_owned(),
        Some(kept) if kept.starts_with("and the settings") => "Resume starts it where it left off.".to_owned(),
        Some(kept) if kept.starts_with("but its settings are not kept") => "Resume starts it where it left off, with today's settings.".to_owned(),
        Some(kept) => format!("It cannot start: {}.", kept.trim_start_matches("but ")),
    };
    Some(format!("{what}. {next}"))
}

/// Verify that every path component from `root` down to `dir` is a real directory (never a symlink).
/// Returns `Ok(false)` only when a component is genuinely `NotFound`; symlinks, non-directories,
/// path escapes, and other stat errors return `Err` so callers fail closed.
fn existing_real_dir(root: &Path, dir: &Path) -> Result<bool, String> {
    let rel = dir
        .strip_prefix(root)
        .map_err(|_| format!("{} escapes {}", dir.display(), root.display()))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} is a symlink", cur.display()));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("{} is not a directory", cur.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("{} unreadable: {e}", cur.display())),
        }
    }
    Ok(true)
}

/// Move each live record the old console wrote under `<global>/rest/` onto the one rest path as a canonical v1 record,
/// unless that seat already has one there (the record the seats and hooks readers honoured stands), then rename the
/// folder to `rest.imported`. No folder costs one stat. Answers the seats it imported.
/// A record there that will not read is UNKNOWN owner intent: the import stops and names it, never skips it.
pub(crate) fn import_legacy(store: &DecisionStore, now: f64) -> Result<Vec<String>, String> {
    let (global, owner) = (store.global_dir(), store.owner_name());
    let dir = global.join(LEGACY_DIR);
    if !existing_real_dir(global, &dir)? {
        return Ok(Vec::new());
    }
    let mut moved = Vec::new();
    for path in crate::owner_reads::sorted_json_paths(&dir, false)? {
        let Some(seat) = path.file_stem().and_then(|s| s.to_str()).map(str::to_ascii_lowercase) else { continue };
        if !valid_name(&seat) {
            continue;
        }
        let dest = rest_path(global, &seat);
        if fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let old = match crate::owner_reads::read_json_opt(&path, store.max_bytes())? {
            Some((Value::Object(old), _)) => old,
            Some(_) => return Err(format!("{} is not a rest record (not a JSON object)", path.display())),
            None => continue,
        };
        let num = |k: &str| old.get(k).and_then(Value::as_f64);
        if num("until").is_some_and(|until| until <= now) {
            continue;
        }
        let text = |k: &str, dflt: &str| old.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or(dflt).to_owned();
        let mut rec = json!({"v": rest::VERSION, "seat": seat, "by": text("by", owner), "role": "owner",
            "because": text("because", "a rest the web console recorded"), "at": num("at").unwrap_or(now), "until": num("until"), "ended": null});
        // The old console wrote `kind: "rest"` for the owner's pause; only a kind fleet knows is carried.
        if let Some(kind) = old.get("kind").and_then(Value::as_str).filter(|k| rest::KIND_WORDS.iter().any(|(w, _)| w == k)) {
            rec["kind"] = json!(kind);
        }
        if rest::invalid(&rec, &seat).is_none() {
            crate::owner_writes::write_json_raw(&dest, &rec, 0o600)?;
            moved.push(seat);
        }
    }
    let mut aside = global.join(LEGACY_ASIDE);
    if fs::symlink_metadata(&aside).is_ok() {
        aside = global.join(format!("{LEGACY_ASIDE}-{}", now as i64));
    }
    fs::rename(&dir, &aside).map_err(|e| format!("set aside {}: {e}", dir.display()))?;
    Ok(moved)
}

/// Every live furlough on the one rest path, in seat order. A record that will not read is UNKNOWN, never absent, so
/// it answers Err naming it.
pub(crate) fn live_furloughs(global: &Path, now: f64) -> Result<Vec<rest::RestRecord>, String> {
    let dir = cached_rest_dir(global);
    if !existing_real_dir(global, &dir)? {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for path in crate::owner_reads::sorted_json_paths(&dir, false)? {
        let Some(seat) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        match rest_record_in(&dir, seat) {
            Reader::Read(rec) if !rest::over(&rec, now) && rec.kind.as_deref() == Some("furlough") => out.push(rec),
            Reader::Read(_) | Reader::Absent => {}
            Reader::Unknown(why) => return Err(format!("unreadable rest record {}: {why}", path.display())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_seats::lifecycle::rest_dir;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "fleetd-console-seat-rest-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn import_legacy_refuses_symlinked_rest_dir() {
        let root = TempDir::new("legacy-sym");
        let global = root.0.join("global");
        let chat = root.0.join("chat");
        let state = root.0.join("state");
        let outside = root.0.join("outside");
        for d in [&global, &chat, &state, &outside] {
            fs::create_dir_all(d).expect("create fixture dir");
        }
        let rec = json!({
            "seat": "worker-a",
            "kind": "furlough",
            "by": "owner",
            "because": "outside planted",
            "at": 1_796_000_000.0,
            "until": 4_102_444_800.0
        });
        fs::write(outside.join("worker-a.json"), rec.to_string()).expect("write outside record");
        symlink(&outside, global.join(LEGACY_DIR)).expect("symlink legacy rest dir");

        let store = DecisionStore::new(global.clone(), chat, state);
        let res = import_legacy(&store, 1_796_000_100.0);
        assert!(
            res.is_err(),
            "import_legacy must refuse symlinked legacy rest dir, got {res:?}"
        );
        assert!(
            !rest_path(&global, "worker-a").exists(),
            "outside record must not be imported through symlinked legacy dir"
        );
    }

    #[test]
    fn live_furloughs_refuses_symlinked_and_dangling_rest_dir() {
        let root = TempDir::new("furlough-sym");
        let global = root.0.join("global");
        let outside = root.0.join("outside");
        let rest_dir_path = rest_dir(&global);
        let state_dir = rest_dir_path.parent().expect("rest_dir has parent");
        fs::create_dir_all(state_dir).expect("create rest_dir parent");
        fs::create_dir_all(&outside).expect("create outside");
        let rec = json!({
            "v": rest::VERSION,
            "seat": "worker-b",
            "by": "owner",
            "role": "owner",
            "because": "outside furlough",
            "at": 1_796_000_000.0,
            "until": 4_102_444_800.0,
            "kind": "furlough",
            "ended": null
        });
        fs::write(outside.join("worker-b.json"), rec.to_string()).expect("write outside furlough");

        // 1. Symlinked seat-rest directory pointing outside global must be refused.
        symlink(&outside, &rest_dir_path).expect("symlink seat-rest dir");
        let sym_res = live_furloughs(&global, 1_796_000_100.0);
        assert!(
            sym_res.is_err(),
            "live_furloughs must refuse symlinked rest_dir, got {sym_res:?}"
        );

        // 2. Dangling symlink at seat-rest must NOT fail open as empty Vec; it is UNKNOWN (Err).
        fs::remove_file(&rest_dir_path).expect("remove symlink");
        symlink(root.0.join("nonexistent-target"), &rest_dir_path).expect("create dangling symlink");
        let dangling_res = live_furloughs(&global, 1_796_000_100.0);
        assert!(
            dangling_res.is_err(),
            "live_furloughs must refuse dangling rest_dir symlink instead of failing open, got {dangling_res:?}"
        );

        // 3. Symlinked ancestor (.state) pointing outside global must also be refused.
        let outside_state = root.0.join("outside-state");
        let outside_leaf = outside_state.join(
            rest_dir_path
                .file_name()
                .expect("rest_dir leaf"),
        );
        fs::create_dir_all(&outside_leaf).expect("create outside-state leaf");
        fs::write(outside_leaf.join("worker-b.json"), rec.to_string()).expect("write ancestor furlough");
        fs::remove_dir_all(state_dir).expect("remove real .state");
        symlink(&outside_state, state_dir).expect("symlink .state");
        let ancestor_res = live_furloughs(&global, 1_796_000_100.0);
        assert!(
            ancestor_res.is_err(),
            "live_furloughs must refuse symlinked ancestor dir, got {ancestor_res:?}"
        );
    }
}
