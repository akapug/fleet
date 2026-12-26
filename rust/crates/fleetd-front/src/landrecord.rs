//! Duty 8's room pass and `fleet lanes blame` read what landed and what waits from duty 5's landing logs.

use fleetd_land::lands::{self, Every};
use fleetd_tasks::clock::iso;
use fleetd_tasks::workgc::{LandDoc, LandReader};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often a followed folder's state is written back to its [`lands::snapshot_path`]: often enough
/// that a restart loses seconds of log, rare enough that the write is not a pass's work.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(60);

/// The [`LandReader`] over duty 5's landing logs of one record folder: the log tailer and the doc it last answered are kept per folder and re-read only when the logs say more wrote — workgc's own `land_doc` cache, moved here with the dependency it needed.
pub fn land_reader() -> LandReader {
    let seen = Arc::new(Mutex::new(None::<(PathBuf, Every, Option<Arc<LandDoc>>, Option<Instant>)>));
    Arc::new(move |folder: &Path| {
        let mut seen = seen.lock().unwrap_or_else(|p| p.into_inner());
        if seen.as_ref().is_none_or(|(of, ..)| *of != folder) {
            let every = Every::load(&lands::snapshot_path(folder)).unwrap_or_default();
            *seen = Some((folder.to_path_buf(), every, None, None));
        }
        let Some((_, logs, doc, saved)) = seen.as_mut() else { return Arc::new(LandDoc::unreadable()) };
        match logs.read(folder) {
            Ok(false) => {
                if let Some(cached) = doc.as_ref() {
                    return cached.clone();
                }
            }
            Ok(true) => {}
            // An unreadable or strange log cannot prove a change was not taken out (`out`) or
            // refused (`waits`): drop the cached doc and fail closed rather than serving stale state.
            Err(_) => {
                *doc = None;
                return Arc::new(LandDoc::unreadable());
            }
        }
        let mut new = LandDoc { waits: logs.open().chain(logs.held()).map(ToString::to_string).collect(), ..LandDoc::default() };
        for (project, l) in logs.landed() {
            new.seats.insert(l.branch.clone(), l.author.clone());
            let Some((tip, _)) = &l.asked else { continue };
            let tip = tip.to_string();
            if let Some(out) = &l.out {
                new.out.insert(tip.clone());
                new.rows.insert(tip, json!({"project": project, "lane": l.branch, "seat": l.author, "commit": l.commit, "at": iso(l.at_ms as f64 / 1000.0), "out": out}));
                continue;
            }
            new.out.remove(&tip);
            new.rows.insert(tip.clone(), json!({"project": project, "lane": l.branch, "seat": l.author, "commit": l.commit, "at": iso(l.at_ms as f64 / 1000.0)}));
            if l.branch.starts_with("lane/") {
                new.lanes.entry(l.branch.clone()).or_default().insert(tip);
            }
        }
        let built = Arc::new(new);
        *doc = Some(built.clone());
        if saved.is_none_or(|at| at.elapsed() >= SNAPSHOT_EVERY) {
            // A failed write only means the next start reads cold, as before; it never fails the doc,
            // and the mark still moves so a failing disk is not written at every call.
            let _ = logs.save(&lands::snapshot_path(folder));
            *saved = Some(Instant::now());
        }
        built
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The asked+landed pair of one change, as the land door writes it: the doc the room pass and the blame read.
    fn asked_and_landed(tip: &str, merge: &str) -> (serde_json::Value, serde_json::Value) {
        let asked = json!({"id": "lane/x", "project": "toy", "author": "fleet-seat-a", "author_family": "x",
            "tip": tip, "base": "c".repeat(40), "asked_at_ms": 1});
        let landed = json!({"change": "lane/x", "author": "fleet-seat-a",
            "place": {"commit": merge, "tree": "d".repeat(40), "parent": "c".repeat(40)},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": 1, "waited": []});
        (asked, landed)
    }

    /// A temp folder whose `toy.jsonl` holds the asked+landed pair of `lane/x`: (dir, log, tip).
    fn dir_with_one_landing(tag: &str) -> (PathBuf, PathBuf, String) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("landrecord-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tip = "a".repeat(40);
        let (asked, landed) = asked_and_landed(&tip, &"b".repeat(40));
        let log = dir.join("toy.jsonl");
        std::fs::write(&log, format!("{}\n{}\n",
            json!({"seq": 1, "at_ms": 1, "event": {"asked": asked}}),
            json!({"seq": 2, "at_ms": 2, "event": {"landed": landed}}))).unwrap();
        (dir, log, tip)
    }

    /// The asked+landed pair of one change, as the land door writes it: the doc the room pass and the blame read.
    #[test]
    fn the_reader_answers_the_doc_the_logs_name() {
        let dir = std::env::temp_dir().join(format!("landrecord-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tip = "a".repeat(40);
        let merge = "b".repeat(40);
        let (asked, landed) = asked_and_landed(&tip, &merge);
        std::fs::write(dir.join("toy.jsonl"), format!("{}\n{}\n",
            json!({"seq": 1, "at_ms": 1, "event": {"asked": asked}}),
            json!({"seq": 2, "at_ms": 1_798_049_953_863_u64, "event": {"landed": landed}}))).unwrap();
        let read = land_reader();
        let doc = read(&dir);
        assert_eq!(doc.lanes.get("lane/x").map(|t| t.contains(&tip)), Some(true), "{doc:?}");
        assert_eq!(doc.seats.get("lane/x").map(String::as_str), Some("fleet-seat-a"));
        assert!(doc.waits.is_empty(), "an answered ask is no wait: {doc:?}");
        let row = &doc.rows[&tip];
        assert_eq!(row["lane"].as_str(), Some("lane/x"));
        assert_eq!(row["seat"].as_str(), Some("fleet-seat-a"));
        assert_eq!(row["commit"].as_str(), Some(merge.as_str()));
        assert_eq!(row["at"].as_str(), Some("2026-12-23T18:19:13Z"), "{row}");
        assert!(row.get("out").is_none(), "{row}");
        // A second look at an unchanged folder answers the same doc, not a re-read's guess.
        assert!(Arc::ptr_eq(&doc, &read(&dir)), "the tailer's cache answers the same doc");
        let _ = std::fs::remove_file(lands::snapshot_path(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A landing log that fails to read (corrupt trailing row, unreadable log, or strange event) must
    /// never serve the stale prior doc (whose stale `waits` or missing `out` would shorten idle bounds
    /// in workgc and remove a refused or taken-out room early), and must recover once readable again.
    #[test]
    fn unreadable_log_fails_closed_without_serving_stale_waits_or_lanes() {
        let (dir, log, tip_landed) = dir_with_one_landing("unreadable");
        let tip_wait = "e".repeat(40);
        let asked_wait = json!({"id": "lane/y", "project": "toy", "author": "fleet-seat-a", "author_family": "x",
            "tip": tip_wait, "base": "c".repeat(40), "asked_at_ms": 3});
        let good = format!("{}{}\n",
            std::fs::read_to_string(&log).unwrap(),
            json!({"seq": 3, "at_ms": 3, "event": {"asked": asked_wait}}));
        std::fs::write(&log, &good).unwrap();

        let read = land_reader();
        let doc1 = read(&dir);
        assert_eq!(doc1.lanes.get("lane/x").map(|t| t.contains(&tip_landed)), Some(true), "{doc1:?}");
        assert!(doc1.waits.contains(&tip_wait), "{doc1:?}");

        // Append a corrupt line so Every::read fails (e.g. truncated/corrupt tail hiding a TakenOut or Refused).
        std::fs::write(&log, format!("{good}{{not valid json\n")).unwrap();
        let doc2 = read(&dir);
        assert!(doc2.unreadable, "unreadable log must mark LandDoc unreadable: {doc2:?}");
        assert!(doc2.waits.is_empty(), "unreadable log must not serve stale waits: {doc2:?}");
        assert!(doc2.lanes.is_empty(), "unreadable log must not serve stale lanes: {doc2:?}");

        // Once the log is repaired with TakenOut + Refused, the next read recovers cleanly.
        let taken_out = json!({"taken_out": {"change": "lane/x", "commit": "f".repeat(40),
            "because": {"word": {"by": "a", "why": "broken"}}}});
        let refused = json!({"refused": {"change": "lane/y", "author": "fleet-seat-a",
            "why": {"conflict": {"with": [], "paths": ["f"]}}}});
        std::fs::write(&log, format!("{good}{}\n{}\n",
            json!({"seq": 4, "at_ms": 4, "event": taken_out}),
            json!({"seq": 5, "at_ms": 5, "event": refused}))).unwrap();
        let doc3 = read(&dir);
        assert!(!doc3.unreadable, "repaired log must clear unreadable: {doc3:?}");
        assert!(doc3.out.contains(&tip_landed), "repaired log must observe TakenOut: {doc3:?}");
        assert!(!doc3.waits.contains(&tip_wait), "repaired log must observe Refused: {doc3:?}");
        let _ = std::fs::remove_file(lands::snapshot_path(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a resumed LandDoc that drops a landing or keeps a stale wait collects or parks a room wrongly; without this a snapshot resume ships green.
    #[test]
    fn a_reader_restarted_from_the_snapshot_answers_the_same_doc() {
        let (dir, log, tip) = dir_with_one_landing("snap");

        // The first reader follows the log and leaves its state snapshotted for the next start.
        let first = land_reader();
        let doc1 = first(&dir);
        assert_eq!(doc1.lanes.get("lane/x").map(|t| t.contains(&tip)), Some(true), "{doc1:?}");
        let snap = lands::snapshot_path(&dir);
        assert!(snap.exists(), "the followed state snapshots for the next start");
        let saved = Every::load(&snap).expect("the snapshot reads");
        assert_eq!(saved.landed().count(), 1, "the snapshot holds what the log said");

        // What the log gains before the next start: one change asked and not yet answered.
        let waiting = "e".repeat(40);
        let open = json!({"id": "lane/y", "project": "toy", "author": "fleet-seat-a", "author_family": "x",
            "tip": waiting, "base": "c".repeat(40), "asked_at_ms": 3});
        std::fs::write(&log, format!("{}{}\n",
            std::fs::read_to_string(&log).unwrap(),
            json!({"seq": 3, "at_ms": 3, "event": {"asked": open}}))).unwrap();

        // A reader started now — the restart — resumes the cursor and answers old and new alike.
        let second = land_reader();
        let doc2 = second(&dir);
        assert_eq!(doc2.lanes.get("lane/x").map(|t| t.contains(&tip)), Some(true), "{doc2:?}");
        assert!(doc2.waits.contains(&waiting), "the ask written while down is seen: {doc2:?}");
        assert!(!doc2.unreadable, "{doc2:?}");
        let _ = std::fs::remove_file(&snap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a missing `NAME.jsonl` beside `NAME.json` reads as unreadable (never empty),
    /// keeping a taken-out room past 1h (inside 72h `work.gc_idle_s`) with "the landing record does not read".
    #[test]
    fn missing_log_beside_project_settings_marks_unreadable_and_keeps_taken_out_room() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("landrecord-missing-log-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let land_dir = dir.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();

        // Project settings present, landing log missing -> unreadable.
        std::fs::write(land_dir.join("toy.json"), "{}").unwrap();
        let read = land_reader();
        let doc1 = read(&land_dir);
        assert!(doc1.unreadable, "NAME.json without NAME.jsonl must mark LandDoc unreadable: {doc1:?}");

        // End-to-end workgc pass with production land_reader() bound: a landed/taken-out lane room 4h old
        // (past 1h work.gc_landed_idle_s, inside 72h work.gc_idle_s) must be KEPT and say why.
        let repo = dir.join("repo");
        let lane_root = dir.join("repo-wt");
        let trash = dir.join("trash");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&lane_root).unwrap();
        let git = |cwd: &Path, args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a"), "1\n").unwrap();
        git(&repo, &["add", "a"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let room = lane_root.join("lane-0");
        git(&repo, &["worktree", "add", "-q", "-b", "lane/0", room.to_str().unwrap()]);
        std::fs::write(room.join("b"), "2\n").unwrap();
        git(&room, &["add", "b"]);
        git(&room, &["commit", "-q", "-m", "landed then taken out"]);
        let tip = git(&room, &["rev-parse", "HEAD"]).trim().to_owned();
        git(&repo, &["merge", "-q", "--no-edit", "lane/0"]);

        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("settings.json"),
            json!({
                "work.gc_trash_dir": trash,
                "work.gc_land_record": land_dir,
                "work.gc_landed_idle_s": 3_600,
                "work.gc_idle_s": 3 * 86_400,
                "work.reap.min_idle_h": 6,
                "work.reap.abandon_days": 14,
                "trash.mount_dir": "",
            })
            .to_string(),
        )
        .unwrap();
        let settings = fleetd_tasks::settings::Settings::load(&state).expect("settings");
        fleetd_tasks::workgc::bind_land_reader(land_reader());

        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 + 4 * 3_600;
        let got = fleetd_tasks::workgc::pass_at(&state, &repo, &settings, true, now_s).expect("pass");
        let lines = got["lines"].to_string();
        assert!(room.is_dir(), "missing log beside NAME.json must keep room for 72h, not delete at 1h: {lines}");
        assert!(lines.contains("inside work.gc_idle_s"), "expected keep inside work.gc_idle_s: {lines}");
        assert!(lines.contains("the landing record does not read"), "expected keep line to name unreadable landing record: {lines}");

        // Restore toy.jsonl recording Asked + Landed + TakenOut: reader recovers (unreadable=false),
        // room is still kept inside work.gc_idle_s (because it was taken out), without the unreadable note.
        let merge = git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let base = "c".repeat(40);
        let asked = json!({"id": "lane/0", "project": "toy", "author": "fleet-seat-a", "author_family": "x",
            "tip": tip, "base": base, "asked_at_ms": 1});
        let landed = json!({"change": "lane/0", "author": "fleet-seat-a",
            "place": {"commit": merge, "tree": "d".repeat(40), "parent": base},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": 1, "waited": []});
        let taken_out = json!({"change": "lane/0", "commit": "f".repeat(40),
            "because": {"word": {"by": "a", "why": "broken"}}});
        let log_path = land_dir.join("toy.jsonl");
        std::fs::write(
            &log_path,
            format!(
                "{}\n{}\n{}\n",
                json!({"seq": 1, "at_ms": 1, "event": {"asked": asked}}),
                json!({"seq": 2, "at_ms": 2, "event": {"landed": landed}}),
                json!({"seq": 3, "at_ms": 3, "event": {"taken_out": taken_out}})
            ),
        )
        .unwrap();
        let doc2 = read(&land_dir);
        assert!(!doc2.unreadable, "restored log must clear unreadable: {doc2:?}");
        assert!(doc2.out.contains(&tip), "restored log must record TakenOut: {doc2:?}");

        let got2 = fleetd_tasks::workgc::pass_at(&state, &repo, &settings, true, now_s).expect("pass 2");
        let lines2 = got2["lines"].to_string();
        assert!(room.is_dir(), "taken-out room must stay kept after log recovery: {lines2}");
        assert!(lines2.contains("inside work.gc_idle_s"), "taken-out room waits work.gc_idle_s: {lines2}");
        assert!(!lines2.contains("the landing record does not read"), "readable log must not say unreadable: {lines2}");

        // Delete toy.jsonl again after warm cache: must drop cached doc and mark unreadable again.
        std::fs::remove_file(&log_path).unwrap();
        let doc3 = read(&land_dir);
        assert!(doc3.unreadable, "removed log beside NAME.json must drop cache and mark unreadable: {doc3:?}");
        assert!(doc3.out.is_empty(), "unreadable doc must not serve stale out: {doc3:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
