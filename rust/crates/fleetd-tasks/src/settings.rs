
use crate::ledger::Bounds;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Families whose seats qualify for strong-seat task rows.
pub(crate) const STRONG_FAMILIES: [&str; 2] = ["claude", "codex"];

/// Command verbs that mark an ask's `--needs` as a shell command for the owner.
pub(crate) const NEEDS_COMMAND_VERBS: [&str; 29] = [
    "abort",
    "add",
    "apply",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "delete",
    "disable",
    "exec",
    "install",
    "kill",
    "merge",
    "mv",
    "pop",
    "pull",
    "push",
    "rebase",
    "reload",
    "remove",
    "restart",
    "restore",
    "revert",
    "run",
    "start",
    "status",
    "stash",
    "stop",
    "switch",
];

/// The lane board's bounds (`fab work list`).
#[derive(Clone, Debug)]
pub struct Retire {
    /// `work.proposal_git_timeout_s`: one local read of a room.
    pub git_timeout: Duration,
    /// `work.proposal_record_cap`: the most records one inventory (ignored files, roots, rescue refs, admins) may hold.
    pub record_cap: u64,
    /// `work.proposal_output_bytes`: the most bytes one read answers, or one stdin batch carries.
    pub output_bytes: u64,
    /// `work.proposal_index_entry_cap`: the most entries a room's index may carry.
    pub index_entry_cap: u64,
    /// `work.reflog_only_cap`: the most private HEAD reflog lines a room may carry.
    pub reflog_cap: u64,
    /// `work.regenerable_ignored` and `work.regenerable_suffixes`: the ignored caches a removal may delete.
    pub regenerable: Vec<String>,
    pub regenerable_suffixes: Vec<String>,
    /// `work.gc_rescue_namespace`: where every root is pinned before a room goes (below refs/rescue/).
    pub rescue_namespace: String,
    /// How many landed lanes' clean files are kept for the next claims (12).
    pub spare_rooms: usize,
    /// `work.gone_room_h`: how long the folder of a lane room that was taken away stays, marked (crate::gone).
    pub gone_room_h: u64,
    /// The intent journal's directory beneath the state root (`worktree-retirement`).
    pub intent_dir: String,
    /// `work.peek_hold_ttl_s`: how long an unreadable hold keeps its peek room from its file's mtime.
    pub hold_ttl_s: u64,
    pub reason_max: usize,
}

#[derive(Clone, Debug)]
pub struct Board {
    /// Commits behind trunk and idle days at which a held room is named a STALED LANE (100 commits, 7.0 days).
    pub stale_behind: u64,
    pub stale_idle_days: f64,
    /// Kept git answers' bounds (crate::kept): inotify watch cap (262,144), `work.git_kept_s`, kept output byte cap
    /// (64 MiB), and the kernel's inotify queue bound (fleetd_bones::settings::INOTIFY_BUFFER_BYTES).
    pub watch_max: usize,
    pub kept_for: Duration,
    pub kept_bytes: usize,
    pub inotify_buffer: usize,
    /// `work.git_file_bytes`: the most of one repository file the board reads in process instead of asking git
    /// (crate::gitfiles); 0 turns the in-process reads off.
    pub git_file_bytes: usize,
    /// How far an older runtime's granting move may sit from the room's lock file (2s).
    pub legacy_lock_skew_s: f64,
    /// Timeout for the trunk's land-message walk (120s).
    pub walk_timeout: Duration,
    /// `seats.home_branch_template`: a seat home's branch, which a room at a lane's path that carries it is not a lane.
    pub home_branch_template: String,
    /// `work.board_reply_margin_ms`: how long before work.list's deadline a read stops waiting for its own walk and
    /// answers from what the resident holds (crate::boardgate).
    pub reply_margin: Duration,
    /// How long after its walk began a board answers as it is (900 s); past it the kept board is still served at once,
    /// marked STALE, while one background walk refreshes it (crate::boardgate).
    pub fresh_for: Duration,
    /// Fresh window (900 s) plus stale window (600 s): how long after its walk began the last board a question was
    /// answered is still served, marked STALE; past it a read waits for its own walk inside its budget.
    pub stale_for: Duration,
    /// Longest a room's kept status answer stands where the folder watch cannot hold the room (600 s), while the three
    /// files a commit, a checkout or a stage moves — its HEAD, its reflog and its index — do not (crate::board).
    pub answer_max: Duration,
}

