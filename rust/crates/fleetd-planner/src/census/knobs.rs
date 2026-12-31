use super::census::*;

/// A session's live subagents: how many, how many of them only wait for a machine, those that have reported and still
/// count as open though nothing of their own runs, `{id, label}` each ([`REPORTED_MAX`] at most), and the background
/// tasks whose output file was not written for [`QUIET_TASK_S`] ([`Census::quiet_tasks`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveSplit {
    pub live: i64,
    pub waiting: i64,
    pub reported: Vec<Value>,
    pub quiet: Vec<Value>,
    /// The subagents that stand at a permission question nobody is shown, `{id, label, eval, cmd, since}` each ([`Asked`]).
    pub asked: Vec<Value>,
}

/// The reported subagents, and the quiet background tasks, one count names.
pub(super) const REPORTED_MAX: usize = 8;
/// Parents walked from a pid to the shell that writes a task's output file: shell, its wrapper and a few pipeline
/// layers, so a loop or a deep build tree ends.
pub(super) const OWNER_HOPS: usize = 8;
/// Leading argv words read as a command's start: an interpreter and its flag stand before the program.
pub(super) const ARGV_STARTS: usize = 3;
/// Processes walked under one task's holders, so a build tree cannot make a census read all of /proc.
pub(super) const TREE_MAX: usize = 64;
/// Characters of a task's command shown in a one-line note.
pub(super) const CMD_SHOWN: usize = 60;
/// Tools the harness ends within ten minutes by itself, so one of their calls still open long after that was never started:
/// a shell call past its own longest timeout, a file or page tool. A nested helper, a `Poll` and a code-mode script that
/// waits for its own end can all stay open for hours and are not among them.
pub(super) const BOUNDED_TOOLS: [&str; 7] = ["Bash", "Read", "Edit", "Write", "NotebookEdit", "WebFetch", "WebSearch"];
/// The harness's own words, in a `repl-status` event, for a script whose inner call stands at a permission prompt.
pub(super) const PROMPT_WORDS: &str = "may be waiting for the user to answer a permission prompt";
pub(super) const PROMPT_WORDS_TEST: &str = PROMPT_WORDS;

#[derive(Clone, Debug, Default)]
pub struct Knobs {
    pub live_max_age_s: f64,
    pub tail_bytes: u64,
    pub notify_window_bytes: u64,
    pub notify_scan_max: u64,
    pub stop_statuses: Vec<String>,
    pub interrupt_marker: String,
    pub waiting_marker: String,
    /// How long a child's transcript stands still before it counts as reported: the word of its shell's end may be on its
    /// way ([`REPORTED_QUIET_S`]).
    pub reported_quiet_s: f64,
    /// A background task whose output file was not written for this long is named to its seat ([`QUIET_TASK_S`], 0 off).
    pub quiet_task_s: f64,
    /// A running child with a call nobody answers ([`unanswered`]) is named to its seat once its transcript has stood still
    /// this long ([`UNASKED_CALL_S`], 0 off).
    pub unasked_call_s: f64,
    /// A running child whose call the harness says stands at a permission question ([`Asked`]) is told to its seat once the
    /// call has waited this long (`subagent_cap.asked_call_s`, 0 off).
    pub asked_call_s: f64,
    /// Least seconds the harness itself must say the call has not started (`started after ...`) before [`asked_in`] counts
    /// the repl-status hint as a permission question (`subagent_cap.asked_min_stood_s`, 0 off).
    pub asked_min_stood_s: f64,
    /// Seconds inside a call that waits for somebody else past which a child reads as waiting (`subagent_cap.machine_call_s`, 0
    /// off), and the commands that make such a call (`subagent_cap.machine_wait_commands`).
    pub machine_call_s: f64,
    pub machine_wait_commands: Vec<String>,
    pub count_budget_s: f64,
    pub shell_search_max: usize,
    /// Seconds one pass over the process table's task-output holders answers every count (2 s default): the pass reads
    /// every process's fd 1 and 2, and it was taken once a count, so a burst of turn ends walked /proc once each. 0
    /// walks it at every count.
    pub shell_snapshot_s: f64,
    /// The shell memo's bound, the most rows the live-shell owner memo and the transcripts' start indexes each hold
    /// (`subagent_cap.shell_memo_max`).
    pub shell_memo_max: usize,
    /// The spawn door's lane reservations (`fleetd_infra::spawnreserve`, read by `live`): their record's folder, and the
    /// TTL past which a take stops holding a lane. Empty root: no reservations are counted (a caller that never made one).
    pub reserve_root: std::path::PathBuf,
    pub reserve_ttl_s: f64,
}

