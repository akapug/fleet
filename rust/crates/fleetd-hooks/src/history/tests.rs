//! The path a note takes: a helper's first tool result asks a stand-in `cv`, the next one carries what it found.
use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::*;

struct Host {
    root: PathBuf,
    global: PathBuf,
    settings: BTreeMap<String, Value>,
    history: History,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const REPORT: &str = "I read the lane first and wrote down what each of the 477 episodes showed.\n\n\
    - The keeper blamed the newest land and reverted a good change, because the red was already on main.\n\
    - Cured at 884208e473 and landed: a red on main keeps its first culprit.\n\
    - The invoice printer was not looked at.\n\n\
    PARKED: see the lane for the evidence and the replay.";

fn session(at: &str, brief: &str, answer: &str) -> String {
    let user = json!({"type": "user", "timestamp": at, "message": {"content": brief}});
    let end = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": answer}]}});
    let cut = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "[Request interrupted by user]"}]}});
    format!("{user}\n{end}\n{cut}\n")
}

/// Three older helper sessions and a seat's own talk, all of which the stand-in `cv` answers to every question.
fn host(label: &str) -> Host {
    let root = std::env::temp_dir().join(format!("start-history-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let global = root.join("home/_global");
    let old = root.join("home/seats-home/projects/p/parent/subagents");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(&global).unwrap();
    let src = root.join("src");
    let projects = json!({"projects": {"shop": {"path": src.join("shop")}, "bank": {"path": src.join("bank")}}});
    fs::write(global.join("registry.json"), projects.to_string()).unwrap();
    let blame = "CLASS: a recurrent red attributed to the newest unrelated change. CURE: the keeper keeps the first culprit of a red on main and proposes no revert of a good change.";
    let olds = [
        ("agent-aaaaaaaa01", "shop-wt/seats/rival", blame, true),
        ("agent-bbbbbbbb02", "bank", blame, true),
        ("agent-cccccccc03", "shop", "CLASS: the invoice footer prints a wrong currency sign. CURE: the footer reads the customer's locale.", true),
        ("dddddddd04", "shop", blame, false),
    ];
    let hits: Vec<Value> = olds.iter().map(|(id, cwd, brief, helper)| {
        fs::write(old.join(format!("{id}.jsonl")), session("2026-11-16T10:00:00Z", brief, REPORT)).unwrap();
        let agent = helper.then(|| id.trim_start_matches("agent-"));
        json!({"id": id, "cwd": src.join(cwd), "title": brief, "snippet": brief, "created_at": "2026-11-16T10:00:00Z", "agent_id": agent, "parent_id": "parent"})
    }).collect();
    fs::write(root.join("hits.json"), json!({"hits": hits}).to_string()).unwrap();
    let cv = root.join("cv");
    fs::write(&cv, format!("#!/bin/sh\ncat {}\n", root.join("hits.json").display())).unwrap();
    fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
    let settings = BTreeMap::from([
        ("sessions.cv_exe".to_owned(), json!(cv)),
        ("door.hook_homes".to_owned(), json!(["{fleet_home}/seats-home"])),
    ]);
    Host { global, root, settings, history: History::default() }
}

impl Host {
    fn call(&self, agent: Option<&str>, command: &str) -> Option<String> {
        self.call_in(&self.root.join("src/shop"), agent, command)
    }

    fn call_in(&self, cwd: &std::path::Path, agent: Option<&str>, command: &str) -> Option<String> {
        let mut payload = json!({"session_id": "now", "transcript_path": self.root.join("now.jsonl"), "cwd": cwd,
            "agent_type": "builder", "tool_name": "Bash", "tool_input": {"command": command}});
        if let Some(agent) = agent {
            payload["agent_id"] = json!(agent);
        }
        let note = self.history.note(&self.global, &self.settings, payload.as_object().unwrap(), || Some("lead".into()));
        let running = std::mem::take(&mut *hold(&self.history.threads));
        running.into_iter().for_each(|t| t.join().unwrap());
        note
    }

    fn start(&self, agent: &str, brief: &str) {
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().to_string();
        let dir = self.root.join("now/subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("agent-{agent}.jsonl")), session(&now, brief, "")).unwrap();
    }

    fn events(&self) -> Vec<String> {
        let raw = fs::read_to_string(self.global.join(LEDGER)).unwrap_or_default();
        raw.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].as_str().unwrap().to_owned()).collect()
    }
}

#[test]
fn a_helper_is_told_what_became_of_the_same_work_in_its_own_project() {
    let mut host = host("start");
    host.start("new1", "take out a guilty change after a red on main");
    assert_eq!(host.call(Some("new1"), "ls"), None, "the first call never waits for the search");
    let note = host.call(Some("new1"), "ls").expect("the next call carries the note");
    assert!(note.chars().count() < 900, "{note}");
    assert!(note.contains("rival had work like this on 11-16") && note.ends_with("cv show agent-aaaaaaaa --last 3"), "{note}");
    assert!(note.contains("- The keeper blamed the newest land") && note.contains("- Cured at 884208e473"), "what it found: {note}");
    assert!(!note.contains("477") && !note.contains("invoice") && !note.contains("PARKED"), "and nothing beside it: {note}");
    for other in ["bbbbbbbb", "cccccccc", "dddddddd"] {
        assert!(!note.contains(other), "another project, other work and a seat's own talk stay untold: {note}");
    }
    assert_eq!(host.call(Some("new1"), "git show 884208e473"), None, "told once; acting on the finding is a use");
    host.history = History::default();
    assert_eq!((host.call(Some("new1"), "ls"), host.call(Some("new1"), "ls")), (None, None), "nor again by the next release");
    assert_eq!(host.events(), ["found", "told", "used"]);
}

#[test]
fn a_seat_question_is_told_on_its_own_moment_row() {
    let host = host("seat-moments");
    let payload = json!({"session_id": "own-question", "prompt": "did we not already do this? the keeper blamed the newest land and reverted a good change, and the red was already on main",
        "cwd": host.root.join("src/shop"), "tool_name": "Bash", "tool_input": {"command": "ls"}});
    host.history.seat_moment(&host.global, &host.settings, payload.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into()));
    let running = std::mem::take(&mut *hold(&host.history.threads));
    running.into_iter().for_each(|t| t.join().unwrap());
    let note = host.history.note(&host.global, &host.settings, payload.as_object().unwrap(), || Some("fleet-test".into()));
    let note = note.expect("the seat's next call carries what the search found");
    assert!(note.contains("had work like this on 11-16"), "{note}");
    let rows = fs::read_to_string(host.global.join(LEDGER)).unwrap();
    let told: Vec<&str> = rows.lines().filter(|l| l.contains("\"told\"")).collect();
    assert_eq!(told.len(), 1, "one told row: {rows}");
    assert!(told[0].contains("\"moment\":\"question\""), "the told row names the moment it was asked at: {}", told[0]);
    // A second moment of the same session asks nothing: one session is asked once.
    host.history.seat_moment(&host.global, &host.settings, payload.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into()));
    let rows = fs::read_to_string(host.global.join(LEDGER)).unwrap();
    let asked = rows.lines().filter(|l| l.contains("\"moment\":\"question\"") && !l.contains("\"told\"")).count();
    assert_eq!(asked, 1, "asked once per session: {rows}");
}

