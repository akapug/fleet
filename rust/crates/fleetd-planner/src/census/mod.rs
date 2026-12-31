
#[cfg(test)]
mod main_tests;
#[cfg(test)]
mod more_tests;
#[cfg(test)]
mod main_hardening_tests;
#[cfg(test)]
mod more_hardening_tests;

pub(super) use crate::{machinewait, settings::Settings};
pub(super) use fleetd_infra::filecache::FileStamp;
pub(super) use fleetd_seats::{
    agyledger::{self, ident},
    atrest::HelperVerdict,
    followers::{
        background_starts, is_shell_id, lookup_parent_stop, open_bg_shells_cached, read_at, task_ids, BgStartLookup, OpenBgLookup,
        ShellStarts, StopLookup, StopSince,
    },
    helperdoor::{paused_for_own_work_at, Runs, StopSettings},
};
pub(super) use serde_json::{json, Map, Value};
pub(super) use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
pub(super) use std::fs;
pub(super) use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
pub(super) use std::os::unix::fs::MetadataExt;
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::sync::{Arc, Mutex, OnceLock};
pub(super) use std::time::{Instant, SystemTime, UNIX_EPOCH};


/// The agy conversation transcript `path` names: duty 8's one spelling rule, which the hook adapters read too.
pub use fleetd_tasks::lane_census::agy_transcript_of;

pub use crate::census_readers::rest_reader;
pub use crate::census_readers::helpers_of;
pub use crate::census_readers::devin_reader;
pub(super) use crate::census_readers::offer_budget;
pub(crate) use crate::census_readers::devin_live;
pub(crate) use crate::census_readers::pi_count;
pub(crate) use crate::census_readers::pi_live;
pub use crate::census_readers::helper_door_reader;
pub use crate::census_readers::helper_census;
pub use crate::census_readers::helper_census_with_carried;
pub use crate::census_readers::background_censuses;

pub use crate::census_knobs::LiveSplit;
pub(super) use crate::census_knobs::REPORTED_MAX;
pub(super) use crate::census_knobs::OWNER_HOPS;
pub(super) use crate::census_knobs::ARGV_STARTS;
pub(super) use crate::census_knobs::TREE_MAX;
pub(super) use crate::census_knobs::CMD_SHOWN;
pub(super) use crate::census_knobs::BOUNDED_TOOLS;
#[cfg(test)]
pub(super) use crate::census_knobs::PROMPT_WORDS;
pub(super) use crate::census_knobs::PROMPT_WORDS_TEST;
pub use crate::census_knobs::Knobs;
pub(super) use crate::census_knobs::OWN_BUDGET_S;
pub(crate) use crate::census_knobs::with_count_budget;
pub use crate::census_knobs::HOURLY_COUNT_BUDGET_S;
#[cfg(test)]
pub(super) use crate::census_knobs::SHELL_MEMO_MAX;
pub(super) use crate::census_knobs::NOTE;
pub(super) use crate::census_knobs::META_SLACK_S;
pub(super) use crate::census_knobs::YOUNG_S;
pub(super) use crate::census_knobs::OWNER_SLACK_S;
pub(super) use crate::census_knobs::PARENT_WINDOW;
pub(super) use crate::census_knobs::MEMO_MAX;
pub(super) use crate::census_knobs::SETTLED_MAX;
pub(super) use crate::census_knobs::FIRST_TS_PROBE_BYTES;

pub(super) use crate::census_state::first_head_ts;
pub(super) use crate::census_state::file_stamp;
pub(super) use crate::census_state::HarnessEntry;
pub(super) use crate::census_state::RESUME_INDEX_MIN_TTL_S;
pub(super) use crate::census_state::RESUME_CMDLINE_PROBE_BYTES;
pub(super) use crate::census_state::RESUME_CMDLINE_MAX_BYTES;
pub(super) use crate::census_state::ResumeProc;
pub(super) use crate::census_state::ResumeIndex;
pub(super) use crate::census_state::HarnessCache;
pub(super) use crate::census_state::TailMemo;
pub use crate::census_state::Census;
pub(super) use crate::census_state::Unread;
pub(super) use crate::census_state::keep;
pub(super) use crate::census_state::keep_within;
pub(super) use crate::census_state::mtime;
pub(super) use crate::census_state::budget_deadline;
pub(super) use crate::census_state::shared_sig;
pub(super) use crate::census_state::parent_transcript;
pub(super) use crate::census_state::shared_walk_get;
pub(super) use crate::census_state::shared_walk_keep;
#[cfg(test)]
pub(super) use crate::census_state::SHARED_WALK_WALKS;


