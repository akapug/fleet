//! The map index's tests: the word index, the term laws, the keep across a restart, and the estate's answers.
//!
//! `use super::*` resolves to the `map_index` root, so the tests see the index, its folds, its helpers and its
//! constants as they did when this was one file.

use super::folds::format_ymd_utc;
use super::words::Words;
use super::wordindex::words_blob_str;
use super::*;

use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn words_fts5_prefix_add_drop_and_counted() {
    let w: Words<String> = Words::new();
    let s0 = w
        .add("doc-a".to_string(), &words_blob_str("quasar rig-adapter fts5"))
        .unwrap();
    let _s1 = w
        .add("doc-b".to_string(), &words_blob_str("quasar other"))
        .unwrap();
    w.publish();

    let (matched, exact) = w.match_keys(&["quasar".into()], 1);
    assert!(exact);
    let set = matched.unwrap();
    assert_eq!(
        set.into_iter().collect::<BTreeSet<_>>(),
        ["doc-a".to_string(), "doc-b".to_string()].into_iter().collect()
    );

    let (matched2, exact2) = w.match_keys(&["adapter".into()], 1);
    assert!(exact2);
    assert_eq!(
        matched2.unwrap().into_iter().collect::<Vec<_>>(),
        vec!["doc-a".to_string()]
    );

    w.drop_slot(Some(s0));
    w.publish();
    let (matched3, _) = w.match_keys(&["quasar".into()], 1);
    assert_eq!(
        matched3.unwrap().into_iter().collect::<Vec<_>>(),
        vec!["doc-b".to_string()]
    );
}

#[test]
fn terms_of_and_wcount_match_python_law() {
    let stop: HashSet<String> = ["the", "and", "a"].into_iter().map(String::from).collect();
    assert_eq!(
        terms_of("The Quasar rig-adapter and map.inject!", &stop),
        vec!["quasar", "rig-adapter", "map.inject"]
    );
    assert_eq!(wcount("rig rigs rig-adapter trigger", "rig", false), 3);
    assert_eq!(wcount("trigger", "rig", false), 0);
    assert!(search_word("quasar"));
    assert!(!search_word("i.e"));
    assert!(!search_word("3.14"));
    assert!(!search_word("12345"));
}

#[test]
fn format_ymd_utc_epoch_and_known_date() {
    assert_eq!(format_ymd_utc(0), "1970-01-01");
    assert_eq!(format_ymd_utc(1_700_000_000), "2023-11-14");
}

// ---------------------------------------------------------------- kept across a restart

/// A small estate of every file-backed source: a journal, a doc, a chat room and (where git runs) a trunk commit.
struct Estate {
    root: PathBuf,
    git: bool,
}

impl Estate {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("map-keep-{tag}-{}-{}", std::process::id(), now_ns()));
        let _ = fs::remove_dir_all(&root);
        for d in ["home/_global", "home/seat-a/journal", "docs", "chat", "repo", "state"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("home/seat-a/journal/a.md"), "# Alpha\nzebrafish notes\n").unwrap();
        fs::write(root.join("docs/guide.md"), "# Guide\nquokka here\n").unwrap();
        fs::write(root.join("chat/fleet.jsonl"), Self::row("m1", "narwhal sighting")).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(root.join("repo"))
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let git = git(&["init", "-q", "-b", "main"]) && git(&["commit", "-q", "--allow-empty", "-m", "feat: axolotl"]);
        let settings = serde_json::json!({
            "map.doc_roots": [root.join("docs").display().to_string()],
        })
        .to_string();
        fs::write(root.join("home/_global/settings.json"), settings).unwrap();
        Self { root, git }
    }

    fn row(id: &str, text: &str) -> String {
        let mut line = serde_json::json!({
            "id": id, "from": "a", "ts": "2026-12-02T00:00:00Z", "text": text,
        })
        .to_string();
        line.push('\n');
        line
    }

    fn index(&self) -> Arc<MapIndex> {
        Arc::new(MapIndex::new(
            self.root.join("home/_global"),
            Some(self.root.join("chat")),
            self.git.then(|| self.root.join("repo")),
            None,
            Some(self.root.join("state/.state/map")),
        ))
    }

    /// Past the racy window, so what the first index read is provably what is on disk: the clock the
    /// window measures against is shifted, not the wall slept out.
    fn settle() -> fleetd_infra::time::TestClockGuard {
        fleetd_infra::time::advance_test_clock(Duration::from_secs(3))
    }

}