#[test]
fn a_search_that_late_is_still_told_at_the_next_prompt() {
    let host = host("seat-late");
    let asked = json!({"session_id": "own-late", "prompt": "did we not already do this? the keeper blamed the newest land and reverted a good change",
        "cwd": host.root.join("src/shop"), "tool_name": "Bash", "tool_input": {"command": "ls"}});
    host.history.seat_moment(&host.global, &host.settings, asked.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into()));
    // The seat's last tool result came before the search finished, so `note` had nothing to carry.
    let running = std::mem::take(&mut *hold(&host.history.threads));
    running.into_iter().for_each(|t| t.join().unwrap());
    assert_eq!(host.events(), ["found"], "the finding is here and nobody was told of it: {:?}", host.events());
    // The seat's next prompt is quiet, and asks nothing: it still hears what the search found.
    let quiet = json!({"session_id": "own-late", "prompt": "land the change and report what landed",
        "cwd": host.root.join("src/shop"), "tool_name": "Bash", "tool_input": {"command": "git status"}});
    let carried = host.history.seat_moment(&host.global, &host.settings, quiet.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into()));
    let carried = carried.expect("the seat's next prompt carries what the search found after its last call");
    assert!(carried.contains("had work like this on 11-16"), "{carried}");
    assert_eq!(host.events(), ["found", "told"], "the carried finding is said at the next prompt: {:?}", host.events());
    assert_eq!(host.history.seat_moment(&host.global, &host.settings, quiet.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into())), None, "said once");
    // And a day on, it is dropped rather than carried forever.
    let who = seat_own("own-late");
    hold(&host.history.callers).get_mut(&who).unwrap().ready = Some(Found { note: "stale".into(), ids: vec![], handles: vec![], at: Instant::now() - std::time::Duration::from_secs((CARRY_MAX_S + 1.0) as u64) });
    assert_eq!(host.history.seat_moment(&host.global, &host.settings, quiet.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into())), None, "dropped after a day");
    assert_eq!(host.events(), ["found", "told"], "nothing more is said: {:?}", host.events());
}

