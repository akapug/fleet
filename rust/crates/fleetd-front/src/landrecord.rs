//! Duty 8's room pass and `fleet lanes blame` read what landed and what waits from duty 5's landing logs.

use fleetd_land::lands::{self, Every, SharedEvery};
use fleetd_tasks::clock::iso;
use fleetd_tasks::workgc::{LandDoc, LandReader, LandRow};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The [`LandReader`] over duty 5's landing logs of one record folder: the log tailer and the doc it last answered are kept per folder and re-read only when the logs say more wrote — workgc's own `land_doc` cache, moved here with the dependency it needed.
#[cfg(test)]
fn land_reader() -> LandReader {
    land_reader_shared(SharedEvery::open(Path::new("")))
}

pub(crate) fn land_reader_shared(shared: Arc<SharedEvery>) -> LandReader {
    let cached = Arc::new(Mutex::new(None::<(PathBuf, u64, Arc<LandDoc>)>));
    Arc::new(move |folder: &Path| {
        let mut slot = cached.lock().unwrap_or_else(|p| p.into_inner());
        match shared.read_with(folder, |logs, generation| {
            if let Some((of, gen, doc)) = slot.as_ref() {
                if of == folder && *gen == generation {
                    return doc.clone();
                }
            }
            let built = Arc::new(build_land_doc(logs));
            *slot = Some((folder.to_path_buf(), generation, built.clone()));
            built
        }) {
            Ok(doc) => doc,
            // An unreadable or strange log cannot prove a change was not taken out (`out`) or
            // refused (`waits`): drop the cached doc and fail closed rather than serving stale state.
            Err(_) => {
                *slot = None;
                Arc::new(LandDoc::unreadable())
            }
        }
    })
}

fn build_land_doc(logs: &Every) -> LandDoc {
    let mut new = LandDoc { waits: logs.open().chain(logs.held()).map(ToString::to_string).collect(), ..LandDoc::default() };
    let mut names: HashSet<Arc<str>> = HashSet::new();
    let mut held = |name: &str| {
        names.get(name).cloned().unwrap_or_else(|| {
            let name: Arc<str> = name.into();
            names.insert(Arc::clone(&name));
            name
        })
    };
    for (project, l) in logs.landed() {
        new.seats.insert(l.branch.clone(), l.author.clone());
        let Some((tip, _)) = &l.asked else { continue };
        let tip = tip.to_string();
        let row = LandRow {
            project: held(project),
            lane: held(&l.branch),
            seat: held(&l.author),
            commit: l.commit.to_string().into(),
            at: iso(l.at_ms as f64 / 1000.0).into(),
            out: l.out.as_ref().map(|out| out.to_string().into()),
            dangers: l.dangers.iter().map(|d| d.name().into()).collect(),
        };
        if row.out.is_some() {
            new.out.insert(tip.clone());
        } else {
            new.out.remove(&tip);
            if l.branch.starts_with("lane/") {
                new.lanes.entry(l.branch.clone()).or_default().insert(tip.clone());
            }
        }
        new.rows.insert(tip, row);
    }
    new
}

/// The landing-log readers composed by the front (`workgc::LandReader`, planner's `LandsReader`,
/// duty 2's `seat_lands`, and the shared [`SharedEvery`] for duty 6's `mood.lead_sentence`), backed
/// by one shared [`SharedEvery`] over `<global>/land`.
pub(crate) fn land_readers(
    global: &Path,
) -> (LandReader, fleetd_planner::board::LandsReader, fleetd_seats::bodies::Lands, Arc<SharedEvery>) {
    let lands_folder = global.join(lands::FOLDER);
    let shared = SharedEvery::open(&lands_folder);
    let workgc_reader = land_reader_shared(Arc::clone(&shared));
    let planner_shared = Arc::clone(&shared);
    let planner_folder = lands_folder.clone();
    let planner_lands: fleetd_planner::board::LandsReader = Arc::new(move || {
        planner_shared
            .read_with(&planner_folder, |every, _| land_outcomes(every))
            .map_err(|fleetd_land::kinds::Fault(why)| why)
    });
    let seat_reader = fleetd_console::seat_lands(global, Arc::clone(&shared));
    (workgc_reader, planner_lands, seat_reader, shared)
}