#[derive(Clone, Debug)]
pub struct Lanes {
    /// `lanes.git_timeout_s`: one project's whole git reading; past it the project reads UNKNOWN, never no lanes.
    pub git_timeout: Duration,
    /// `lanes.recent_days`: how recent a tip the default view keeps beside every open task's lanes.
    pub recent_days: u64,
    /// How long `fleet lanes set` waits on the order ledger's writer lock.
    pub order_lock_timeout: Duration,
    /// `lanes.order_writers`: the seats that may order any seat's lanes.
    pub order_writers: Vec<String>,
    pub share_min: u64,
    pub share_max: u64,
    pub team_roles: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Goalloop {
    /// `goalloop.run_argv`: the argv one round runs. `{repo}` is the check's --repo, `{cmd}` its command, and a whole
    /// `{input}` element becomes `--input <stage dir>` when the check names inputs, else nothing.
    pub run_argv: Vec<String>,
    /// One round's bound in seconds, fab client included; past it the round is RED with rc 124.
    pub check_timeout_s: u64,
    /// How far a green round's proposed next bar tightens past the measured value.
    pub raise_ratio: f64,
    /// The most of each input staged for one round, its head cut on a line boundary.
    pub input_head_bytes: u64,
    /// `goalloop.stage_dir`: the stage beneath `<root>/.state`, one directory per goal, emptied after each round.
    pub stage_dir: String,
    /// The prefix of the line a check prints its number on; the last such line is the metric.
    pub metric_marker: String,
}

pub const DUE_MAX_H_WORDS: [&str; 3] = ["P0=2", "P1=6", "P2=16"];
/// Per-look child timeout in seconds for liveseen verification passes (formerly `tasks.liveseen.look_timeout_s`).
pub const LIVESEEN_LOOK_TIMEOUT_S: u64 = 60;
/// Maximum verification looks run per liveseen pass (formerly `tasks.liveseen.look_max_rows`).
pub const LIVESEEN_LOOK_MAX_ROWS: usize = 8;
/// Seconds `fleet lanes set` waits on the order ledger's writer lock.
pub const LANES_ORDER_LOCK_TIMEOUT_S: u64 = 10;
/// How far a green goal round's proposed next bar tightens past the measured value.
pub const GOALLOOP_RAISE_RATIO: f64 = 0.9;
/// Most bytes of each goal input staged for one round.
pub const GOALLOOP_INPUT_HEAD_BYTES: u64 = 16 << 20;
/// Prefix of the stdout line a goal check prints its metric on.
pub const GOALLOOP_METRIC_MARKER: &str = "GOAL_METRIC=";
/// Comments `fab task show` prints, newest last.
pub const SHOW_COMMENT_COUNT: usize = 5;
/// Seconds a goal round that did not record waits before the clock tries it again.
pub const PAGE_RETRY_S: f64 = 600.0;
/// Hours a pushed lane whose lease ended stands untouched before its last holder is told of it.
pub const STALLED_IDLE_H: u64 = 6;
/// Longest owner notice, in characters, a reader trusts.
pub const NOTICE_MAX: usize = 240;
/// Goal and task lines the morning report prints before naming how many more.
pub const REPORT_ITEMS: usize = 12;
/// Most bytes scanned per transcript window in the away quiet census.
pub const CENSUS_MAX_SCAN_BYTES: u64 = 1 << 32;
/// Latest door refusals `fleet q places` keeps and prints.
pub const PLACES_BOOK_REFUSALS: usize = 40;
/// Default hours from now that `fleet pause add` sets when `--due` is omitted.
pub const PAUSE_DEFAULT_DUE_H: u64 = 24;
/// Most bytes the pause reader acquires from one registry or darkness file.
pub const HEALTH_READ_MAX_BYTES: u64 = 1_048_576;

#[derive(Clone, Debug)]
pub struct Liveseen {
    /// `tasks.liveseen.look_timeout_s`: one look's bound; past it the look is a failed run and its reason is opened.
    pub look_timeout_s: u64,
    /// `tasks.liveseen.look_max_rows`: the most looks one liveseen pass runs. Overflow rows are looked on a later pass.
    pub look_max_rows: usize,
}

#[derive(Clone, Debug)]
pub struct AutoMeld {
    pub enabled: bool,
    /// `meld.auto_open_peers`: cross-family seats invited alongside the actor and row owner.
    pub peers: Vec<String>,
    /// Whether to post a bounded, cited `PRIOR ASKS` row from cv (inlined true; `sessions.cv_exe=none` disables).
    pub prior_asks: bool,
    /// `meld.auto_open_alert_seat`: optional seat paged on auto-meld failure or duplicate seed epochs.
    pub alert_seat: String,
    /// The task events (`claim`, `handoff`, `update`) that open the meld.
    pub triggers: Vec<String>,
    /// Seconds one cv call for the `PRIOR ASKS` row may run.
    pub prior_asks_timeout_s: u64,
    /// Seconds all cv calls for one `PRIOR ASKS` row may take together.
    pub prior_asks_budget_s: u64,
    /// `sessions.cv_exe`: the cv executable for `PRIOR ASKS` recall (default `"cv"`).
    pub cv_exe: String,
}

pub const RECORD_HISTORY_MAX_ROWS: usize = 131_072;
pub const RECORD_HISTORY_MAX_BYTES: usize = 64 << 20;
pub const FIELD_MAX: usize = 600;
/// The label a close that owes a seen-working record holds the row with.
pub const QA_LABEL: &str = "awaiting-qa";
/// Open rows with this label are left out of `fab task list`'s second count: plans, not work owed.
pub const ROADMAP_LABEL: &str = "roadmap";
/// The longest a read waits for the board another read holds before it answers the warming line: half of the 2 s a client
/// gives one read, so the answer is always inside it.
pub const BOARD_WARM_WAIT: Duration = Duration::from_millis(1000);

/// Hours a proposed close keeps its row off the proposing seat's lists; formerly `tasks.close_hold_h`.
pub const CLOSE_HOLD_H_DEFAULT: f64 = 24.0;

/// The key and named default of [`Settings::stopped_seat_rows_h`] (the dead-seat sweep's stopped-seat half).
/// Named default of [`Settings::stopped_seat_rows_h`].
pub const STOPPED_SEAT_ROWS_H_DEFAULT: f64 = 24.0;

/// The key and named default of [`Settings::new_seat_rows_h`] (the dead-seat sweep's never-started half): hours a seat
/// whose record file stands may read Gone before the sweep hands its rows to their project lead.
pub const NEW_SEAT_ROWS_H: &str = "tasks.new_seat_rows_h";
/// Named default of [`Settings::new_seat_rows_h`].
pub const NEW_SEAT_ROWS_H_DEFAULT: f64 = 24.0;

#[derive(Clone, Debug)]
pub struct Settings {
    /// The task record filename beneath the state root (`FOLLOW_LEDGER_FILE`).
    pub ledger_file: String,
    /// `follow.ledger_seat_projects`: the projects whose rows are fleet's own, so a row filed from one is tagged `fleet`.
    pub ledger_seat_projects: Vec<String>,
    /// Comments `fab task show` prints, newest last.
    pub show_comment_count: usize,
    /// [`RECORD_HISTORY_MAX_ROWS`] and [`RECORD_HISTORY_MAX_BYTES`] outside tests: the task record fold's history index bound — the most HistorySlot
    /// entries it retains across every id, and the most estimated heap bytes (slots, per-id keys, map and front-index
    /// slots). Past either the fold evicts the oldest-offset slots first; an id that lost any slot has its history
    /// refused by name (`Record::history`, `history_between`), never answered short — the ledger retains every row.
    /// The `records` map (latest row per id) is NOT bounded: it is required for correctness.
    pub record_history_max_rows: usize,
    pub record_history_max_bytes: usize,
    /// The standard Claude config homes whose harness task lists `fab task mirror` settles, as glob patterns
    /// (`~` the user's home, `{fleet_home}` the fleet home; crate::taskmirror).
    pub task_mirror_homes: Vec<String>,
    /// The most closes one mirror pass writes (built-in 200).
    pub task_mirror_write_cap: u64,
    /// `follow.recheck_min_s`: the shortest `--recheck` a record takes.
    pub recheck_min_s: u64,
    /// How long a goal round that did not record waits before the clock tries it again.
    pub page_retry_s: f64,
    pub work_default: String,
    /// `tasks.work_uses_threshold`: how many distinct successful uses of a work artifact make a VERDICT
    /// due (the POS cycle's "five uses or three days"), read from settings, not a code constant.
    pub work_uses_threshold: u64,
    /// `tasks.work_days_threshold`: how many active days of a work artifact make a VERDICT due, on the
    /// same reading as `work_uses_threshold` (distinct UTC days, `fleetd_infra::ledger_resume::utc_day`),
    /// the same event set.
    pub work_days_threshold: u64,
    /// `tasks.labels`: the declared labels, highest first; a row carrying one ranks ahead of every priority.
    pub labels: Vec<String>,
    /// `fleet lanes`.
    pub lanes: Lanes,
    /// Require project custody and row-specific evidence on terminal task writes.
    pub strict_close: bool,
    pub stale_days: f64,
    pub due_move_max_h: f64,
    /// `tasks.due_max_h`: the furthest a `--due` may reach from now on a row of each priority (`P<n>=<hours>` words,
    /// read through `resident::rowclock::parse_hours`), and what bounds `verbs::due_far` in `fab task add` and
    /// `fab task update`. A priority left out has no furthest date; empty names none at all (the rollback).
    pub due_max_h: std::collections::BTreeMap<String, f64>,
    /// `tasks.load_note_min`: the open rows a seat holds from which `fab task add` of a row for itself also says its
    /// count and who has room (`handoff::load_note`). 0 says nothing.
    pub load_note_min: u64,
    pub integrator_seat: String,
    /// `mood.lead_seat`: the mood keeper, admitted to append `mood:` refs on open rows of its project.
    pub mood_lead_seat: String,
    /// `seats.rest_rows_to` (fleetd-seats ROWS_TO_KEY): `lead` hands a seat's open rows to its project lead while a rest a
    /// person ordered stands (`handoff::dead_seat_sweep`), as its addressed chat rows are routed; `hold` leaves them. When the
    /// rest ends the sweep hands back every row its lead still holds from it (`handoff::return_rested_rows`), either way.
    pub rest_rows_to: String,
    /// `tasks.stopped_seat_rows_h`: hours a seat may read proven stopped (Asleep, Crashed, Saved only) with no live harness
    /// before the dead-seat sweep hands its open rows to their project lead (`handoff::dead_seat_sweep`); 0 turns that off.
    pub stopped_seat_rows_h: f64,
    /// `tasks.new_seat_rows_h`: hours a seat whose record file stands may read Gone with no live harness (`custodyserve::slots_memo_at`
    /// answers None) before the dead-seat sweep treats it as one that has run and hands its open rows to their project lead
    /// (`handoff::not_started_past`); 0 turns that off. A seat added less than this ago and never started keeps its rows.
    pub new_seat_rows_h: f64,
    /// `tasks.close_hold_h`: hours a proposed close keeps its row off the proposing seat's lists while nobody answers it.
    /// 0: the seat's own next comment puts the row back, as before.
    pub close_hold_h: f64,
    pub seat_closes_own: bool,
    pub exception_priorities: Vec<String>,
    pub gc_trash_dir: String,
    /// `work.trash_release_retry_h`: hours a trashed room the release pass refused stands back before it is tried again
    /// (`trash_release`); 0 tries it at every pass, after the rooms no pass tried yet.
    pub trash_release_retry_h: f64,
    /// `work.trash_release_max_s`: seconds one release pass goes on starting proofs; at least one room is looked at.
    pub trash_release_max_s: f64,
    /// `fabd_node.root`: the directory fabd runs from; the job outputs it holds are in its `state/artifacts`.
    pub fabd_root: String,
    /// Hours a pushed lane whose lease ended stands untouched before its last holder is told of it.
    pub stalled_idle_h: u64,
    pub gc_per_pass: usize,
    /// `work.gc_trash_keep`: report collected entries above this threshold per trash (0 disables
    /// reporting). Never authorizes removal: only trash-reap with a reviewed manifest can do that.
    pub gc_trash_keep: usize,
    /// `work.gc_land_record`: the folder of the landing logs (fleetd-land `desk::DIR` under the fleet home), which say that a lane ENDED.
    pub gc_land_record: String,
    pub land_record_first: String,
    /// `work.gc_names_since`: from when a landed lane's branch goes with its room (an ISO time; empty keeps every name).
    pub gc_names_since: String,
    /// `work.gc_names_any_age`: a `lane/*` name the trunk holds whole goes whatever its age (default). The floor above
    /// then decides only what the pass pushes and what a name made before it stays while its room still stands; with it
    /// off, a name with no room also waits for the floor and `work.gc_landed_idle_s`.
    pub gc_names_any_age: bool,
    /// `work.gc_pins_since`: from when a pin whose commit the trunk or another pin holds goes (an ISO time; empty only says).
    pub gc_pins_since: String,
    /// `work.gc_names_remotes`: the remote URLs whose lane names the pass keeps (an idle lane's commits pushed, a landed
    /// lane's branch deleted). Empty writes to none.
    pub gc_names_remotes: Vec<String>,
    pub gc_landed_idle_s: i64,
    pub gc_idle_s: i64,
    /// `work.reap.touch_idle_s`: for a claim-less detached room, the newest mtime among the room's own top directory, the files beneath it, and the `index` beside its registry record counts as a touch (default 86_400; 0 turns the clock off).
    pub gc_touch_idle_s: i64,
    /// `work.reap.abandon_days`: days an unpushed branch-held room or gone record waits before abandonment (0 off).
    pub reap_abandon_days: u64,
    pub reap_enabled: String,
    pub reap_alarm_rooms: usize,
    /// `work.claim_leave_out`: `<checkout folder name>=<folder in it>` rows; a new lane room of that checkout starts without
    /// the folder (git sparse checkout).
    pub claim_leave_out: Vec<String>,
    /// `work.old_lane_h`: hours nothing moved in a landed or pushed lane before its holder hears it is old. 0: never.
    pub old_lane_h: f64,
    /// `work.unhanded_h`: hours a finished lane nobody handed in stands before its owner is told. 0: never.
    pub unhanded_h: f64,
    pub reap_kinds: Vec<String>,
    /// Hours a kind-admitted room sits unmoved before the pass names or collects it (6h),
    /// and a pushed lane-root room whose HEAD has a waiting land ticket. Any other lane-root
    /// room keeps `work.gc_landed_idle_s` and `work.gc_idle_s`.
    pub reap_min_idle_h: u64,
    pub reap_max_per_pass: usize,
    pub trash_mount_dir: String,
    /// Filesystem types whose victims keep the configured trash (`gcmounts`, `["tmpfs", "ramfs"]`).
    pub trash_copy_out_fstypes: Vec<String>,
    pub ledger: Bounds,
    /// Default lookback for `fab dispatch melds` when `--hours` is absent.
    pub melds_window_h: u64,
    pub asks_file: String,
    pub decisions_file: String,
    pub owner_names: Vec<String>,
    /// `asks.refuse_pasted_command`: whether an ask whose text, --do or --where hands the owner a command to paste is
    /// refused.
    pub refuse_pasted_command: bool,
    pub card_read_back_s: u64,
    /// The routes that reader is asked on, in order: the aftlog's readers (`inject.aftlog_model`).
    pub card_readers: Vec<String>,
    pub citations: bool,
    pub citation_due_h: u64,
    pub max_options: usize,
    pub push_retry_s: u64,
    pub claims_file: String,
    pub custody_store_file: String,
    pub custody_trust: String,
    pub actuators_enabled: bool,
    pub custody_status_limit: u64,
    pub custody_status_stale_max_s: f64,
    pub custody_headroom_floor_pct: f64,
    pub custody_any_project_seats: Vec<String>,
    pub capacity_provider_families: Vec<String>,
    pub custody_lease_grace_s: u64,
    pub override_force_by: Vec<String>,
    pub lease_ttl_s: u64,
    /// `work.claim_ttl_max_s`: the ceiling on a `--ttl` wish. A wish over it is CUT to it and the claim's note says
    /// so; nothing is refused. The bound is on the one lease that would never end, not on today's (task/3167).
    pub claim_ttl_max_s: u64,
    pub git_timeout: Duration,
    /// `work.config_lock_wait_s`: how long `fab work claim` waits for another git's hold on the checkout's
    /// `.git/config.lock` to lift before its config write refuses, naming the lock and its age.
    pub config_lock_wait: Duration,
    /// `work.index_read_wait_s`: how long `fab work claim` reads a room whose index did not read again, before it
    /// refuses it.
    pub index_read_wait: Duration,
    pub board: Board,
    /// Room retirement and peek.
    pub retire: Retire,
    pub chat_dir: String,
    pub notice_file: String,
    /// The longest notice, in characters, a reader trusts.
    pub notice_max: usize,
    pub notice_read_bytes: usize,
    pub prompt_door_prefix: String,
    pub whoami_dir: String,
    pub report_items: usize,
    pub quiet_roots: Vec<String>,
    pub hook_homes: Vec<String>,
    pub turn_marker: String,
    pub ending_max_chars: usize,
    pub census_max_scan_bytes: u64,
    pub quiet_probe_bytes: u64,
    pub quiet_probe_lines: usize,
    pub report_since_s: u64,
    pub check_inputs_max: usize,
    pub goalloop: Goalloop,
    pub liveseen: Liveseen,
    pub places_projects: Vec<String>,
    pub places_briefs: Vec<String>,
    pub strong_families: Vec<String>,
    pub places_ledger_file: String,
    /// How many of the door's latest refusals `fleet q places` keeps.
    pub places_book_refusals: usize,
    pub task_refusal_ledger_file: String,
    /// Stalled-claim unpushed-tip bound (7200 s) and repeated lane-capacity idle alert interval (3600 s):
    /// how long a claimed row may sit with no pushed lane tip before paused work flags it, and how often a page repeats.
    pub lanecap_claim_tip_after_s: u64,
    pub lanecap_alert_repeat_s: u64,
    pub note_file: String,
    pub note_max_keys: usize,
    pub note_max_text: usize,
    pub note_max_headline: usize,
    pub note_max_key_chars: usize,
    pub note_fresh_window_s: u64,
    pub note_receipts_file: String,
    pub note_receipt_max_bytes: u64,
    pub note_summary_width: usize,
    pub note_summary_max: usize,
    pub union_fab_home: String,
    /// The projects `land.next.projects` names, this file's rows over the shipped ones.
    pub landed_projects: Vec<String>,
    pub union_ledger: String,
    pub union_routes: String,
    pub stale_sweep: bool,
    pub stale_untouched_after_s: u64,
    pub stale_repropose_s: u64,
    pub stale_file: String,
    pub stale_due_after_s: u64,
    pub stale_look_days: u64,
    pub measured_repo: String,
    /// Alerts room where stale digests go (`alerts`).
    pub alerts_room: String,
    pub pause_registry_file: String,
    pub pause_default_due_h: u64,
    pub pause_max_due_h: u64,
    pub health_read_max_bytes: u64,
    /// `tasks.commit_proof.lane_repos`: `<prefix>=<repo>[@<branch>]` mappings from lane prefix to candidate repo.
    pub commit_proof_lane_repos: Vec<String>,
    pub identity_scope_hold_budget_ms: u64,
    /// `runnext.owner_first`: within each priority rank, owner-origin rows lead agents' rows when true (default true).
    pub(crate) owner_first: bool,
    pub(crate) follow_fold_checkpoint_tail_bytes: u64,
    pub(crate) follow_read_lock_wait_ms: u64,
    /// `meld.auto_open*`: auto-opened blind converge melds for P0/P1 fleet task work.
    pub auto_meld: AutoMeld,
    /// Optional git binary override for in-process callers (never read from settings.json; None runs `git` on PATH).
    pub git_bin: Option<std::path::PathBuf>,
}

/// The shipped `door.hook_homes` (fleetd-store shipped_fleet.json): homes under the fleet home, none of the user's own.
const HOOK_HOMES: [&str; 4] = [
    "{fleet_home}/fleet-claude-home",
    "{fleet_home}/homes/*",
    "{fleet_home}/_global/seats/*/claude",
    "{fleet_home}/_global/seats/*/instances/*/claude",
];

pub const WORK_GC_FAB_KEYS: [&str; 13] = [
    "work.gc_names_remotes",
    "work.gc_names_since",
    "work.gc_pins_since",
    "work.gc_idle_s",
    "work.gc_landed_idle_s",
    "work.gone_room_h",
    "work.reap.touch_idle_s",
    "work.gc_trash_dir",
    "work.gc_per_pass",
    "work.reap.enabled",
    "work.reap.max_per_pass",
    "work.reap.abandon_days",
    "work.trash_release_max_s",
];

/// Maximum private HEAD reflog lines a room may carry before work-gc reads UNKNOWN.
const WORK_REFLOG_ONLY_CAP: u64 = 4096;
/// Whether `fab work gc` retires trunk-held `lane/*` names regardless of age.
const WORK_GC_NAMES_ANY_AGE: bool = true;

/// Default lease TTL in seconds for `fab work claim` when `--ttl` is omitted.
const WORK_LEASE_TTL_S: u64 = 14_400;
const BOARD_STALE_BEHIND: u64 = 100;
const BOARD_STALE_IDLE_DAYS: f64 = 7.0;
const BOARD_WATCH_MAX: usize = 262_144;
const BOARD_KEPT_BYTES: usize = 64 << 20;
const BOARD_KEPT_S: u64 = 900;
const BOARD_STALE_MAX_S: u64 = 600;
const BOARD_ANSWER_MAX_S: u64 = 600;
const WORK_GC_INTENT_DIR: &str = "worktree-retirement";
const WORK_SPARE_ROOMS: usize = 12;
const DECIDE_PUSH_RETRY_S: u64 = 300;
const STALE_UNTOUCHED_AFTER_S: u64 = 259_200;

/// Apply test-scoped board/work overrides registered via `fleetd_infra::scoped_env::scope_path_env`.
/// `scoped_env::apply` compiles to a no-op outside `test` / `test-support`.
fn apply_board_test_overrides(root: &Path, st: &mut Settings) {
    let mut env = std::collections::BTreeMap::new();
    fleetd_infra::scoped_env::apply(root, &mut env);
    if env.is_empty() {
        return;
    }
    if let Some(v) = env.get("FLEETD_TEST_STALE_BEHIND").and_then(|s| s.parse::<u64>().ok()) {
        st.board.stale_behind = v;
    }
    if let Some(v) = env.get("FLEETD_TEST_STALE_IDLE_DAYS").and_then(|s| s.parse::<f64>().ok()) {
        st.board.stale_idle_days = v;
    }
    if let Some(v) = env.get("FLEETD_TEST_GIT_WATCH_MAX").and_then(|s| s.parse::<usize>().ok()) {
        st.board.watch_max = v;
    }
    if let Some(v) = env.get("FLEETD_TEST_BOARD_ANSWER_MAX_S").and_then(|s| s.parse::<u64>().ok()) {
        st.board.answer_max = Duration::from_secs(v);
    }
    if let Some(v) = env.get("FLEETD_TEST_SPARE_ROOMS").and_then(|s| s.parse::<usize>().ok()) {
        st.retire.spare_rooms = v;
    }
    let kept = env.get("FLEETD_TEST_BOARD_KEPT_S").and_then(|s| s.parse::<u64>().ok());
    let stale_max = env.get("FLEETD_TEST_BOARD_STALE_MAX_S").and_then(|s| s.parse::<u64>().ok());
    if kept.is_some() || stale_max.is_some() {
        let kept_s = kept.unwrap_or(BOARD_KEPT_S);
        let stale_s = stale_max.unwrap_or(BOARD_STALE_MAX_S);
        st.board.fresh_for = Duration::from_secs(kept_s);
        st.board.stale_for = Duration::from_secs(kept_s + stale_s);
    }
}
/// Maximum allowed `--ttl` in seconds for a work claim lease.
const WORK_CLAIM_TTL_MAX_S: u64 = 86_400;
/// Timeout in seconds for one git call in a work lease verb.
const WORK_LEASE_GIT_TIMEOUT_S: u64 = 60;
/// Timeout in seconds for one local git read during retirement proposals.
const WORK_PROPOSAL_GIT_TIMEOUT_S: u64 = 5;
/// Maximum index entries read during retirement inventory.
const WORK_PROPOSAL_INDEX_ENTRY_CAP: u64 = 1 << 20;
/// Ignored file suffixes treated as regenerable caches during room removal.
const WORK_REGENERABLE_SUFFIXES: [&str; 1] = [".pyc"];
/// Seconds an unreadable peek hold keeps its room from its file mtime.
const WORK_PEEK_HOLD_TTL_S: u64 = 21_600;
/// Timeout in seconds for one project's git reading in `fleet lanes`.
const LANES_GIT_TIMEOUT_S: u64 = 5;
/// Days of recent tips kept by default in `fleet lanes`.
const LANES_RECENT_DAYS: u64 = 7;
/// Task priorities excluded from the goal ledger gate unless justified with `--because`.
const GOAL_LEDGER_EXCEPTION_PRIORITIES: [&str; 1] = ["P3"];
/// Hours a finished unhanded lane waits before notifying its owner.
const WORK_UNHANDED_H: f64 = 2.0;
const WORK_REAP_KINDS: [&str; 10] = ["lane/*", "detached", "pool/*", "xc/*", "review/*", "land/*", "inkling-step*/*", "inkling-single/*", "pi-autofold/*", "worktree-agent-*"];
/// Filename of the task follow-through ledger beneath the state root.
pub const FOLLOW_LEDGER_FILE: &str = "follow.jsonl";
/// Filename of the placement refusal/outcome ledger beneath the state root.
const PLACES_LEDGER_FILE: &str = "places.jsonl";
/// Days of trunk git history scanned by the stale-row sweep.
const STALE_LOOK_DAYS: u64 = 7;

impl Settings {
    pub fn load(root: &Path) -> Result<Settings, String> {
        Settings::shared_book_holds(root, Settings::read(root)?)
    }