#[test]
fn a_seat_filing_a_new_row_asks_too() {
    let host = host("seat-row");
    let payload = json!({"session_id": "own-row", "cwd": host.root.join("src/shop"), "tool_name": "Bash",
        "tool_input": {"command": "fab task add the invoice printer prints a wrong currency sign"}});
    host.history.seat_moment(&host.global, &host.settings, payload.as_object().unwrap(), crate::Event::PreToolUse, Some("fleet-test".into()));
    let running = std::mem::take(&mut *hold(&host.history.threads));
    running.into_iter().for_each(|t| t.join().unwrap());
    let rows = fs::read_to_string(host.global.join(LEDGER)).unwrap_or_default();
    assert!(rows.contains("\"moment\":\"row\""), "the row moment asked: {rows}");
    assert!(rows.contains("invoice"), "the words searched are named: {rows}");
}

#[test]
fn quiet_talk_and_a_helper_ask_nothing() {
    let host = host("seat-quiet");
    let plain = json!({"session_id": "own-quiet", "prompt": "land the change and report what landed",
        "cwd": host.root.join("src/shop"), "tool_name": "Bash", "tool_input": {"command": "git status"}});
    host.history.seat_moment(&host.global, &host.settings, plain.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into()));
    let helper = json!({"session_id": "own-session", "agent_id": "agent-new1", "prompt": "did we not build this already?",
        "cwd": host.root.join("src/shop"), "tool_name": "Bash", "tool_input": {"command": "ls"}});
    host.history.seat_moment(&host.global, &host.settings, helper.as_object().unwrap(), crate::Event::UserPromptSubmit, Some("fleet-test".into()));
    let running = std::mem::take(&mut *hold(&host.history.threads));
    running.into_iter().for_each(|t| t.join().unwrap());
    assert!(host.events().is_empty(), "quiet when nothing is asked, and a helper is no seat: {:?}", host.events());
}

#[test]
fn work_nobody_did_before_adds_nothing_but_a_row() {
    let host = host("nothing");
    host.start("new2", "CLASS: the kitchen timer rings twice. CURE: debounce the buzzer relay.");
    assert_eq!((host.call(Some("new2"), "ls"), host.call(Some("new2"), "ls")), (None, None));
    assert_eq!(host.events(), ["cv gave nothing"]);
    let row = fs::read_to_string(host.global.join(LEDGER)).unwrap();
    assert!(row.contains("buzzer"), "the row names the words searched: {row}");
}

#[test]
fn a_start_above_the_projects_asks_too() {
    let host = host("above");
    let above = host.root.join("src");
    fs::create_dir_all(host.root.join("src/shop/lib/keeper")).unwrap();
    host.start("new3", "CLASS: the newest change is blamed for a red on main. CURE: keep the first culprit.\nLAYER: land | changes: lib/keeper");
    assert_eq!(host.call_in(&above, Some("new3"), "ls"), None);
    assert!(host.call_in(&above, Some("new3"), "ls").is_some(), "the changes: line names the project: {:?}", host.events());
    let off = BTreeMap::from([("assistant.start_history".to_owned(), json!(false))]);
    let mut host = self::host("off");
    host.settings = off;
    host.start("new4", "CLASS: the newest change is blamed for a red on main. CURE: keep the first culprit.");
    host.call(Some("new4"), "ls");
    assert!(host.events().is_empty());
}

