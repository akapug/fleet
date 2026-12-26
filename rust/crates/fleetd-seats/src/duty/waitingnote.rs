//! What waits for the owner, said where he already looks: a note under a project's name in the pane host's window,
//! "2 cards wait for you" (`seats.orca_waiting_note`). The cards are the ones the console's On You page shows as needing
//! him now, counted by that page's own reader ([`super::WaitingRead`], bound by the front); nothing here reads a ledger.
//!
//! The note stands on the folder the project's panes are filed under (the start's own answer), so it is the row its seats
//! stand in. A card counts for the page's project of it, else for the project of the seat that asked; with neither it is
//! counted nowhere. A note is written only over an empty one or one fleet wrote: any other is somebody's, and stays.
//! Run by the seat waker at the end of its look; a host that fails is left for the next look.

use super::SeatsDuty;
use fleetd_infra::filecache::FileStamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The setting that governs the notes.
const KEY: &str = "seats.orca_waiting_note";
/// What fleet wrote, by folder, under the fleet global dir.
const KEPT: &str = ".state/orca-waiting-notes.json";
const KEPT_CACHE_CAP: usize = 16;

type KeptCacheEntry = (PathBuf, FileStamp, Arc<BTreeMap<String, Kept>>);

static KEPT_CACHE: OnceLock<Mutex<Vec<KeptCacheEntry>>> = OnceLock::new();

fn kept_cache() -> &'static Mutex<Vec<KeptCacheEntry>> {
    KEPT_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let held = KEPT_CACHE.get()?.lock().ok()?;
            let bytes: u64 = held
                .iter()
                .map(|(p, _, map)| {
                    let entries_b: usize = map
                        .iter()
                        .map(|(k, v)| {
                            k.len()
                                + v.ours.iter().map(String::len).sum::<usize>()
                                + v.said.as_ref().map_or(0, String::len)
                                + 64
                        })
                        .sum();
                    (p.as_os_str().len() + entries_b + 64) as u64
                })
                .sum();
            Some(vec![fleetd_infra::heap::Reading::new(
                "seats.waitingnote.kept",
                "fleetd-seats/src/duty/waitingnote.rs:KEPT_CACHE",
                "stat-keyed .state/orca-waiting-notes.json cache",
            )
            .bound(KEPT_CACHE_CAP)
            .entries(held.len())
            .bytes(bytes)])
        });
        Mutex::new(Vec::new())
    })
}

fn evict_kept(path: &Path) {
    if let Some(cache) = KEPT_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
    }
}