impl Drop for Estate {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn hits(index: &Arc<MapIndex>, q: &str, source: &str) -> Vec<String> {
    let res = index.query(q, Some(30), Some(&[source.to_string()]), None, Some(10.0), None);
    let rec = res.sources.iter().find(|r| r.source == source).expect("the source's record");
    assert!(rec.readable, "{source} is not readable: {} {:?}", rec.state, rec.reason);
    let mut out: Vec<String> = rec.hits.iter().map(|h| h.address.clone()).collect();
    out.sort();
    out
}

fn every_hit(index: &Arc<MapIndex>, git: bool) -> Vec<Vec<String>> {
    let mut out = vec![
        hits(index, "zebrafish", "journals"),
        hits(index, "quokka", "docs"),
        hits(index, "narwhal", "chat"),
    ];
    if git {
        out.push(hits(index, "axolotl", "commits"));
    }
    out
}

#[test]
fn a_restart_over_an_unchanged_estate_reads_no_source_body() {
    // The built index is kept with each source's stat signature; a restart over an estate that did not move reads none
    // of them and answers the same.
    let estate = Estate::new("still");
    let _settled = Estate::settle();
    let first = estate.index();
    first.refresh();
    assert!(first.source_reads() >= 3, "the first build read {} source bodies", first.source_reads());
    let answers = every_hit(&first, estate.git);
    assert!(answers.iter().all(|h| !h.is_empty()), "the first build answered {answers:?}");
    drop(first);

    let again = estate.index();
    again.refresh();
    assert_eq!(again.source_reads(), 0, "a restart over an unchanged estate re-read its source bodies");
    assert_eq!(every_hit(&again, estate.git), answers);
}

#[test]
fn a_restart_replays_only_what_moved_and_never_answers_from_the_old_bytes() {
    let estate = Estate::new("moved");
    let _settled = Estate::settle();
    let first = estate.index();
    first.refresh();
    drop(first);
    // A coarse-clock kernel stamps within one tick; step the test clock past it so each rewrite's mtime differs.
    let _t2 = Estate::settle();
    // In place, same length: only the stat signature (mtime, ctime) says it moved.
    let journal = estate.root.join("home/seat-a/journal/a.md");
    let before = fs::metadata(&journal).unwrap().len();
    fs::write(&journal, "# Alpha\npangolins notes\n").unwrap();
    assert_eq!(fs::metadata(&journal).unwrap().len(), before);
    // Renamed over: a new inode.
    let tmp = estate.root.join("docs/guide.md.tmp");
    fs::write(&tmp, "# Guide\nwombat here\n").unwrap();
    fs::rename(&tmp, estate.root.join("docs/guide.md")).unwrap();
    // Appended, as the chat writer does.
    let mut room = fs::OpenOptions::new().append(true).open(estate.root.join("chat/fleet.jsonl")).unwrap();
    std::io::Write::write_all(&mut room, Estate::row("m2", "okapi trail").as_bytes()).unwrap();
    drop(room);

    let again = estate.index();
    again.refresh();
    assert!(hits(&again, "zebrafish", "journals").is_empty(), "a journal rewritten in place answered its old words");
    assert_eq!(hits(&again, "pangolins", "journals").len(), 1);
    assert!(hits(&again, "quokka", "docs").is_empty(), "a doc renamed over answered its old words");
    assert_eq!(hits(&again, "wombat", "docs").len(), 1);
    assert_eq!(hits(&again, "narwhal", "chat").len(), 1);
    assert_eq!(hits(&again, "okapi", "chat").len(), 1);
    if estate.git {
        assert_eq!(hits(&again, "axolotl", "commits").len(), 1);
    }
    assert_eq!(again.source_reads(), 3, "only the journal, the doc and the room's new rows are read again");
}

#[test]
fn the_keep_is_private_and_no_link_is_read_through() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let estate = Estate::new("private-keep");
    let _settled = Estate::settle();
    let outside = estate.root.join("outside-secret.md");
    fs::write(&outside, "# Secret\nchinchilla outside\n").unwrap();
    symlink(&outside, estate.root.join("home/seat-a/journal/linked.md")).unwrap();
    let first = estate.index();
    first.refresh();
    drop(first);
    let dir = estate.root.join("state/.state/map");
    assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "the keep dir is the owner's alone");
    let kept: Vec<PathBuf> = fs::read_dir(&dir).unwrap().filter_map(Result::ok).map(|e| e.path()).collect();
    assert!(!kept.is_empty(), "a warm build keeps its folds");
    for p in &kept {
        assert_eq!(fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777, 0o600, "{} is private", p.display());
    }
    let again = estate.index();
    again.refresh();
    assert!(hits(&again, "chinchilla", "journals").is_empty(), "a journal behind a link was read through it");
    drop(again);
    // A keep replaced by a link to a real keep elsewhere is no keep: read_keep answers None (a rebuild), never the link.
    let fold = kept[0].file_stem().unwrap().to_string_lossy().into_owned();
    let elsewhere = estate.root.join("elsewhere.sqlite");
    fs::rename(&kept[0], &elsewhere).unwrap();
    symlink(&elsewhere, &kept[0]).unwrap();
    assert!(super::keep::read_keep_for_test(&dir, &fold).is_none(), "a keep behind a link was restored through it");
}