#[test]
fn start_history_ends_caches_settled_transcripts_and_invalidates_on_change() {
    let host = host("ends-cache");
    // Build a > 1.2 MiB plain transcript so uncached head + tail reads > 512 KiB per call.
    let path = host.root.join("agent-cachetest01.jsonl");
    let user = json!({"type": "user", "timestamp": "2026-11-16T10:00:00Z", "message": {"content": "CLASS: cached ends test brief. CURE: avoid rereading immutable helper transcripts."}});
    let filler = format!("{}\n", json!({"type": "progress", "payload": "x".repeat(4000)}));
    let end1 = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": REPORT}]}});
    let mut body = format!("{user}\n");
    for _ in 0..320 {
        body.push_str(&filler);
    }
    body.push_str(&format!("{end1}\n"));
    fs::write(&path, &body).unwrap();

    // Advance test clock past the 2s racy window so FileStamp::settled() allows caching.
    let _settled1 = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));

    let first = search::ends(&path).expect("cold ends read must succeed");
    assert!(first.0.contains("cached ends test brief"), "brief: {}", first.0);
    assert!(first.1.contains("884208e473"), "answer: {}", first.1);

    let mark = fleetd_infra::proc::thread_read_mark();
    for _ in 0..20 {
        let warm = search::ends(&path).expect("warm ends read must succeed");
        assert_eq!(warm, first);
    }
    let warm_rchar = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
    assert!(
        warm_rchar < 64 * 1024,
        "20 warm search::ends calls over >1.2 MiB settled transcript must read < 64 KiB, got {warm_rchar} B"
    );

    // Modify the file (append a newer >= REPORT_CHARS assistant report) -> stamp changes -> cache must invalidate immediately.
    let report2 = "Updated final report after rerun across every lane and fixture: Cured at deadbeef99 and verified across all 477 episodes without regressions in the invoice printer, with every boundary check and cache invalidation path passing cleanly.";
    let end2 = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": report2}]}});
    body.push_str(&format!("{end2}\n"));
    fs::write(&path, &body).unwrap();
    let updated = search::ends(&path).expect("post-change ends read must succeed");
    assert!(updated.1.contains("deadbeef99"), "cache must invalidate on file change: {}", updated.1);

    // Heap census must register the cache.
    let reg = fleetd_infra::heap::registered();
    assert!(
        reg.iter().any(|r| r.owner == "hooks.start_history.ends"),
        "start-history ends cache must be registered in fleetd_infra::heap"
    );
}

/// Build a valid RFC 8878 zstd frame with `head`, `pad_blocks` x 64 KiB RLE newline blocks, and `tail`.
/// Compressed size is < 1 KiB while decompressed size is ~`pad_blocks * 64 KiB`.
fn build_rle_zst_frame(head: &[u8], pad_blocks: usize, tail: &[u8]) -> Vec<u8> {
    let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x50];
    let push_raw = |out: &mut Vec<u8>, data: &[u8], last: bool| {
        let h = ((data.len() as u32) << 3) | u32::from(last);
        out.extend_from_slice(&h.to_le_bytes()[..3]);
        out.extend_from_slice(data);
    };
    push_raw(&mut out, head, false);
    for _ in 0..pad_blocks {
        let h = (65536u32 << 3) | (1u32 << 1);
        out.extend_from_slice(&h.to_le_bytes()[..3]);
        out.push(b'\n');
    }
    push_raw(&mut out, tail, true);
    out
}

#[test]
fn start_history_ends_streams_zst_in_process_without_pipe_amplification() {
    let host = host("ends-zst-stream");
    let path = host.root.join("agent-zststream01.jsonl.zst");
    let user = format!(
        "{}\n",
        json!({"type": "user", "timestamp": "2026-11-16T10:00:00Z", "message": {"content": "CLASS: zst stream brief. CURE: decode compressed transcripts in process without pipe amplification."}})
    );
    let end = format!(
        "{}\n",
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": REPORT}]}})
    );
    let compressed = build_rle_zst_frame(user.as_bytes(), 64, end.as_bytes());
    assert!(compressed.len() < 2048, "fixture must be tiny compressed: {}", compressed.len());
    fs::write(&path, &compressed).unwrap();

    let mark = fleetd_infra::proc::thread_read_mark();
    let got = search::ends(&path).expect("cold .jsonl.zst ends read must succeed");
    let cold_rchar = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
    assert!(got.0.contains("zst stream brief"), "brief: {}", got.0);
    assert!(got.1.contains("884208e473"), "answer: {}", got.1);
    assert!(
        cold_rchar < 256 * 1024,
        "cold search::ends over 4 MiB uncompressed / <2 KiB compressed .jsonl.zst must not read uncompressed bytes through a pipe (got {cold_rchar} B)"
    );
}