fn land_outcomes(every: &Every) -> Vec<fleetd_tasks::brief::LandOutcome> {
    let mut out = Vec::new();
    for (_, lands) in every.logs() {
        for l in &lands.landed {
            out.push(fleetd_tasks::brief::LandOutcome {
                branch: l.branch.clone(),
                author: l.author.clone(),
                at_ms: l.at_ms,
                came_back: l.out.is_some(),
                out_at_ms: Some(l.out_at_ms),
            });
        }
        for b in &lands.back {
            out.push(fleetd_tasks::brief::LandOutcome {
                branch: b.branch.clone(),
                author: b.author.clone(),
                at_ms: b.at_ms,
                came_back: true,
                out_at_ms: None,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        assert_eq!(&*row.lane, "lane/x");
        assert_eq!(&*row.seat, "fleet-seat-a");
        assert_eq!(&*row.commit, merge.as_str());
        assert_eq!(&*row.at, "2026-12-23T18:19:13Z", "{row:?}");
        assert!(row.out.is_none(), "{row:?}");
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

    /// danger: lost-data: rows one reader consumed while a log faulted must reach the others, or workgc
    /// keeps calling a taken-out change landed until some log grows again.
    #[test]
    fn rows_read_during_another_readers_fault_reach_the_workgc_doc() {
        let (dir, log, tip) = dir_with_one_landing("fault-gen");
        let global = dir.with_extension("global");
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let land_dir = global.join(lands::FOLDER);
        std::fs::rename(&dir, &land_dir).unwrap();
        let log = land_dir.join(log.file_name().unwrap());
        let (workgc_read, planner_read, _, _) = land_readers(&global);
        assert!(!workgc_read(&land_dir).out.contains(&tip));

        let taken_out = json!({"taken_out": {"change": "lane/x", "commit": "f".repeat(40),
            "because": {"word": {"by": "a", "why": "broken"}}}});
        std::fs::write(&log, format!("{}{}\n",
            std::fs::read_to_string(&log).unwrap(),
            json!({"seq": 3, "at_ms": 3, "event": taken_out}))).unwrap();
        // Another project's log is missing for one read, which the planner makes.
        std::fs::write(land_dir.join("other.json"), "{}").unwrap();
        assert!(planner_read().is_err());
        std::fs::remove_file(land_dir.join("other.json")).unwrap();

        let doc = workgc_read(&land_dir);
        let _ = std::fs::remove_file(lands::snapshot_path(&land_dir));
        let _ = std::fs::remove_dir_all(&global);
        assert!(doc.out.contains(&tip), "the take-out the planner's read consumed: {doc:?}");
    }

    /// danger: stuck: three independent lands::Every readers in fleetd-front (landrecord::land_reader,
    /// planner lands_reader, and fleetd_console::seat_lands) each re-read the entire ~165 MiB rotated
    /// landing log (~500 MiB burst per rotation) and race on land.every-state.tmp.
    #[cfg(target_os = "linux")]
    #[test]
    fn shared_land_readers_read_rotated_log_once_across_all_three_consumers() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let global = std::env::temp_dir().join(format!("landrecord-shared-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let land_dir = global.join(lands::FOLDER);
        std::fs::create_dir_all(&land_dir).unwrap();

        let make_log = |count: u64, base_seq: u64| -> String {
            let pad = "p".repeat(180);
            let mut buf = String::with_capacity((count as usize) * 600);
            for i in 0..count {
                let tip = format!("{:040x}", base_seq + i + 1);
                let merge = format!("{:040x}", base_seq + i + 100_001);
                let base = "c".repeat(40);
                let id = format!("lane/x-{i}");
                let asked = json!({"id": id, "project": "toy", "author": "seat-a", "author_family": "x",
                    "tip": tip, "base": base, "asked_at_ms": i + 1});
                let landed = json!({"change": id, "author": "seat-a",
                    "place": {"commit": merge, "tree": "d".repeat(40), "parent": base},
                    "touched": {"paths": [pad], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": i + 1, "waited": []});
                buf.push_str(&json!({"seq": base_seq + i * 2 + 1, "at_ms": i + 1, "event": {"asked": asked}}).to_string());
                buf.push('\n');
                buf.push_str(&json!({"seq": base_seq + i * 2 + 2, "at_ms": i + 2, "event": {"landed": landed}}).to_string());
                buf.push('\n');
            }
            buf
        };

        let log = land_dir.join("toy.jsonl");
        std::fs::write(&log, make_log(1200, 0)).unwrap();

        let (workgc_read, planner_read, seat_read, _) = land_readers(&global);
        assert_eq!(workgc_read(&land_dir).rows.len(), 1200);
        assert_eq!(planner_read().unwrap().len(), 1200);
        assert_eq!(seat_read().0.len(), 1200);

        let tmp = land_dir.join("toy.jsonl.rot");
        let rotated = make_log(1400, 10_000);
        let log_len = rotated.len() as u64;
        std::fs::write(&tmp, &rotated).unwrap();
        std::fs::rename(&tmp, &log).unwrap();

        let mark = fleetd_infra::proc::thread_read_mark();
        let doc = workgc_read(&land_dir);
        let outcomes = planner_read().unwrap();
        let (seat_rows, why) = seat_read();
        let read_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);

        let _ = std::fs::remove_file(lands::snapshot_path(&land_dir));
        let _ = std::fs::remove_dir_all(&global);

        assert_eq!(why, None);
        assert_eq!(doc.rows.len(), 1400);
        assert_eq!(outcomes.len(), 1400);
        assert_eq!(seat_rows.len(), 1400);
        assert!(
            read_bytes < log_len + 256 * 1024,
            "all 3 front land readers must read a rotated {log_len} B log ONCE, not 3x (read {read_bytes} B)",
        );
    }
}