#[test]
fn a_new_index_starts_nothing_and_stop_holds_every_thread() {
    let estate = Estate::new("built-read");
    let index = estate.index();
    assert!(!relock(&index.refresh_state).refreshing, "a new index started a build");
    index.stop();
    assert!(!index.current(false, None));
    assert!(!relock(&index.refresh_state).refreshing, "a stopped index started a refresh");
}

#[test]
fn a_refresh_thread_that_will_not_spawn_leaves_the_next_call_free_to_retry() {
    let estate = Estate::new("spawn-fail");
    let index = estate.index();
    index.fail_next_spawn.store(true, Ordering::Relaxed);
    assert!(!index.current(true, Some(0.2)), "no worker ran, so nothing is built");
    assert!(!relock(&index.refresh_state).refreshing, "a refresh claim no thread owns was held");
    assert!(index.current(true, Some(30.0)), "the next map call retried and built");
}

#[test]
fn a_room_rewritten_in_place_or_a_damaged_keep_is_rebuilt() {
    let estate = Estate::new("rewrite");
    let _settled = Estate::settle();
    let first = estate.index();
    first.refresh();
    drop(first);
    // Step the test clock past the kernel tick so the in-place rewrite's mtime differs.
    let _t2 = Estate::settle();
    // Same size, other words, the last row untouched: no tail proof can vouch for the rows before it.
    let room = estate.root.join("chat/fleet.jsonl");
    let body = format!("{}{}", Estate::row("m1", "dugongs sighting"), Estate::row("m2", "unchanged tail"));
    fs::write(&room, format!("{}{}", Estate::row("m1", "narwhal sighting"), Estate::row("m2", "unchanged tail"))).unwrap();
    let again = estate.index();
    again.refresh();
    drop(again);
    // Step the test clock past the kernel tick so the second in-place rewrite's mtime differs.
    let _t3 = Estate::settle();
    fs::write(&room, &body).unwrap();
    let third = estate.index();
    third.refresh();
    assert!(hits(&third, "narwhal", "chat").is_empty());
    assert_eq!(hits(&third, "dugongs", "chat").len(), 1, "a room rewritten in place kept its old words");
    drop(third);

    // A keep file that is not a database is a rebuild, never a refusal.
    let kept: Vec<PathBuf> = fs::read_dir(estate.root.join("state/.state/map"))
        .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    for p in &kept {
        fs::write(p, b"not a database").unwrap();
    }
    let fourth = estate.index();
    fourth.refresh();
    assert_eq!(hits(&fourth, "dugongs", "chat").len(), 1);
    assert_eq!(hits(&fourth, "zebrafish", "journals").len(), 1);
}