pub(super) use crate::census_tail::set;
pub(super) use crate::census_tail::reserve_takes;
pub(super) use crate::census_tail::unread_words;
pub(super) use crate::census_tail::unread_half;
pub(super) use crate::census_tail::with_ext;
pub use crate::census_tail::session_dir;
pub(super) use crate::census_tail::unread_harness;
pub(super) use crate::census_tail::open_regular;
#[cfg(test)]
pub(super) use crate::census_tail::planner_tail_cache;
pub(super) use crate::census_tail::evict_planner_tail;
pub(super) use crate::census_tail::lookup_settled_walk;
pub(super) use crate::census_tail::record_settled_walk;
pub(super) use crate::census_tail::tail;

pub(super) use crate::census_transcripts::Walk;
pub(super) use crate::census_transcripts::shown;
#[cfg(test)]
pub(super) use crate::census_transcripts::asked_in;
#[cfg(test)]
pub(super) use crate::census_transcripts::spelled_s;
pub(super) use crate::census_transcripts::asked_told;
pub(super) use crate::census_transcripts::tail_walk;
pub(super) use crate::census_transcripts::label_of;
pub(super) use crate::census_transcripts::helper_group;
pub(super) use crate::census_transcripts::FINISHED_META_MAX_BYTES;
pub(super) use crate::census_transcripts::finished_meta_path;
pub(super) use crate::census_transcripts::finished_record;
pub(super) use crate::census_transcripts::harness_started;
pub(super) use crate::census_transcripts::live_harnesses;
pub(super) use crate::census_transcripts::registry_harnesses_with_ticks;
pub(super) use crate::census_transcripts::current_effective_uid;
pub(super) use crate::census_transcripts::scan_resume_index_with_prev;
pub(super) use crate::census_transcripts::btime_of;
pub(super) use crate::census_transcripts::same_home;
pub(super) use crate::census_transcripts::descends;
pub(super) use crate::census_transcripts::stat_field;
pub(super) use crate::census_transcripts::transcript_folders;
pub(super) use crate::census_transcripts::transcripts;
pub(super) use crate::census_transcripts::every_transcript;
#[cfg(test)]
pub(super) use crate::census_transcripts::harnesses_from_resume_with_uid;

pub use crate::census_shells::Shell;
pub(super) use crate::census_shells::Holders;
pub(super) use crate::census_shells::shared_holders;
#[cfg(test)]
pub(super) use crate::census_shells::Pass;
#[cfg(test)]
pub(super) use crate::census_shells::held_shell_snapshot;
pub(super) use crate::census_shells::task_output;
pub(crate) use crate::census_shells::clock_ticks;
#[cfg(test)]
pub(super) use crate::census_shells::cmdline;
pub(super) use crate::census_shells::waits_for_another;
pub(super) use crate::census_shells::with_children;
pub(super) use crate::census_shells::command_of;

pub(crate) use crate::census_agy::normpath;
pub(crate) use crate::census_agy::is_agy_transcript;
pub(super) use crate::census_agy::Layout;
pub(super) use crate::census_agy::layout;
pub(crate) use crate::census_agy::agy_conversation_id;
pub(super) use crate::census_agy::up;
pub(super) use crate::census_agy::agy_transcript;
pub use crate::census_agy::agy_has_child;
pub(super) use crate::census_agy::read_head;
pub(crate) use crate::census_agy::caller_parent;
pub(crate) use crate::census_agy::agy_parent_transcript;
#[cfg(test)]
pub(super) use crate::census_agy::agy_is_running;
pub use crate::census_agy::agy_session;