fn read_kept_cached(path: &Path) -> Result<Arc<BTreeMap<String, Kept>>, String> {
    let stamp = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => FileStamp::from_meta(&m),
        Ok(_) => {
            evict_kept(path);
            return Err(format!("{}: not a regular file", path.display()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_kept(path);
            return Ok(Arc::new(BTreeMap::new()));
        }
        Err(e) => {
            evict_kept(path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let cache = kept_cache();
    if stamp.settled() {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == path && *s == stamp) {
            let entry = held.remove(pos);
            let doc = Arc::clone(&entry.2);
            held.push(entry);
            return Ok(doc);
        }
    }
    let map: BTreeMap<String, Kept> = match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_kept(path);
            return Ok(Arc::new(BTreeMap::new()));
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc = Arc::new(map);
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, _, _)| p != path);
    if held.len() >= KEPT_CACHE_CAP {
        held.remove(0);
    }
    held.push((path.to_path_buf(), stamp, Arc::clone(&doc)));
    Ok(doc)
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Kept {
    /// The notes there that may be fleet's: the last one written, and during a write the one going in.
    ours: Vec<String>,
    /// The count's words last dealt with (written, or left to somebody's note): nothing is asked until they change.
    said: Option<String>,
}

fn words(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "1 card waits for you".to_owned(),
        n => format!("{n} cards wait for you"),
    }
}

/// The cards waiting per folder; None while no reader is bound.
fn counted(duty: &SeatsDuty, settings: &Map<String, Value>) -> Result<Option<BTreeMap<String, usize>>, String> {
    if super::settings::fleet_setting(settings, KEY, &duty.state_root).ok().and_then(|v| v.as_bool()) != Some(true)
        || !fleetd_bones::panehost::orca_used(&duty.global_dir)
    {
        // Off, or no seat here stands in Orca: fleet's own notes are taken away, and with none there Orca is not asked.
        return Ok(Some(BTreeMap::new()));
    }
    let Some(read) = duty.waiting.get() else { return Ok(None) };
    let mut counts = BTreeMap::new();
    let reg = duty.register();
    for (project, asker) in read()? {
        let folder = match (project, asker) {
            (Some(project), _) => super::start::project_folder(&duty.global_dir, &project, settings),
            (None, Some(asker)) => duty
                .cached_seat_record(&reg, &asker)
                .map_err(|e| format!("{asker}'s record: {e}"))?
                .and_then(|record| super::start::start_folder(&duty.global_dir, &asker, &record, settings).ok().flatten()),
            (None, None) => None,
        };
        if let Some(folder) = folder { *counts.entry(folder).or_insert(0) += 1; }
    }
    Ok(Some(counts))
}

// writes: fleet's own
pub(super) fn pass(duty: &SeatsDuty) -> Result<(), String> {
    let settings = super::settings::read_settings_cached(&duty.global_dir)?;
    let Some(counts) = counted(duty, &settings)? else { return Ok(()) };
    let path = duty.global_dir.join(KEPT);
    let kept_shared = read_kept_cached(&path)?;
    let mut kept_owned: Option<BTreeMap<String, Kept>> = None;
    let save = |kept: &BTreeMap<String, Kept>| {
        let dir = path.parent().expect("the state file has a folder");
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(&path, json!(kept).to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        evict_kept(&path);
        Ok::<(), String>(())
    };
    let folders: BTreeSet<String> = counts.keys().chain(kept_shared.keys()).cloned().collect();
    let mut host = None;
    for folder in folders {
        let want = words(counts.get(&folder).copied().unwrap_or(0));
        let current = kept_owned.as_ref().unwrap_or(&*kept_shared);
        let mut was = current.get(&folder).cloned().unwrap_or_default();
        if was.said.as_ref() == Some(&want) { continue; }
        if host.is_none() { host = Some(super::resolve_host(duty, Some("orca"), "seat-wake")?); }
        let Some(host) = host.as_deref() else { break };
        // A host that shows no notes.
        let Some(read) = host.workspace_note(&folder) else { return Ok(()) };
        let Some(now) = read.map_err(|e| e.to_string())? else {
            // No workspace there: asked again while cards wait, forgotten once none do.
            if want.is_empty() && kept_owned.as_ref().unwrap_or(&*kept_shared).contains_key(&folder) {
                let kept = kept_owned.get_or_insert_with(|| (*kept_shared).clone());
                if kept.remove(&folder).is_some() { save(kept)?; }
            }
            continue;
        };
        let kept = kept_owned.get_or_insert_with(|| (*kept_shared).clone());
        let theirs = !now.is_empty() && !was.ours.contains(&now);
        if !theirs && now != want {
            // Kept before the write, so a note that went in unrecorded is still known as fleet's.
            was = Kept { ours: [&now, &want].into_iter().filter(|n| !n.is_empty()).cloned().collect(), said: None };
            kept.insert(folder.clone(), was.clone());
            save(kept)?;
            host.set_workspace_note(&folder, &want).map_err(|e| e.to_string())?;
        }
        if want.is_empty() {
            kept.remove(&folder);
        } else {
            if !theirs { was.ours = vec![want.clone()]; }
            was.said = Some(want);
            kept.insert(folder, was);
        }
        save(kept)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tmux, herdr and headless show no notes: the look asks, hears None and writes nothing.
    #[test]
    fn a_host_that_shows_no_notes_does_nothing() {
        let root = std::env::temp_dir().join(format!("g5-waitnote-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"seats.pane_project_folders": ["demo=/p/demo"]}"#).unwrap();
        let mut duty = SeatsDuty::new(&root, &root, None);
        let global = root.clone();
        duty.host_fn = Some(std::sync::Arc::new(move |_| {
            let settings = crate::duty::settings::DutyHostSettings { global: &global, state_root: &global };
            crate::host::host_of(&settings, "headless").map_err(|e| e.to_string())
        }));
        duty.bind_waiting(std::sync::Arc::new(|| Ok(vec![(Some("demo".into()), None)])));
        let said = pass(&duty);
        let kept = root.join(KEPT).exists();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((said, kept), (Ok(()), false));
    }

    #[test]
    fn waitingnote_pass_caches_kept_and_asker_records_on_steady_ticks() {
        let root = std::env::temp_dir().join(format!("t14093-waitnote-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"seats.orca_waiting_note": true, "seats.pane_host": "orca", "seats.pane_project_folders": ["demo=/p/demo"]}"#,
        )
        .unwrap();
        // Seed a ~64 KiB kept file with "1 card waits for you" already recorded for /p/demo.
        let mut kept = BTreeMap::new();
        kept.insert("/p/demo".to_owned(), Kept { ours: vec!["1 card waits for you".into()], said: Some("1 card waits for you".into()) });
        for i in 0..800 {
            kept.insert(
                format!("/p/idle-folder-{i:04}"),
                Kept { ours: vec![], said: Some(String::new()) },
            );
        }
        std::fs::write(root.join(KEPT), json!(kept).to_string()).unwrap();

        // Seed a ~32 KiB seat record for asker "seat-a" whose project is "demo".
        let reg = crate::duty::register_at(&root, &root);
        let mut rec = Map::new();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!("seat-a"));
        rec.insert("project".into(), json!("demo"));
        rec.insert("harness".into(), json!("claude-native"));
        rec.insert("padding".into(), json!("x".repeat(32 * 1024)));
        crate::record::put_map(&reg, "seat-a", &mut rec).unwrap();

        let duty = SeatsDuty::new(&root, &root, None);
        duty.bind_waiting(std::sync::Arc::new(|| Ok(vec![(None, Some("seat-a".into()))])));

        // Advance test clock so FileStamp::settled() engages, then prime cold pass.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        pass(&duty).expect("cold waitingnote pass");

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            pass(&duty).expect("warm waitingnote pass");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            warm_rchar < 16_384,
            "10 warm waitingnote::pass ticks over 64 KiB kept + 32 KiB seat record must read < 16 KiB, read {warm_rchar} B"
        );
        assert!(
            fleetd_infra::heap::registered().iter().any(|r| r.owner == "seats.waitingnote.kept"),
            "seats.waitingnote.kept must register in heap census"
        );
        // Editing the kept file on disk must invalidate the FileStamp cache immediately.
        let updated = read_kept_cached(&root.join(KEPT)).expect("cached read");
        assert!(updated.contains_key("/p/demo"));
        std::fs::write(root.join(KEPT), "{}").unwrap();
        let after_edit = read_kept_cached(&root.join(KEPT)).expect("re-read after edit");
        assert!(after_edit.is_empty(), "editing kept file must invalidate FileStamp cache");
        duty.watches.stop();
        let _ = std::fs::remove_dir_all(&root);
    }
}