#[test]
fn what_the_keep_read_back_is_not_served_before_its_replay() {
    // Between reading the keep back and replaying what moved, the folds hold the last process's view: regions and
    // trailhead, which read fold state without a built check, say "building" for that window, never the old rows.
    let estate = Estate::new("window");
    let _settled = Estate::settle();
    let first = estate.index();
    first.refresh();
    // An index nobody asked for a while goes whole, and the next ask has it back without reading a source again.
    let reads = first.source_reads();
    first.rest(Duration::from_secs(600));
    assert!(relock(&first.journals.words.inner).conn.is_some(), "an index just asked was let go");
    first.rest(Duration::ZERO);
    assert!(relock(&first.journals.words.inner).conn.is_none() && relock(&first.rooms.state).ids.is_empty());
    assert_eq!((hits(&first, "zebrafish", "journals").len(), hits(&first, "narwhal", "chat").len()), (1, 1));
    assert_eq!(first.source_reads(), reads);
    drop(first);
    let mut room = fs::OpenOptions::new().append(true).open(estate.root.join("chat/fleet.jsonl")).unwrap();
    std::io::Write::write_all(&mut room, Estate::row("m2", "okapi trail").as_bytes()).unwrap();
    drop(room);
    let rooms = |index: &Arc<MapIndex>| {
        let res = index.regions(None);
        let rec = res.sources.iter().find(|r| r.source == "rooms").expect("the rooms record").state.clone();
        let rows = res.regions.iter().find(|r| r.name == "fleet").and_then(|r| r.count);
        (rec, rows)
    };
    let again = estate.index();
    again.keep_load();
    assert_eq!(rooms(&again), (STATE_BUILDING.to_string(), None), "kept rows were served before their replay");
    again.refresh();
    assert_eq!(rooms(&again).1, Some(2));
}

/// (allowing underscores and double hyphens, excluding dm-* lanes) so /map and Home agree on room count.
#[test]
fn finding_11c_map_rooms_matches_chat_slug_and_excludes_dm() {
    let estate = Estate::new("rooms-slug");
    fs::write(estate.root.join("chat/team_sync.jsonl"), Estate::row("r1", "hello underscore")).unwrap();
    fs::write(estate.root.join("chat/a--b.jsonl"), Estate::row("r2", "hello double dash")).unwrap();
    fs::write(estate.root.join("chat/dm-alpha.jsonl"), Estate::row("r3", "private lane")).unwrap();
    let index = estate.index();
    index.refresh();
    let res = index.regions(None);
    let room_names: Vec<&str> = res
        .regions
        .iter()
        .filter(|r| r.source == "rooms")
        .map(|r| r.name.as_str())
        .collect();
    assert!(room_names.contains(&"team_sync"), "underscore room must be indexed: {room_names:?}");
    assert!(room_names.contains(&"a--b"), "double-hyphen room must be indexed: {room_names:?}");
    assert!(!room_names.contains(&"dm-alpha"), "dm-* file must not be counted as a room: {room_names:?}");
}