    /// native-only: every file a clock watches for a row moving — the native record among them, and beneath the fab
    /// home the routed union's ledger and route index ([`Paths::of`]). A clock over these and nothing else wakes on a
    /// row's write and on no seat's turn ending; settings that do not read leave nothing watched, so such a clock wakes
    /// only on its own deadline.
    pub fn union_inputs(global: &Path) -> Vec<PathBuf> {
        use crate::union::Paths;
        let values = crate::resident::values(global);
        let Ok(st) = Settings::from_values(&values) else {
            return Vec::new();
        };
        let record = global.join(&st.ledger_file);
        let mut paths = vec![record];
        if let Ok(union) = Paths::of(&st) {
            paths.extend([union.ledger, union.routes]);
        }
        paths
    }

    fn shared_book_holds(root: &Path, settings: Settings) -> Result<Settings, String> {
        fleetd_infra::claimsbook::one_book(root, &settings.chat_dir, &settings.claims_file)?;
        Ok(settings)
    }

    pub fn load_work_gc(root: &Path, fab_home: &Path) -> Result<Settings, String> {
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let path = root.join("settings.json");
        let mut values: Map<String, Value> = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        by_word(&mut values);
        let fab = Product::fab(fab_home, Some(root), Catalog::shipped_fab());
        for key in WORK_GC_FAB_KEYS {
            let Some((v, _)) = fab.lookup(key, None) else {
                return Err(format!("{key}: fab's settings do not name it, so the pass would run on a number fab does not show"));
            };
            let v: Value = serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).map_err(|e| format!("{key}: {e}"))?;
            values.insert(key.to_owned(), v);
        }
        Settings::shared_book_holds(root, Settings::from_values(&values)?)
    }