std::thread_local! {
    /// The budget a caller on this thread counts with ([`with_count_budget`]).
    pub(super) static OWN_BUDGET_S: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with every helper count it takes on this thread given `seconds` in place of the spawn door's
/// `subagent_cap.count_budget_s`: for the hourly list and [`helpers_of`] (`runnext.count_budget_s`), which no hook waits on. The door's
/// own counts run on their own threads and keep its budget.
pub(crate) fn with_count_budget<T>(seconds: f64, f: impl FnOnce() -> T) -> T {
    struct Back(Option<f64>);
    impl Drop for Back {
        fn drop(&mut self) {
            OWN_BUDGET_S.set(self.0);
        }
    }
    let _back = Back(OWN_BUDGET_S.replace(Some(seconds)));
    f()
}

/// The budget a reader that is no spawn door counts with ([`with_count_budget`]).
pub const HOURLY_COUNT_BUDGET_S: f64 = 10.0;

pub(super) const SHELL_SEARCH_MAX: usize = 400;
pub(super) const SHELL_SNAPSHOT_S: f64 = 2.0;
pub(super) const SHELL_MEMO_MAX: usize = 4096;
pub(super) const NOTIFY_SCAN_MAX: u64 = 64;
pub(super) const REPORTED_QUIET_S: f64 = 600.0;
pub(super) const QUIET_TASK_S: f64 = 1800.0;
pub(super) const UNASKED_CALL_S: f64 = 900.0;

impl Knobs {
    pub fn of(s: &Settings) -> Knobs {
        let n = |k: &str| s.number(k).unwrap_or_default();
        Knobs {
            live_max_age_s: fleetd_seats::helperdoor::DEFAULT_LIVE_MAX_AGE_S,
            tail_bytes: fleetd_seats::helperdoor::DEFAULT_TAIL_BYTES,
            notify_window_bytes: fleetd_seats::helperdoor::DEFAULT_NOTIFY_WINDOW_BYTES,
            notify_scan_max: NOTIFY_SCAN_MAX,
            stop_statuses: fleetd_seats::helperdoor::DEFAULT_STOP_STATUSES.iter().map(|w| (*w).to_owned()).collect(),
            interrupt_marker: fleetd_infra::SUBAGENT_INTERRUPT_MARKER.to_owned(),
            waiting_marker: fleetd_seats::helperdoor::DEFAULT_WAITING_MARKER.to_owned(),
            reported_quiet_s: REPORTED_QUIET_S,
            quiet_task_s: QUIET_TASK_S,
            unasked_call_s: UNASKED_CALL_S,
            asked_call_s: 120.0,
            asked_min_stood_s: 30.0,
            machine_call_s: 90.0,
            machine_wait_commands: ["fab job wait", "fab test", "fleet land", "fleet chat wait", "sleep"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            count_budget_s: OWN_BUDGET_S.get().unwrap_or_else(|| n("subagent_cap.count_budget_s")).max(0.0),
            shell_search_max: SHELL_SEARCH_MAX,
            shell_snapshot_s: SHELL_SNAPSHOT_S,
            shell_memo_max: SHELL_MEMO_MAX,
            reserve_root: std::path::PathBuf::new(),
            reserve_ttl_s: fleetd_infra::spawnreserve::RESERVATION_TTL_S,
        }
    }

    /// Count the spawn door's lane reservations in `live` too, from the hooks state root they are kept under
    /// (`fleetd_infra::spawnreserve::path` is `<state root>/.state/rulehost/spawn-reservations.json`). A door that
    /// counts with this also judges the cap on the takes themselves (fleetd-hooks `reserve_spawn_lane`), so the two
    /// instruments read one number.
    pub(crate) fn reserving(mut self, state_root: &std::path::Path) -> Knobs {
        self.reserve_root = state_root.to_path_buf();
        self
    }

    /// Keep the census of what is on disk alone: every reader but a spawn door, and the rollback of [`Self::reserving`]
    /// ([`rest_reader`] sets it, since a rest leaves a launch's take alone).
    pub fn reserve_off(mut self) -> Knobs {
        self.reserve_root = std::path::PathBuf::new();
        self
    }

    pub(super) fn stop_settings(&self) -> StopSettings {
        StopSettings {
            stop_statuses: self.stop_statuses.clone(),
            waiting_marker: self.waiting_marker.clone(),
            interrupt_marker: self.interrupt_marker.clone(),
            notify_window_bytes: self.notify_window_bytes,
            tail_bytes: self.tail_bytes,
            count_budget_s: self.count_budget_s,
            live_max_age_s: self.live_max_age_s,
        }
    }
}

pub(super) const NOTE: &str = "<task-notification>";
/// The harness writes a completion record within a second of its transcript's last record (measured worst 0.61 s).
pub(super) const META_SLACK_S: f64 = 2.0;
/// A shell this young whose start no transcript shows yet is not proven anyone's.
pub(super) const YOUNG_S: f64 = 60.0;
/// How far before a shell's start its starter's transcript may have been written last.
pub(super) const OWNER_SLACK_S: f64 = 600.0;
/// How far back the session's own transcript is searched for a shell's start the first time.
pub(super) const PARENT_WINDOW: u64 = 16 << 20;
pub(super) const MEMO_MAX: usize = 4096;
/// Ended helpers one census remembers ([`Census::settled`], a path and a stamp each): above what one pass over
/// every seat's folders lists, or each pass evicts what the next one asks for.
pub(super) const SETTLED_MAX: usize = 32_768;

/// Initial bytes probed at byte 0 to read a transcript's birth timestamp (`transcript_head_ts`).
pub(super) const FIRST_TS_PROBE_BYTES: u64 = 16 << 10;