#[test]
fn commits_cap_truncation_marks_inexact_with_reason_across_restart_and_region() {
    let estate = Estate::new("commits-cap");
    if !estate.git {
        return;
    }
    let _settled = Estate::settle();
    let run_git = |repo: &Path, args: &[&str], ts: Option<i64>| {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(t) = ts {
            let date = format!("{t} +0000");
            cmd.env("GIT_AUTHOR_DATE", &date).env("GIT_COMMITTER_DATE", &date);
        }
        assert!(cmd.status().is_ok_and(|s| s.success()), "git {args:?} failed");
    };

    let (big_repo, small_repo) = (estate.root.join("proj-big"), estate.root.join("proj-small"));
    for repo in [&big_repo, &small_repo] {
        fs::create_dir_all(repo).unwrap();
        run_git(repo, &["init", "-q", "-b", "main"], None);
    }
    let (now, day) = (now_epoch_f64() as i64, 86_400i64);
    let ts_big = [now - 5 * day, now - 4 * day, now - 3 * day, now - 2 * day, now - day];
    for (i, &ts) in ts_big.iter().enumerate() {
        run_git(&big_repo, &["commit", "-q", "--allow-empty", "-m", &format!("feat: capbig{i} marker")], Some(ts));
    }
    run_git(&small_repo, &["commit", "-q", "--allow-empty", "-m", "feat: capsmall0 marker"], Some(now - day));

    let reg = serde_json::json!({
        "version": 1,
        "projects": {
            "bigproj": {"name": "bigproj", "path": big_repo, "kind": "git"},
            "smallproj": {"name": "smallproj", "path": small_repo, "kind": "git"},
        }
    });
    fs::write(estate.root.join("home/_global/registry.json"), reg.to_string()).unwrap();

    let ask = |idx: &Arc<MapIndex>, region: Option<&str>| {
        idx.query("marker", Some(30), Some(&["commits".to_string()]), None, Some(10.0), region)
            .sources
            .into_iter()
            .find(|r| r.source == "commits")
            .expect("commits record")
    };

    // 1. Over cap (5 > 3): bigproj truncated -> count_exact=false with repo, cap, and oldest indexed date.
    let first = estate.index();
    first.commits_cap.store(3, Ordering::Relaxed);
    first.refresh();
    let oldest_3 = format_ymd_utc(ts_big[2]);
    let rec_all = ask(&first, None);
    let reason_all = rec_all.reason.as_deref().unwrap_or("");
    assert!(!rec_all.count_exact && reason_all.contains("bigproj") && reason_all.contains("3") && reason_all.contains(&oldest_3), "{reason_all:?}");
    assert!(!reason_all.contains("smallproj"), "uncapped repo listed: {reason_all:?}");

    // Region filter: uncapped smallproj stays exact; capped bigproj stays inexact.
    let rec_small = ask(&first, Some("project:smallproj"));
    assert!(rec_small.count_exact && rec_small.reason.is_none(), "{:?}", rec_small.reason);
    let rec_big = ask(&first, Some("project:bigproj"));
    assert!(!rec_big.count_exact && rec_big.reason.as_deref().unwrap_or("").contains("bigproj"));
    drop(first);

    // 2. Restart from keep: zero git reads, truncation reason preserved.
    let again = estate.index();
    again.commits_cap.store(3, Ordering::Relaxed);
    again.refresh();
    assert_eq!(again.source_reads(), 0, "unchanged restart must replay from keep");
    let rec_restart = ask(&again, Some("project:bigproj"));
    let reason_restart = rec_restart.reason.as_deref().unwrap_or("");
    assert!(!rec_restart.count_exact && reason_restart.contains("bigproj") && reason_restart.contains(&oldest_3), "{reason_restart:?}");
    drop(again);

    // 3. Exact fit (5 == 5) is exact; incremental grow (+1 -> 6 > 5) flips to truncated.
    let exact_idx = estate.index();
    exact_idx.commits_cap.store(5, Ordering::Relaxed);
    exact_idx.refresh();
    let rec_fit = ask(&exact_idx, Some("project:bigproj"));
    assert!(rec_fit.count_exact && rec_fit.reason.is_none(), "exact fit: {:?}", rec_fit.reason);
    run_git(&big_repo, &["commit", "-q", "--allow-empty", "-m", "feat: capbig5 grow marker"], Some(now - 3600));
    exact_idx.refresh();
    let oldest_5 = format_ymd_utc(ts_big[1]);
    let rec_grown = ask(&exact_idx, Some("project:bigproj"));
    let reason_grown = rec_grown.reason.as_deref().unwrap_or("");
    assert!(!rec_grown.count_exact && reason_grown.contains("bigproj") && reason_grown.contains("5") && reason_grown.contains(&oldest_5), "{reason_grown:?}");
}