    /// What `fab settings set` wrote on this host for a key only fab's catalog names (`work.*`, `tasks.*`, `vcs.*`)
    /// goes over the fleet file's values, so a claim and `fab settings get` never disagree.
    fn fab_over(root: &Path, fab_file: &Path, values: &mut Map<String, Value>) -> Result<(), String> {
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let set: Map<String, Value> = match fleetd_infra::fs::read_regular(fab_file) {
            Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", fab_file.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", fab_file.display())),
        };
        let (fab, fleet) = (Catalog::shipped_fab(), Catalog::shipped_fleet_arc());
        let mine: Vec<&String> = set.keys().filter(|k| fab.has(k) && !fleet.has(k)).collect();
        let Some(home) = fab_file.parent().and_then(Path::parent).filter(|_| !mine.is_empty()) else { return Ok(()) };
        let product = Product::fab(home, Some(root), fab);
        for key in mine {
            let Some((v, from)) = product.lookup(key, None).filter(|(_, from)| from != "default") else { continue };
            let v = serde_json::from_str(&fleetd_infra::pyjson::dumps(&v)).map_err(|e| format!("{key} ({from}): {e}"))?;
            values.insert(key.clone(), v);
        }
        Ok(())
    }

    /// settings.json parsed, with fab's own keys over it ([`Settings::fab_over`]), from the stat-keyed cache when neither
    /// file has moved.
    fn read(root: &Path) -> Result<Settings, String> {
        use std::os::unix::fs::MetadataExt;
        use fleetd_infra::filecache::FileStamp;
        type CacheEntry = (std::path::PathBuf, (FileStamp, Option<FileStamp>), Settings);
        static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CacheEntry>>> =
            std::sync::OnceLock::new();
        let path = root.join("settings.json");
        // A file's stamp, and whether it has stood long enough for the stamp to tell two writes apart.
        let stat_of = |path: &Path| match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                let stamp = fleetd_infra::filecache::FileStamp::from_meta(&m);
                let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
                let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
                Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
            }
            _ => None,
        };
        let fab_file = |union_fab_home: &str| crate::commitproof::fab_home_for(root, union_fab_home).join("_global/settings.json");
        let fab_stamp = |file: &Path| match stat_of(file) {
            Some((_, false)) => None,
            Some((stamp, true)) => Some(Some(stamp)),
            None => Some(None),
        };
        let stat = stat_of(&path);
        let cache = CACHE.get_or_init(Default::default);
        if let Some((stamp, true)) = stat {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, s, st)| {
                p == &path && s.0 == stamp && fab_stamp(&fab_file(&st.union_fab_home)) == Some(s.1)
            }) {
                let mut st = held[pos].2.clone();
                fleetd_infra::filecache::touch(&mut held, pos);
                apply_board_test_overrides(root, &mut st);
                return Ok(st);
            }
        }
        let mut values: Map<String, Value> = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => fleetd_infra::json::decode(&bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        by_word(&mut values);
        let fab_file = fab_file(&home_or_empty(&values, "tasks.fab_home")?);
        let fab_stat = fab_stamp(&fab_file);   // before it is read, so a write in between is read again
        Settings::fab_over(root, &fab_file, &mut values)?;
        let mut parsed = Settings::from_values(&values)?;
        if let (Some((stamp, true)), Some(fab_stat)) = (stat, fab_stat) {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(&mut held, 16, (path, (stamp, fab_stat), parsed.clone()), |a, b| a.0 == b.0);
        }
        apply_board_test_overrides(root, &mut parsed);
        Ok(parsed)
    }

    /// native-only: the file's name
    pub fn from_values(v: &Map<String, Value>) -> Result<Settings, String> {
        let fleetd_infra::claimsbook::Place { chat_dir, file: claims_file, mode: _custody_mode } = fleetd_infra::claimsbook::place(v)?;
        Ok(Settings {
            ledger_file: FOLLOW_LEDGER_FILE.to_owned(),
            claims_file,
            stalled_idle_h: STALLED_IDLE_H,
            custody_store_file: file_name(v, "custody.store_file", "custody.json")?,
            custody_trust: text(v, "custody.trust", "propose")?,
            actuators_enabled: switch(v, "actuators.enabled", true)?,
            custody_status_limit: 16,
            custody_status_stale_max_s: 120.0,
            custody_headroom_floor_pct: 5.0,
            custody_any_project_seats: list(v, "custody.any_project_seats", &[])?,
            capacity_provider_families: list(
                v,
                "capacity.provider_families",
                &["anthropic=claude", "codex=codex", "openai=codex", "devin=devin", "gemini-agy=antigravity", "xai=grok"],
            )?,
            custody_lease_grace_s: 300,
            override_force_by: match v.get("override.force_by") {
                Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_owned)
                    .collect(),
                _ => crate::override_door::DEFAULT.iter().map(|d| d.to_string()).collect(),
            },
            lease_ttl_s: WORK_LEASE_TTL_S,
            claim_ttl_max_s: WORK_CLAIM_TTL_MAX_S,
            git_timeout: Duration::from_secs(WORK_LEASE_GIT_TIMEOUT_S),
            config_lock_wait: Duration::from_secs(count(v, "work.config_lock_wait_s", 30, 0, 600)?),
            index_read_wait: Duration::from_secs(5),
            retire: Retire {
                git_timeout: Duration::from_secs(WORK_PROPOSAL_GIT_TIMEOUT_S),
                record_cap: count(v, "work.proposal_record_cap", 4096, 1, 65_536)?,
                output_bytes: count(v, "work.proposal_output_bytes", 1 << 20, 1, 16 << 20)?,
                index_entry_cap: WORK_PROPOSAL_INDEX_ENTRY_CAP,
                reflog_cap: WORK_REFLOG_ONLY_CAP,
                regenerable: list(v, "work.regenerable_ignored", &["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", "target", "node_modules", ".venv", ".fab-artifacts", ".land-likeliest-reds.jsonl", ".land-likeliest-reds.tsv", ".lint-ll.log"])?,
                regenerable_suffixes: WORK_REGENERABLE_SUFFIXES.iter().map(|s| (*s).to_owned()).collect(),
                rescue_namespace: "refs/rescue/worktree".to_owned(),
                spare_rooms: WORK_SPARE_ROOMS,
                gone_room_h: count(v, "work.gone_room_h", 24, 0, 720)?,
                intent_dir: WORK_GC_INTENT_DIR.to_owned(),
                hold_ttl_s: WORK_PEEK_HOLD_TTL_S,
                reason_max: count(v, "work.superseded_reason_max", 256, 1, 4096)? as usize,
            },
            board: Board {
                stale_behind: BOARD_STALE_BEHIND,
                stale_idle_days: BOARD_STALE_IDLE_DAYS,
                watch_max: BOARD_WATCH_MAX,
                kept_for: Duration::from_secs(count(v, "work.git_kept_s", 900, 0, 86_400)?),
                kept_bytes: BOARD_KEPT_BYTES,
                inotify_buffer: fleetd_bones::settings::INOTIFY_BUFFER_BYTES,
                git_file_bytes: count(v, "work.git_file_bytes", 64 << 20, 0, 1 << 34)? as usize,
                legacy_lock_skew_s: 2.0,
                walk_timeout: Duration::from_secs(120),
                // Seat home branch template (prior default of seats.home_branch_template).
                home_branch_template: "seat/{seat}".to_owned(),
                reply_margin: Duration::from_millis(count(v, "work.board_reply_margin_ms", 500, 0, 600_000)?),
                fresh_for: Duration::from_secs(BOARD_KEPT_S),
                stale_for: Duration::from_secs(BOARD_KEPT_S + BOARD_STALE_MAX_S),
                answer_max: Duration::from_secs(BOARD_ANSWER_MAX_S),
            },
            show_comment_count: SHOW_COMMENT_COUNT,
            ledger_seat_projects: list(v, "follow.ledger_seat_projects", &["fleet", "arc", "fabric"])?,
            record_history_max_rows: RECORD_HISTORY_MAX_ROWS,
            record_history_max_bytes: RECORD_HISTORY_MAX_BYTES,
            task_mirror_homes: [
                "{fleet_home}/_global/seats/*/claude",
                "{fleet_home}/_global/seats/*/instances/*/claude",
                "~/.claude",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            task_mirror_write_cap: 200,
            recheck_min_s: 300,
            page_retry_s: PAGE_RETRY_S,
            work_default: choice(v, "tasks.work_default", "probe", &INTENT_WORDS)?,
            work_uses_threshold: 5,
            work_days_threshold: 3,
            labels: list(v, "tasks.labels", &["live-agents", QA_LABEL, ROADMAP_LABEL])?,
            lanes: Lanes {
                git_timeout: Duration::from_secs(LANES_GIT_TIMEOUT_S),
                recent_days: LANES_RECENT_DAYS,
                order_lock_timeout: Duration::from_secs(LANES_ORDER_LOCK_TIMEOUT_S),
                order_writers: list(v, "lanes.order_writers", &[])?,
                share_min: 0,
                share_max: 100,
                team_roles: ["lead", "builder", "reviewer", "checker"].into_iter().map(str::to_owned).collect(),
            },
            strict_close: switch(v, "tasks.strict_close", true)?,
            stale_days: number(v, "tasks.stale_days", 14.0, 0.0, 365.0)?,
            due_move_max_h: number(v, "task.due_move_max_h", 24.0, 0.0, 8760.0)?,
            due_max_h: crate::resident::rowclock::parse_hours(&DUE_MAX_H_WORDS.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()),
            load_note_min: number(v, "tasks.load_note_min", 10.0, 0.0, 1_000_000.0)? as u64,
            integrator_seat: text(v, "seats.integrator_seat", "")?,
            mood_lead_seat: text(v, "mood.lead_seat", "")?,
            rest_rows_to: text(v, fleetd_seats::duty::ROWS_TO_KEY, fleetd_seats::duty::ROWS_TO_DEFAULT)?,
            stopped_seat_rows_h: number(v, "tasks.stopped_seat_rows_h", STOPPED_SEAT_ROWS_H_DEFAULT, 0.0, 8760.0)?,
            new_seat_rows_h: number(v, NEW_SEAT_ROWS_H, NEW_SEAT_ROWS_H_DEFAULT, 0.0, 8760.0)?,
            seat_closes_own: switch(v, "tasks.seat_closes_own", true)?,
            close_hold_h: CLOSE_HOLD_H_DEFAULT,
            exception_priorities: GOAL_LEDGER_EXCEPTION_PRIORITIES.iter().map(|s| (*s).to_owned()).collect(),
            gc_trash_dir: text(v, "work.gc_trash_dir", &fleetd_infra::settings_read::fab_default_text("work.gc_trash_dir"))?,
            trash_release_retry_h: 24.0,
            trash_release_max_s: number(v, "work.trash_release_max_s", 180.0, 0.0, 3600.0)?,
            fabd_root: text(v, "fabd_node.root", "{global}/fabd")?,
            gc_per_pass: count(v, "work.gc_per_pass", 32, 0, 10_000)? as usize,
            gc_trash_keep: count(v, "work.gc_trash_keep", 256, 0, 1_000_000)? as usize,
            gc_land_record: text(v, "work.gc_land_record", "~/.fleet/_global/land")?,
            land_record_first: choice(v, "tasks.land_record_first", "on", &["shadow", "on"])?,
            gc_names_since: text(v, "work.gc_names_since", "")?,
            gc_names_any_age: WORK_GC_NAMES_ANY_AGE,
            gc_pins_since: text(v, "work.gc_pins_since", "")?,
            gc_names_remotes: list(v, "work.gc_names_remotes", &[])?,
            gc_landed_idle_s: count(v, "work.gc_landed_idle_s", 3_600, 0, 30 * 86_400)? as i64,
            gc_idle_s: count(v, "work.gc_idle_s", 259_200, 0, 365 * 86_400)? as i64,
            gc_touch_idle_s: count(v, "work.reap.touch_idle_s", 86_400, 0, 30 * 86_400)? as i64,
            reap_abandon_days: count(v, "work.reap.abandon_days", 14, 0, 365)?,
            reap_enabled: choice(v, "work.reap.enabled", "on", &["off", "report", "on"])?,
            reap_alarm_rooms: 900,
            claim_leave_out: list(v, "work.claim_leave_out", &[])?,
            old_lane_h: 2.0,
            unhanded_h: WORK_UNHANDED_H,
            reap_kinds: WORK_REAP_KINDS.iter().map(|s| (*s).to_owned()).collect(),
            reap_min_idle_h: 6,
            reap_max_per_pass: count(v, "work.reap.max_per_pass", 128, 1, 4096)? as usize,
            trash_mount_dir: text(v, "trash.mount_dir", ".fleet-trash")?,
            trash_copy_out_fstypes: fleetd_infra::TRASH_COPY_OUT_FSTYPES.iter().map(|s| (*s).to_owned()).collect(),
            melds_window_h: 168,
            ledger: Bounds {
                lock_wait: Duration::from_secs(count(v, "ledger.lock_wait_s", 30, 1, 600)?),
                lock_poll: Duration::from_millis(count(v, "ledger.lock_poll_ms", 5, 1, 1000)?),
                max_row_bytes: count(v, "ledger.max_row_bytes", 64 << 10, 4 << 10, 16 << 20)?
                    as usize,
                stand_for: Duration::from_secs(86_400),
            },
            asks_file: file_name(v, "owner.asks_file", "owner-asks.jsonl")?,
            decisions_file: file_name(v, "owner.decisions_file", "owner-decisions.jsonl")?,
            owner_names: list(v, "chat.owner_names", &[])?,
            refuse_pasted_command: switch(v, "asks.refuse_pasted_command", true)?,
            card_read_back_s: count(v, "asks.read_back_s", 20, 0, 25)?,
            // Another door's setting: a value this reader cannot take means no card is read, never an owner queue that will not open.
            card_readers: list(v, "inject.aftlog_model", &[]).unwrap_or_default(),
            citations: switch(v, "owner_asks.enabled", true)?,
            citation_due_h: 24,
            max_options: count(v, "decide.max_options", 9, 2, 50)? as usize,
            push_retry_s: DECIDE_PUSH_RETRY_S,
            chat_dir,
            notice_file: file_name(v, "away.notice_file", "owner-notice")?,
            notice_max: NOTICE_MAX,
            notice_read_bytes: count(v, "away.notice_read_bytes", 8192, 1024, 1 << 20)? as usize,
            prompt_door_prefix: "owner-prompt:".to_owned(),
            whoami_dir: file_name(v, "owner.whoami_dir", "know-your-user")?,
            report_items: REPORT_ITEMS,
            quiet_roots: list(v, "follow.quiet_roots", &[])?,
            hook_homes: list(v, "door.hook_homes", &HOOK_HOMES)?,
            turn_marker: ".".to_owned(),
            ending_max_chars: count(v, "away.ending_max_chars", 170, 1, 1 << 20)? as usize,
            census_max_scan_bytes: CENSUS_MAX_SCAN_BYTES,
            quiet_probe_bytes: count(v, "follow.quiet_probe_bytes", 1 << 20, 4096, 1 << 30)?,
            quiet_probe_lines: count(v, "follow.quiet_probe_lines", 64, 1, 4096)? as usize,
            report_since_s: count(v, "follow.report_since_s", 86_400, 60, 31_536_000)?,
            check_inputs_max: count(v, "follow.check_inputs_max", 8, 0, 64)? as usize,
            goalloop: Goalloop {
                run_argv: words(v, "goalloop.run_argv", &["fab", "run", "--repo", "{repo}", "{input}", "--", "sh", "-c", "{cmd}"])?,
                check_timeout_s: 1800,
                raise_ratio: GOALLOOP_RAISE_RATIO,
                input_head_bytes: GOALLOOP_INPUT_HEAD_BYTES,
                stage_dir: "goalloop-stage".to_owned(),
                metric_marker: GOALLOOP_METRIC_MARKER.to_owned(),
            },
            liveseen: Liveseen {
                look_timeout_s: LIVESEEN_LOOK_TIMEOUT_S,
                look_max_rows: LIVESEEN_LOOK_MAX_ROWS,
            },
            places_projects: list(v, "places.projects", &[])?,
            places_briefs: list(v, "places.briefs", &[])?,
            strong_families: STRONG_FAMILIES.iter().map(|s| (*s).to_owned()).collect(),
            places_ledger_file: PLACES_LEDGER_FILE.to_owned(),
            places_book_refusals: PLACES_BOOK_REFUSALS,
            task_refusal_ledger_file: "task-refusals.jsonl".to_owned(),
            lanecap_claim_tip_after_s: 7200,
            // Seconds between repeated lane-capacity idle alerts.
            lanecap_alert_repeat_s: 3600,
            note_file: file_name(v, "note.file", "fleet-notes.json")?,
            note_max_keys: count(v, "note.max_keys", 64, 1, 4096)? as usize,
            note_max_text: count(v, "note.max_text", 2000, 1, 1 << 20)? as usize,
            note_max_headline: count(v, "note.max_headline", 90, 2, 4096)? as usize,
            note_max_key_chars: count(v, "note.max_key_chars", 64, 1, 1024)? as usize,
            note_fresh_window_s: count(v, "note.fresh_window_s", 48 * 3600, 60, 31_536_000)?,
            note_receipts_file: absolute_or_empty(v, "note.receipts_file")?,
            note_receipt_max_bytes: count(v, "note.receipt_max_bytes", 5 << 20, 1 << 10, 1 << 40)?,
            note_summary_width: count(v, "note.summary_width", 200, 1, 1 << 20)? as usize,
            note_summary_max: count(v, "note.summary_max", 4000, 1, 1 << 20)? as usize,
            union_fab_home: home_or_empty(v, "tasks.fab_home")?,
            landed_projects: landed_projects(v)?,
            union_ledger: beneath(v, "tasks.union_ledger", "_global/tasks.jsonl")?,
            union_routes: beneath(v, "tasks.union_routes", "_global/ledger-routes.json")?,
            stale_sweep: switch(v, "stale.sweep", true)?,
            stale_untouched_after_s: STALE_UNTOUCHED_AFTER_S,
            stale_repropose_s: 86_400,
            stale_file: "{global}/.state/stale/sweep.json".to_owned(),
            stale_due_after_s: 604_800,
            stale_look_days: STALE_LOOK_DAYS,
            measured_repo: ["land.meter.repo", "keeper_lag.repo"]
                .iter()
                .filter_map(|k| v.get(*k))
                .find_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
                .unwrap_or_default(),
            alerts_room: "alerts".to_owned(),
            pause_registry_file: "pauses.jsonl".to_owned(),
            pause_default_due_h: PAUSE_DEFAULT_DUE_H,
            pause_max_due_h: 336,
            health_read_max_bytes: HEALTH_READ_MAX_BYTES,
            commit_proof_lane_repos: list(v, "tasks.commit_proof.lane_repos", &[])?,
            identity_scope_hold_budget_ms: 1000,
            owner_first: true,
            follow_fold_checkpoint_tail_bytes: 1_048_576,
            follow_read_lock_wait_ms: 1000,
            auto_meld: AutoMeld {
                enabled: true,
                peers: list(v, "meld.auto_open_peers", &[])?,
                prior_asks: true,
                alert_seat: text(v, "meld.auto_open_alert_seat", "")?,
                triggers: vec!["claim".to_owned(), "update".to_owned()],
                prior_asks_timeout_s: 15,
                prior_asks_budget_s: 20,
                cv_exe: text(v, "sessions.cv_exe", "cv")?,
            },
            git_bin: None,
        })
    }
}