#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn knobs() -> Knobs {
        Knobs::of(&Settings::empty())
    }

    #[test]
    fn cached_harness_started_verifies_live_pid_without_rewalking_proc_and_invalidates_on_exit() {
        let root = std::env::temp_dir().join(format!("fleet-harness-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let sess = home.join("projects/p/sid-live");
        let proc = root.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(proc.join("42")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let stat_line = |ticks: u64| {
            let mut s = "42 (claude) S".to_owned();
            for i in 1..=20 {
                s.push(' ');
                if i == 19 {
                    s.push_str(&ticks.to_string());
                } else {
                    s.push('0');
                }
            }
            s
        };
        fs::write(proc.join("42/cmdline"), b"claude\0--resume\0sid-live\0").unwrap();
        fs::write(proc.join("42/environ"), format!("CLAUDE_CONFIG_DIR={}\0", home.display())).unwrap();
        fs::write(proc.join("42/stat"), stat_line(100)).unwrap();

        let mut k = knobs();
        k.shell_snapshot_s = 60.0;
        let mut c = Census::default();
        // Cold lookup finds pid 42 via /proc resume fallback (1 walk).
        assert_eq!(c.cached_harness_started(&sess, &proc, &k), Some(1700000001.0));
        assert_eq!(c.harness_walks, 1);
        // Repeated lookups within shell_snapshot_s perform 0 extra walks.
        for _ in 0..10 {
            assert_eq!(c.cached_harness_started(&sess, &proc, &k), Some(1700000001.0));
        }
        assert_eq!(c.harness_walks, 1);

        // Even past shell_snapshot_s, a still-live PID verifies via /proc/42/stat without re-walking /proc!
        k.shell_snapshot_s = 0.0001;
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(c.cached_harness_started(&sess, &proc, &k), Some(1700000001.0));
        assert_eq!(c.harness_walks, 1, "still-live PID must verify via stat without re-walking /proc");

        // When pid 42 exits (or its procStart ticks change on PID reuse), cache invalidates immediately.
        fs::remove_dir_all(proc.join("42")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(c.cached_harness_started(&sess, &proc, &k), None);
        assert_eq!(c.harness_walks, 2, "dead PID must trigger a fresh lookup");

        // Rollback: shell_snapshot_s == 0.0 always walks fresh.
        k.shell_snapshot_s = 0.0;
        let _ = c.cached_harness_started(&sess, &proc, &k);
        let _ = c.cached_harness_started(&sess, &proc, &k);
        assert_eq!(c.harness_walks, 4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_index_filters_uid_caches_empty_results_and_shares_single_proc_scan() {
        let root = std::env::temp_dir().join(format!("fleet-resume-index-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let sess_a = home.join("projects/p/sid-missing-a");
        let sess_b = home.join("projects/p/sid-missing-b");
        let sess_live = home.join("projects/p/sid-present");
        let proc = root.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(&sess_a).unwrap();
        fs::create_dir_all(&sess_b).unwrap();
        fs::create_dir_all(&sess_live).unwrap();
        fs::create_dir_all(proc.join("55")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let stat_line = "55 (claude) S 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 200 0";
        fs::write(proc.join("55/cmdline"), b"claude\0--resume=sid-present\0").unwrap();
        fs::write(proc.join("55/environ"), format!("CLAUDE_CONFIG_DIR={}\0", home.display())).unwrap();
        fs::write(proc.join("55/stat"), stat_line).unwrap();

        // 1. UID filter skips PIDs owned by another UID before reading cmdline.
        let own_uid = current_effective_uid().unwrap();
        let skipped = harnesses_from_resume_with_uid(&sess_live, &proc, &home.join("projects"), Some(own_uid.wrapping_add(1)));
        assert_eq!(skipped, Some(Vec::new()), "non-matching UID must be skipped");
        let matched = harnesses_from_resume_with_uid(&sess_live, &proc, &home.join("projects"), Some(own_uid));
        assert_eq!(matched.as_ref().map(Vec::len), Some(1), "matching UID must be found");

        // 2. Shared ResumeIndex walks /proc ONCE across multiple sessions and caches empty results past short shell_snapshot_s.
        let mut k = knobs();
        k.shell_snapshot_s = 0.0001; // tiny snapshot window; empty results + shared index stay cached for >= 15s
        let mut c = Census::default();
        assert_eq!(c.cached_harness_started(&sess_a, &proc, &k), None);
        assert_eq!(c.resume_proc_walks, 1);
        assert_eq!(c.harness_walks, 1);

        // Sleep past shell_snapshot_s (0.1 ms) — empty result MUST stay cached (no re-walk!).
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(c.cached_harness_started(&sess_a, &proc, &k), None);
        assert_eq!(c.harness_walks, 1, "empty result must stay cached for max(shell_snapshot_s, 15s)");
        assert_eq!(c.resume_proc_walks, 1);

        // Other sessions (both missing and present) reuse the SAME shared /proc ResumeIndex without re-scanning /proc!
        assert_eq!(c.cached_harness_started(&sess_b, &proc, &k), None);
        assert_eq!(c.cached_harness_started(&sess_live, &proc, &k), Some(1700000002.0));
        assert_eq!(c.resume_proc_walks, 1, "all sessions within 15s must share 1 /proc --resume scan");

        let _ = fs::remove_dir_all(&root);
    }

    pub(super) fn temp_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleet-census-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Real fold scanner and prefix census, with an inert process table and a seeded empty holders snapshot.
    /// Only the folded session has a registry row. Its copied source has the Workflow transcripts, so the
    /// legacy per-agent `before_harness` reader never resolves a source PID against the host process table.
    pub(super) struct PrefixFixture {
        pub(super) root: PathBuf,
        pub(super) folded: PathBuf,
        pub(super) source: PathBuf,
        pub(super) flow: PathBuf,
        pub(super) proc: PathBuf,
        pub(super) knobs: Knobs,
        pub(super) census: std::cell::RefCell<Census>,
    }

    impl PrefixFixture {
        pub(super) fn new() -> Self {
            let root = temp_dir("prefix-workflow");
            let own = "11111111-2222-4333-8444-555555555555";
            let copied = "aaaaaaaa-1111-4111-8111-111111111111";
            let project = root.join("projects/p");
            let folded = project.join(format!("{own}.jsonl"));
            let source = project.join(format!("{copied}.jsonl"));
            let flow = project.join(copied).join("subagents/workflows/run-42");
            fs::create_dir_all(&flow).unwrap();
            fs::write(&folded, format!("{}\n", json!({
                "type": "user", "message": {"content": format!("[folded 2 tool calls, source lines 1-2 of {copied}]")}
            }))).unwrap();
            fs::write(folded.with_extension("rewind.json"), r#"{"lines_written":1}"#).unwrap();
            let proc = root.join("fake-proc");
            fs::create_dir_all(proc.join("42")).unwrap();
            // `stat_field(..., 19)` must match the recorded process birth ticks; no real PID is read.
            fs::write(proc.join("42/stat"), format!("42 (fixture) S{} 99\n", " 0".repeat(18))).unwrap();
            fs::create_dir_all(root.join("sessions")).unwrap();
            fs::write(root.join("sessions/42.json"), json!({
                "sessionId": own, "pid": 42, "procStart": "99", "startedAt": 1000
            }).to_string()).unwrap();
            let mut knobs = knobs();
            knobs.shell_snapshot_s = f64::INFINITY;
            knobs.tail_bytes = 64 << 10;
            knobs.notify_window_bytes = 64 << 10;
            knobs.stop_statuses = vec!["completed".into()];
            let census = std::cell::RefCell::new(Census {
                procs: Some((Instant::now(), Arc::default())), ..Census::default()
            });
            Self { root, folded, source, flow, proc, knobs, census }
        }

        pub(super) fn work_and_count(&self) -> (Option<usize>, Option<usize>) {
            let counted = std::cell::Cell::new(None);
            let called = std::cell::Cell::new(false);
            let settle = |sessions: &BTreeSet<String>| {
                assert!(sessions.contains(self.source.file_stem().unwrap().to_str().unwrap()));
                assert!(sessions.contains(self.folded.file_stem().unwrap().to_str().unwrap()));
                let mut census = self.census.borrow_mut();
                let count = census.prefix_census(&self.folded, sessions, &self.knobs, &self.proc);
                assert_eq!(census.walks, 0, "the test must never refresh the host holders snapshot");
                counted.set(count.as_ref().map(Vec::len));
                called.set(true);
                count
            };
            let work = fleetd_seats::foldswitch::running_background(&self.folded, None, Some(&settle)).unwrap();
            assert!(called.get(), "this fold must take the copied-prefix settle arm");
            (work.map(|work| work.len()), counted.get())
        }

        pub(super) fn write_child(&self, reason: &str) {
            let rec = json!({"type": "assistant", "timestamp": "2026-12-07T10:00:00Z", "message": {
                "stop_reason": reason, "content": [{"type": "text", "text": "fixture"}]
            }});
            fs::write(self.flow.join("agent-worker.jsonl"), format!("{rec}\n")).unwrap();
        }

        pub(super) fn write_notice(&self, id: &str) {
            let rec = json!({"type": "queue-operation", "timestamp": "2026-12-07T10:00:01Z", "content":
                format!("<task-notification><task-id>{id}</task-id><status>completed</status></task-notification>")});
            fs::write(&self.source, format!("{rec}\n")).unwrap();
        }
    }

    impl Drop for PrefixFixture {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
    }

    pub(super) fn plant_pid(proc: &Path, pid: i64, argv: &[&str]) {
        let dir = proc.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut cmd = Vec::new();
        for (i, word) in argv.iter().enumerate() {
            if i > 0 {
                cmd.push(0);
            }
            cmd.extend(word.bytes());
        }
        cmd.push(0);
        fs::write(dir.join("cmdline"), cmd).unwrap();
        fs::write(dir.join("stat"), format!("{pid} (bash) S{} 1\n", " 0".repeat(18))).unwrap();
    }

    pub(super) fn mkfifo(path: &Path) {
        let st = std::process::Command::new("mkfifo").arg(path).status().expect("mkfifo");
        assert!(st.success(), "mkfifo {} failed: {st}", path.display());
    }

    pub(super) fn bounded<T: Send + 'static>(fifo: &Path, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let p = fifo.to_path_buf();
                std::thread::spawn(move || {
                    let _ = fs::OpenOptions::new().write(true).open(p);
                });
                panic!("operation blocked on FIFO {} for >2s", fifo.display());
            }
        }
    }

    pub(super) fn running_rec() -> String {
        json!({
            "type": "assistant",
            "timestamp": "2026-12-07T10:00:00Z",
            "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}
        })
        .to_string()
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    /// P3 `planner-seatlive` A/B benchmark & regression tooth:
    /// 1. `agy_parent_transcript` / `agy_has_child` over a 4 MiB parent transcript + 4 children
    ///    reads the parent once (cold) then O(delta) on growth and ~0 B steady-state across 20 recounts
    ///    instead of re-reading 4 MiB from byte 0 on every `agy_has_child` call.
    /// 2. `Census::agy_count` caches settled `agy_is_running` child tails and `agy_killed` descriptors.
    #[test]
    fn p3_agy_parent_has_child_and_count_cut_steady_state_rchar_and_track_growth() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-agy-rr-p3-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let brain = dir.join("brain");
        let parent_id = "11111111-1111-4111-8111-111111111111";
        let child_ids = [
            "22222222-2222-4222-8222-222222222221",
            "22222222-2222-4222-8222-222222222222",
            "22222222-2222-4222-8222-222222222223",
            "22222222-2222-4222-8222-222222222224",
        ];
        let parent = agy_transcript(&brain, parent_id);
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let pad = "x".repeat(4000);
        {
            let mut f = fs::File::create(&parent).unwrap();
            writeln!(f, "{}", json!({"type": "USER_MESSAGE", "content": "start"})).unwrap();
            for cid in &child_ids {
                writeln!(
                    f,
                    "{}",
                    json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))})
                )
                .unwrap();
            }
            for _ in 0..1024 {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "content": pad})).unwrap();
            }
        }
        // Plant 4 child transcripts (~128 KiB each, 1 running and 3 finished) with `sender=<parent_id>` in line 1
        // and NO `.system_generated/subagents/<cid>.json` descriptors (forcing `agy_has_child` to check spawns!).
        for (idx, cid) in child_ids.iter().enumerate() {
            let child = agy_transcript(&brain, cid);
            fs::create_dir_all(child.parent().unwrap()).unwrap();
            let mut f = fs::File::create(&child).unwrap();
            writeln!(f, "{}", json!({"type": "SYSTEM", "content": format!("[Message] sender={parent_id}")})).unwrap();
            for _ in 0..32 {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "content": pad})).unwrap();
            }
            if idx == 0 {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": [{"name": "bash"}]})).unwrap();
            } else {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": []})).unwrap();
            }
        }

        // Wait past the 2.0 s racy-clean window so files are settled.
        std::thread::sleep(std::time::Duration::from_millis(2100));

        let k = Knobs::of(&Settings::empty());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let mut census = Census::default();
        let child0 = agy_transcript(&brain, child_ids[0]).to_string_lossy().into_owned();
        let parent_s = parent.to_string_lossy().into_owned();

        // Cold pass: resolves parent from child + counts all 4 children.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(agy_parent_transcript(&child0, None).as_deref(), Some(parent_s.as_str()));
        let res0 = census.live(&json!({"transcript_path": child0}), None, now, &k);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(res0["live"], 1, "expected 1 live agy child: {res0}");
        assert!(cold_rchar >= 4 << 20, "cold pass should scan the 4 MiB parent once, got {cold_rchar}");

        // Warm steady-state: 20 recounts from child transcript (uncached would read 20 * 4.5 MiB = ~90 MiB!).
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..20 {
            assert_eq!(agy_parent_transcript(&child0, None).as_deref(), Some(parent_s.as_str()));
            let res = census.live(&json!({"transcript_path": child0}), None, now, &k);
            assert_eq!(res["live"], 1);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        eprintln!("P3_BENCH planner_agy: cold_1x={cold_rchar} B, warm_20x={warm_rchar} B (uncached_20x~{} B)", cold_rchar * 20);
        assert!(
            warm_rchar < 64 << 10,
            "20 warm agy recounts must read < 64 KiB total (got {warm_rchar} B vs cold 1x {cold_rchar} B)"
        );

        // Control: appending a 5th running child to the 4 MiB parent reads ONLY O(delta), not 4 MiB again!
        let child5_id = "22222222-2222-4222-8222-222222222225";
        let child5 = agy_transcript(&brain, child5_id);
        fs::create_dir_all(child5.parent().unwrap()).unwrap();
        fs::write(
            &child5,
            format!(
                "{}\n{}\n",
                json!({"type": "SYSTEM", "content": format!("[Message] sender={parent_id}")}),
                json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": [{"name": "bash"}]})
            ),
        )
        .unwrap();
        let mut pf = fs::OpenOptions::new().append(true).open(&parent).unwrap();
        writeln!(
            pf,
            "{}",
            json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": child5_id}))})
        )
        .unwrap();
        drop(pf);

        let r2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(
            agy_parent_transcript(&child5.to_string_lossy(), None).as_deref(),
            Some(parent_s.as_str())
        );
        let res2 = census.live(&json!({"transcript_path": child0}), None, now, &k);
        let growth_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r2);
        assert_eq!(res2["live"], 2, "newly spawned child5 must be counted: {res2}");
        assert!(
            growth_rchar < 256 << 10,
            "growth recount must read only O(delta) (< 256 KiB), got {growth_rchar} B"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