/// rules/spawn_lastgood.ts adds lines to a brief under fleet's own mark. A reader of "the brief your caller gave" stops at
/// the mark, so those lines are never taken for the caller's words.
#[test]
fn the_lines_fleet_added_are_not_the_callers_brief() {
    let rule = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../rules/spawn_lastgood.ts"));
    let mark = "[fleet wrote the lines below, not your caller]";
    assert!(rule.contains(&format!("const MARK = \"{mark}\";")), "the rule writes the mark the reader cuts at");
    let path = std::env::temp_dir().join(format!("start-history-mark-{}.jsonl", std::process::id()));
    fs::write(&path, session("2026-11-16T10:00:00Z", &format!("CURE: the footer.\n\n{mark}\nrules/a.ts: 0123abcd fix"), "done")).unwrap();
    let payload = json!({"agent_id": "a1", "agent_transcript_path": path.to_str().unwrap()});
    let told = super::told_again(payload.as_object().unwrap(), 6_000, 12_000);
    let again = [told.lead, told.brief].into_iter().flatten().collect::<Vec<_>>().join("\n");
    let _ = fs::remove_file(&path);
    assert!(again.ends_with("\nCURE: the footer."), "{again}");
}

// danger: lost-data: lead_words ignoring its own headers overruns compaction.helper_lead_chars and crowds out standing rules on SessionStart
#[test]
fn lead_words_stays_within_budget_including_headers() {
    let path = std::env::temp_dir().join(format!("start-history-lead-cap-{}.jsonl", std::process::id()));
    let mut lines = Vec::new();
    for i in 1..=50 {
        lines.push(json!({
            "type": "user",
            "timestamp": format!("2026-12-25T01:{:02}:00Z", i % 60),
            "origin": {"kind": "coordinator"},
            "message": {"role": "user", "content": format!("lead msg {i:02}: {}", "keep tests green ".repeat(10))},
        }).to_string());
    }
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let got = super::lead_words(&path, 6_000).expect("lead_words");
    let _ = fs::remove_file(&path);
    assert!(got.chars().count() <= 6_000, "lead_words exceeded 6,000 chars: {}", got.chars().count());
    assert!(got.contains("lead msg 50:"), "newest message must be kept: {got}");
    assert!(got.contains("are left out here:"), "omitted older messages must be noted: {got}");
}

/// danger: stuck: answered() reading the entire start-history.jsonl on every helper spawn burns front read I/O
#[test]
fn answered_uses_incremental_cache_without_rereading_ledger() {
    let host = host("answered-cache");
    let ledger = host.global.join(LEDGER);
    fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    let pad = "p".repeat(1000);
    let mut text = String::new();
    for i in 0..120 {
        text.push_str(&json!({"event": "told", "who": format!("helper-{i}"), "pad": pad}).to_string());
        text.push('\n');
    }
    fs::write(&ledger, &text).unwrap();

    let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
    assert!(answered(&host.global, "helper-50"));
    assert!(!answered(&host.global, "helper-new"));

    let mark = fleetd_infra::proc::thread_read_mark();
    for _ in 0..20 {
        assert!(answered(&host.global, "helper-50"));
        assert!(!answered(&host.global, "helper-new"));
    }
    let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
    assert!(delta < 4096, "20 warm answered() calls on settled 128 KiB ledger must hit cache (< 4 KiB), read {delta} B");

    // Appending a new told row must be observed incrementally without re-reading the prefix.
    use std::io::Write;
    let mut f = fs::OpenOptions::new().append(true).open(&ledger).unwrap();
    writeln!(f, "{}", json!({"event": "told", "who": "helper-new"})).unwrap();
    drop(f);
    let mark2 = fleetd_infra::proc::thread_read_mark();
    assert!(answered(&host.global, "helper-new"));
    let append_delta = fleetd_infra::proc::thread_read_delta(mark2).expect("/proc/thread-self/io rchar");
    assert!(append_delta < 16 * 1024, "append scan must read only tail delta (< 16 KiB), read {append_delta} B");
}