pub(crate) fn measured_checkout(st: &Settings) -> Option<std::path::PathBuf> {
    let named = st.measured_repo.trim();
    if !named.is_empty() {
        return Some(std::path::PathBuf::from(named));
    }
    fleetd_seats::oldcopy::measured_repo(&|_| None, fleetd_seats::identity::running_release_root().as_deref())
        .map(std::path::PathBuf::from)
}

pub(crate) fn count(
    v: &Map<String, Value>,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    match v.get(key) {
        None => Ok(default),
        Some(n) => n
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("{key} wants a count {min} to {max}")),
    }
}

/// A file name beneath the state root.
fn file_name(v: &Map<String, Value>, key: &str, default: &str) -> Result<String, String> {
    let name = text(v, key, default)?;
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return Err(format!("{key} names a file beneath the state root"));
    }
    Ok(name)
}

/// An absolute path, a path beneath the home (`~/...`), or empty for the default.
fn home_or_empty(v: &Map<String, Value>, key: &str) -> Result<String, String> {
    let path = text(v, key, "")?;
    if !path.is_empty() && !(path.starts_with('/') || path.starts_with("~/")) || path.contains('\0') {
        return Err(format!("{key} names an absolute path, ~/ a path beneath the home, or is empty"));
    }
    Ok(path)
}

/// A relative path that stays beneath the directory it is read against.
fn beneath(v: &Map<String, Value>, key: &str, default: &str) -> Result<String, String> {
    let path = text(v, key, default)?;
    if path.is_empty() || path.starts_with('/') || path.contains('\0') || path.split('/').any(|p| p == ".." || p.is_empty()) {
        return Err(format!("{key} names a relative path beneath the fab home"));
    }
    Ok(path)
}

/// An absolute path, or empty for none.
fn absolute_or_empty(v: &Map<String, Value>, key: &str) -> Result<String, String> {
    let path = text(v, key, "")?;
    if !path.is_empty() && (!path.starts_with('/') || path.contains('\0')) {
        return Err(format!("{key} names an absolute path, or is empty"));
    }
    Ok(path)
}

/// A number, integral or not, within [min, max].
pub(crate) fn number(v: &Map<String, Value>, key: &str, default: f64, min: f64, max: f64) -> Result<f64, String> {
    match v.get(key) {
        None => Ok(default),
        Some(n) => n
            .as_f64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("{key} wants a number {min} to {max}")),
    }
}

pub(crate) fn switch(v: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match v.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{key} wants true or false")),
    }
}

/// A list of words, which may be empty.
pub(crate) fn list(v: &Map<String, Value>, key: &str, default: &[&str]) -> Result<Vec<String>, String> {
    match v.get(key) {
        None => Ok(default.iter().map(|w| w.to_string()).collect()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|w| w.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("{key} wants a list of words")),
        Some(_) => Err(format!("{key} wants a list of words")),
    }
}