/// danger: stuck: start-history reads 512 KiB tails (or decompresses full .zst archives) for every cv hit before scoring the head brief, burning 13.5 MB/call
#[test]
fn start_history_skips_tail_reads_for_nonmatching_candidates() {
    let host = host("lazy-tail");
    let sub = host.root.join("home/seats-home/projects/p/parent/subagents");
    let src = host.root.join("src");
    let filler = format!("{}\n", json!({"type": "progress", "payload": "z".repeat(4000)}));
    let mut big_pad = String::with_capacity(900_000);
    for _ in 0..220 {
        big_pad.push_str(&filler);
    }
    let blame = "CLASS: a recurrent red attributed to the newest unrelated change. CURE: the keeper keeps the first culprit of a red on main and proposes no revert of a good change.";
    let end_row = format!("{}\n", json!({"type": "assistant", "message": {"content": [{"type": "text", "text": REPORT}]}}));
    let mut hits = Vec::new();
    for i in 0..10 {
        let id = format!("agent-unrel{i:04}");
        let brief = format!("CLASS: invoice tax rounding currency locale decimal {i}. CURE: update billing table.");
        let user = format!("{}\n", json!({"type": "user", "timestamp": "2026-11-16T10:00:00Z", "message": {"content": brief}}));
        fs::write(sub.join(format!("{id}.jsonl")), format!("{user}{big_pad}{end_row}")).unwrap();
        hits.push(json!({"id": id, "cwd": src.join("shop"), "title": brief, "snippet": brief, "created_at": "2026-11-16T10:00:00Z", "agent_id": format!("unrel{i:04}"), "parent_id": "parent"}));
    }
    let mid = "agent-match0001";
    let muser = format!("{}\n", json!({"type": "user", "timestamp": "2026-11-16T10:00:00Z", "message": {"content": blame}}));
    fs::write(sub.join(format!("{mid}.jsonl")), format!("{muser}{big_pad}{end_row}")).unwrap();
    hits.push(json!({"id": mid, "cwd": src.join("shop"), "title": blame, "snippet": blame, "created_at": "2026-11-16T10:00:00Z", "agent_id": "match0001", "parent_id": "parent"}));
    fs::write(host.root.join("hits.json"), json!({"hits": hits}).to_string()).unwrap();

    let place = search::Place::new(&host.global, |k| host.settings.get(k).or_else(|| crate::facts::catalog_default(k)));
    let ask = search::Ask::brief(blame, src.join("shop").to_string_lossy().into_owned());
    let mark = fleetd_infra::proc::thread_read_mark();
    let got = search::run(&place, "new9", &ask);
    let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
    assert_eq!(got.sessions.len(), 1, "expected only the matching session: {:?}", got.sessions.iter().map(|s| &s.id).collect::<Vec<_>>());
    assert_eq!(got.sessions[0].id, mid);
    assert!(got.sessions[0].found.iter().any(|l| l.contains("884208e473")));
    assert!(delta < 512 * 1024, "start-history must skip tail reads on 10 non-matching 900 KiB candidates and read progressive tail on match (< 512 KiB, got {delta} B)");

    // Parity: a match whose report lies 200 KiB before EOF (outside the 64 KiB initial tail window) must still be found.
    let deep = host.root.join("agent-deep0001.jsonl");
    let mut deep_pad = String::with_capacity(220_000);
    for _ in 0..55 {
        deep_pad.push_str(&filler);
    }
    fs::write(&deep, format!("{muser}{end_row}{deep_pad}")).unwrap();
    let (_, ended) = search::ends(&deep).expect("deep tail must still find report inside 512 KiB");
    assert!(ended.contains("884208e473"), "deep tail missed report: {ended}");
}

/// danger: lost-data: past MAX_CALLERS, the inverted retain drops undelivered findings and keeps idle callers forever
#[test]
fn callers_eviction_keeps_ready_findings_and_drops_idle_callers() {
    let host = host("evict");
    {
        let mut callers = hold(&host.history.callers);
        for i in 0..MAX_CALLERS {
            callers.insert(format!("idle-{i}"), Caller { begun: true, ..Caller::default() });
        }
        callers.insert(
            "waiting".into(),
            Caller {
                begun: true,
                ready: Some(Found { note: "prior finding".into(), ids: vec!["agent-1".into()], handles: vec![], at: Instant::now() }),
                ..Caller::default()
            },
        );
    }
    assert_eq!(host.call(Some("waiting"), "ls").as_deref(), Some("prior finding"));
    assert!(hold(&host.history.callers).len() < MAX_CALLERS, "idle callers must be evicted once MAX_CALLERS is reached");
}