pub(crate) fn by_word(values: &mut Map<String, Value>) {
    if values.is_empty() {
        return;
    }
    for catalog in [
        fleetd_infra::settings_read::shipped_fleet_json(),
        fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fab.json")),
    ] {
        fleetd_infra::settings_keyed::merge_shipped(values, catalog);
    }
}

pub(crate) fn text(v: &Map<String, Value>, key: &str, default: &str) -> Result<String, String> {
    match v.get(key) {
        None => Ok(default.to_owned()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(_) => Err(format!("{key} wants text")),
    }
}

/// The words `tasks.work_default` takes: the stages [`fleetd_infra::intent::INTENTS`] names, plus the old word `work`, which reads as `probe`.
const INTENT_WORDS: [&str; 3] = ["probe", "scale", "work"];

fn choice(v: &Map<String, Value>, key: &str, default: &str, allowed: &[&str]) -> Result<String, String> {
    let val = text(v, key, default)?;
    if allowed.contains(&val.as_str()) {
        Ok(val)
    } else {
        Err(format!("{key} wants one of {}", allowed.join(", ")))
    }
}

/// The names of `land.next.projects`' rows: the merged list [`by_word`] left in `v`, else the shipped one.
fn landed_projects(v: &Map<String, Value>) -> Result<Vec<String>, String> {
    const KEY: &str = "land.next.projects";
    let shipped = || fleetd_store::settings::catalog::Catalog::shipped_merged_arcs().0.default_of(KEY).map(fleetd_store::settings::val::to_serde);
    let rows = v.get(KEY).cloned().or_else(shipped).unwrap_or_default();
    let rows = rows.as_array().ok_or_else(|| format!("{KEY} wants a list of words"))?;
    Ok(rows.iter().filter_map(Value::as_str).filter_map(|r| r.split_once('=')).map(|(name, _)| name.trim().to_owned()).collect())
}

pub(crate) fn words(v: &Map<String, Value>, key: &str, default: &[&str]) -> Result<Vec<String>, String> {
    match v.get(key) {
        None => Ok(default.iter().map(|w| w.to_string()).collect()),
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|w| w.as_str().filter(|w| !w.is_empty()).map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| format!("{key} wants a list of words")),
        Some(_) => Err(format!("{key} wants a list of words")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_with(tag: &str, settings: &str, shared_book: bool) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("fleetd-settings-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::write(root.join("settings.json"), settings).unwrap();
        if shared_book {
            std::fs::write(root.join("chat/.claims.json"), b"{}\n").unwrap();
        }
        root
    }

    #[test]
    fn the_old_path_override_is_refused_beside_shared_book() {
        let root = root_with("mixed", r#"{"custody.claims_file": ".claims.json"}"#, true);
        let why = Settings::load(&root).expect_err("a second book was opened beside the shared book");
        assert!(why.contains("custody.claims_file"), "{why}");
        let declared = root_with("declared", r#"{"custody.claims_file": ".claims.json", "custody.mode": "standalone"}"#, true);
        let why = Settings::load(&declared).expect_err("a declared standalone root beside the shared book opened a second one");
        assert!(why.contains("in use"), "{why}");
    }

    #[test]
    fn a_fresh_mixed_root_with_no_book_yet_refuses_the_override() {
        let root = root_with("fresh-mixed", r#"{"custody.claims_file": ".claims.json"}"#, false);
        let why = Settings::load(&root).expect_err("absence of the shared book was taken as standalone");
        assert!(why.contains("custody.mode"), "{why}");
        let bad = root_with("bad-mode", r#"{"custody.mode": "solo"}"#, false);
        assert!(Settings::load(&bad).expect_err("an unknown mode was taken").contains("custody.mode"));
    }

    #[test]
    fn the_old_path_override_holds_on_a_standalone_root() {
        let root = root_with("standalone", r#"{"custody.claims_file": ".claims.json", "custody.mode": "standalone"}"#, false);
        assert_eq!(Settings::load(&root).unwrap().claims_file, ".claims.json");
        let shared = root_with("default", "{}", true);
        assert_eq!(Settings::load(&shared).unwrap().claims_file, "chat/.claims.json");
    }

    /// `fab settings set` reaches these passes: a key only fab's catalog names is read from fab's file, one both name stays
    /// the fleet's, and a second write is seen. RED before: the fleet file alone was read, and the set changed nothing.
    #[test]
    fn what_fab_settings_set_wrote_is_what_these_passes_read() {
        let root = root_with("fab-over", "{}", false);
        let fab = root.join("fab/_global/settings.json");
        std::fs::create_dir_all(fab.parent().unwrap()).unwrap();
        std::fs::write(root.join("settings.json"), serde_json::json!({"tasks.fab_home": root.join("fab").to_str().unwrap(), "seats.integrator_seat": "ours"}).to_string()).unwrap();
        assert_eq!(Settings::load(&root).unwrap().claim_leave_out, Vec::<String>::new());
        for folder in ["a", "b"] {
            let row = format!("big={folder}");
            std::fs::write(&fab, serde_json::json!({"work.claim_leave_out": [row], "seats.integrator_seat": "theirs", "no.such.key": 1}).to_string()).unwrap();
            let got = Settings::load(&root).unwrap();
            assert_eq!((got.claim_leave_out, got.integrator_seat.as_str()), (vec![format!("big={folder}")], "ours"));
        }
        std::fs::write(&fab, "{").unwrap();
        assert!(Settings::load(&root).expect_err("a torn file was read as no settings").contains("fab/_global/settings.json"));
        // A list kept as a difference reads merged through the passes' raw map too; an empty tier list stays off.
        let root = root_with("delta", r#"{"door.hook_homes": {"add":["~/x"],"drop":[]}, "tasks.tier_briefs": []}"#, false);
        let values = crate::resident::values_arc(&root);
        for got in [Settings::from_values(&values), Settings::load_work_gc(&root, &root.join("fab"))] {
            assert_eq!(got.unwrap().hook_homes, [&HOOK_HOMES[..], &["~/x"]].concat());
        }
        assert!(crate::brief::tier_brief_words(&values).is_empty());
    }

    #[test]
    fn fail_open_cure_settings_load_refuses_symlink_and_allows_missing() {
        let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-settings-sym-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        let defaults = Settings::load(&dir).expect("missing settings.json loads defaults");
        assert_eq!(defaults.claims_file, "chat/.claims.json");

        let target = dir.join("real-settings.json");
        std::fs::write(&target, r#"{"custody.claims_file": "other.json"}"#).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("settings.json")).unwrap();
        let err = Settings::load(&dir).expect_err("symlinked settings.json must fail closed");
        assert!(err.contains("settings.json"), "expected path in error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_trash_dir_defaults_to_shipped_fab_trash() {
        let got = Settings::from_values(&serde_json::Map::new()).expect("default settings");
        assert_eq!(got.gc_trash_dir, "~/.trash");
    }

    #[test]
    fn host_fab_overrides_take_effect_for_labels_reply_margin_and_proposal_output_bytes() {
        let root = root_with("fab-hostset-overrides", "{}", false);
        let fab = root.join("fab/_global/settings.json");
        std::fs::create_dir_all(fab.parent().unwrap()).unwrap();
        std::fs::write(
            root.join("settings.json"),
            serde_json::json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string(),
        ).unwrap();
        let def = Settings::load(&root).expect("defaults");
        assert_eq!(def.labels, vec!["live-agents", "awaiting-qa", "roadmap"]);
        assert_eq!(def.board.reply_margin, Duration::from_millis(500));
        assert_eq!(def.retire.output_bytes, 1 << 20);

        std::fs::write(
            &fab,
            serde_json::json!({
                "tasks.labels": ["live-agents", "awaiting-qa", "small"],
                "work.board_reply_margin_ms": 750,
                "work.proposal_output_bytes": 4_194_304
            }).to_string(),
        ).unwrap();
        let got = Settings::load(&root).expect("fab host overrides");
        assert_eq!(got.labels, vec!["live-agents", "awaiting-qa", "small"]);
        assert_eq!(got.board.reply_margin, Duration::from_millis(750));
        assert_eq!(got.retire.output_bytes, 4_194_304);
    }
}
