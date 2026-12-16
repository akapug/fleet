//! Duty 8's settings: every limit and name it runs under, each with its named default (DECISIONS.md: no hardcodes). Gen3's
//! key is kept where gen3 had one (fleetd/defaults.d/owner.json, fleetd/fab-defaults.json). Duty 11 owns the settings
//! engine; until it lands, the state root's flat `settings.json` (`{key: value}`, the file the front reads its own keys
//! from) is read here, and a key it does not name takes the default. A value of the wrong kind refuses, naming the key.

use crate::ledger::Bounds;
use serde_json::{Map, Value};
use std::path::Path;
use std::time::Duration;

/// gen3 fleetd/defaults.d/owner.json `asks.needs_command_words`.
const NEEDS_COMMAND_WORDS: [&str; 15] = [
    "git",
    "fleet",
    "systemctl",
    "ssh",
    "rm",
    "fab",
    "python",
    "python3",
    "sudo",
    "docker",
    "curl",
    "kill",
    "cd",
    "bash",
    "sh",
];
/// gen3 fleetd/defaults.d/owner.json `asks.needs_command_verbs`.
const NEEDS_COMMAND_VERBS: [&str; 29] = [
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
/// Room retirement and peek (gen3 keys and defaults, fleetd/fab-defaults.json), read by `retire` and `peek`.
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
    /// `work.gc_intent_dir`: the intent journal's directory beneath the state root.
    pub intent_dir: String,
    /// `work.peek_hold_ttl_s`: how long an unreadable hold keeps its peek room from its file's mtime.
    pub hold_ttl_s: u64,
    /// `work.superseded_reason_max`: the longest `--superseded` reason (gen3's 256, a code constant there).
    pub reason_max: usize,
}

#[derive(Clone, Debug)]
pub struct Board {
    /// `work.stale_behind` and `work.stale_idle_days`: a held room this far behind the trunk with no commit in this
    /// many days is a STALED LANE.
    pub stale_behind: u64,
    pub stale_idle_days: f64,
    /// `work.git_watch_max`, `work.git_kept_s`, `work.git_kept_bytes`: the kept git answers' bounds (crate::kept),
    /// and `bones.inotify_buffer_bytes`, one read of the kernel's queue (the resident's shared key).
    pub watch_max: usize,
    pub kept_for: Duration,
    pub kept_bytes: usize,
    pub inotify_buffer: usize,
    /// `work.git_file_bytes`: the most of one repository file the board reads in process instead of asking git
    /// (crate::gitfiles); 0 turns the in-process reads off.
    pub git_file_bytes: usize,
    /// `work.legacy_lock_skew_s`: how far an older runtime's granting move may sit from the room's lock file.
    pub legacy_lock_skew_s: f64,
    /// `vcs.patch_sequence_cap`, `vcs.patch_twin_window`, `vcs.cherry_range_cap` (gen3 CHERRY_RANGE_CAP, a code
    /// constant there): the landedness judge's bounds.
    pub sequence_cap: usize,
    pub twin_window: usize,
    pub cherry_cap: usize,
    /// `work.trunk_index_timeout_s`: the trunk's land-message walk.
    pub walk_timeout: Duration,
    /// `seats.home_branch_template`: a seat home's branch, which a room at a lane's path that carries it is not a lane.
    pub home_branch_template: String,
    /// `tasks.fold_warm_wait_ms` held to half `tasks.fold_read_budget_ms` (gen3 LiveWork.warm_wait_ms, shell.rs
    /// warm_wait_ms): the longest a read waits for the board's kept answers another read holds before it answers the
    /// warming line, so the answer is always inside the caller's one-call read budget.
    pub warm_wait: Duration,
}

/// `fleet lanes`, the lane-branch board (gen3 fleetd/lanesread.py), each gen3's key and default: defaults.d/task.json for
/// `lanes.*`, fab-defaults.json for `vcs.borrow_read_bytes`, defaults.d/projects.json for `project_state.*`.
#[derive(Clone, Debug)]
pub struct Lanes {
    /// `lanes.git_timeout_s`: one project's whole git reading; past it the project reads UNKNOWN, never no lanes.
    pub git_timeout: Duration,
    /// `lanes.recent_days`: how recent a tip the default view keeps beside every open task's lanes.
    pub recent_days: u64,
    /// `lanes.order_ledger`: the lane-order ledger's name beneath the state root. Checked where it is used, as gen3 does,
    /// so a path here makes the order UNKNOWN and leaves the board readable.
    pub order_ledger: String,
    /// `lanes.order_lock_timeout_s`: how long `fleet lanes set` waits on the order ledger's writer lock.
    pub order_lock_timeout: Duration,
    /// `lanes.order_writers`: the seats that may order any seat's lanes.
    pub order_writers: Vec<String>,
    /// `vcs.borrow_read_bytes`: the most of one objects/info/alternates file the retirement read takes.
    pub borrow_read_bytes: usize,
    /// `project_state.share_min`, `project_state.share_max` and `project_state.team_roles`: what an authored team must
    /// hold to name its lead (gen3 fleetd/projectstate.py team).
    pub share_min: u64,
    pub share_max: u64,
    pub team_roles: Vec<String>,
}

/// The task rank (gen3 fleetd/taskrows.py rank_key), each gen3's key and default (fab-defaults.json).
#[derive(Clone, Debug)]
pub struct Rank {
    /// `tasks.labels`: the declared labels, highest first; a row carrying one ranks ahead of every priority.
    pub labels: Vec<String>,
    /// `tasks.unranked_labels`: the labels that are a state, never a rank.
    pub unranked_labels: Vec<String>,
    /// `tasks.p0_unstated_rank`: the rank a top-priority row filed on the filer's word alone orders as.
    pub p0_unstated_rank: String,
}

/// The goal loop's knobs, each gen3's key and default (fleetd/defaults.d/owner.json `goalloop.*`): what one round of a
/// goal's check runs and how it is judged (crate::goalround).
#[derive(Clone, Debug)]
pub struct Goalloop {
    /// `goalloop.run_argv`: the argv one round runs. `{repo}` is the check's --repo, `{cmd}` its command, and a whole
    /// `{input}` element becomes `--input <stage dir>` when the check names inputs, else nothing.
    pub run_argv: Vec<String>,
    /// `goalloop.check_timeout_s`: one round's bound, fab client included; past it the round is RED with rc 124.
    pub check_timeout_s: u64,
    /// `goalloop.raise_ratio`: how far a green round's proposed next bar tightens past the measured value.
    pub raise_ratio: f64,
    /// `goalloop.input_head_bytes`: the most of each input staged for one round, its head cut on a line boundary.
    pub input_head_bytes: u64,
    /// `goalloop.stage_dir`: the stage beneath `<root>/.state`, one directory per goal, emptied after each round.
    pub stage_dir: String,
    /// `goalloop.metric_marker`: the prefix of the line a check prints its number on; the last such line is the metric.
    pub metric_marker: String,
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// `follow.ledger_file`: the task record, beneath the state root.
    pub ledger_file: String,
    /// `follow.ledger_seat_projects`: the projects whose rows are fleet's own, so a row filed from one is tagged `fleet`.
    pub ledger_seat_projects: Vec<String>,
    /// `follow.show_comment_count`: comments `fab task show` prints, newest last.
    pub show_comment_count: usize,
    /// `tasks.archive_trigger_pct`: the share of `ledger.max_row_bytes` a task row's line may reach before its oldest
    /// comments move into a proven archive (crate::archive, gen3 fleetd/taskarchive.py).
    pub archive_trigger_pct: u64,
    /// `tasks.record_history_max_rows` and `tasks.record_history_max_bytes` (gen5-only, 12-14
    /// lane/gen5-devin-tasks-record-bound-1214): the task record fold's history index bound — the most HistorySlot
    /// entries it retains across every id, and the most estimated heap bytes (slots, per-id keys, map and front-index
    /// slots). Past either the fold evicts the oldest-offset slots first; an id that lost any slot has its history
    /// refused by name (`Record::history`, `history_between`), never answered short — the ledger retains every row.
    /// The `records` map (latest row per id) is NOT bounded: it is required for correctness.
    pub record_history_max_rows: usize,
    pub record_history_max_bytes: usize,
    /// `task_mirror.homes`: the config homes whose harness task lists `fab task mirror` settles, as glob patterns
    /// (`~` the user's home, `{fleet_home}` the fleet home; crate::taskmirror).
    pub task_mirror_homes: Vec<String>,
    /// `task_mirror.write_cap`: the most closes one mirror pass writes.
    pub task_mirror_write_cap: u64,
    /// `tasks.field_max`: the most characters one row field may carry (gen3 `follow.TEXT_MAX` 600). `fab task add`
    /// refuses text over it instead of cutting it silently (task/13909); goals' own fields read `goals.field_max`.
    pub field_max: usize,
    /// `follow.recheck_min_s`: the shortest `--recheck` a record takes.
    pub recheck_min_s: u64,
    /// `follow.page_retry_s` and `follow.page_tries`: an undelivered page's retry clock, which a deadline names.
    pub page_retry_s: f64,
    pub page_tries: u64,
    /// `tasks.priorities`: the ranks a row may carry, highest first.
    pub priorities: Vec<String>,
    /// The task rank's vocabulary beside `priorities`.
    pub rank: Rank,
    /// `fleet lanes`.
    pub lanes: Lanes,
    /// `tasks.qa_label`: the label a close that owes a seen-working record holds the row with; empty turns the hold off.
    pub qa_label: String,
    /// Require project custody and row-specific evidence on terminal task writes.
    pub strict_close: bool,
    /// `tasks.stale_days`: how long an open task row may go with no comment, no commit naming it and no reopen before it
    /// reads `abandoned(stale)` (crate::verbs::shown_state; owner 12-12 05:35Z, ledger proposal point 4). 0 turns the
    /// clock off, as gen3 had none: the gen3-parity fixtures pin it so, since a wall clock past a fixture's stamps would
    /// otherwise turn their open rows stale (12-14: suite_b list_shows_open_rows and suite_c priorities went red).
    pub stale_days: f64,
    /// `fab task update` (gen3 keys and defaults): `task.due_move_max_h`, the furthest one witnessed clock move reaches
    /// past the deadline it moves (fleetd/fab-defaults.json); `seats.integrator_seat`, the seat beside the row's owner
    /// that may move it (empty names none); `bones.goal.ledger_exception_priorities`, the ranks the ledger gate leaves
    /// out of its count, which an update sets only with a reason.
    pub due_move_max_h: f64,
    pub integrator_seat: String,
    pub exception_priorities: Vec<String>,
    /// `work.gc_trash_dir`: where `fab work gc` moves a collected room (gen3 `fleetd/defaults.d/gc.json:62`). Every
    /// path a pass acts on must resolve inside it; an empty, symlinked, non-directory, `/` or home root refuses the pass.
    pub gc_trash_dir: String,
    /// Advisory `stalled_lanes.*` knobs. An invalid value leaves advice UNKNOWN, not task settings unread.
    pub(crate) stalled_prior_art: Option<crate::work::prior_art::Policy>,
    /// `work.gc_per_pass`: the most rooms one pass collects, and the same cap on the dry run's promise (gen3's own
    /// reason: a dry run that promised rooms the apply then deferred read as an apply that collected nothing).
    pub gc_per_pass: usize,
    /// `work.gc_trash_keep`: report collected entries above this threshold per trash (0 disables
    /// reporting). Never authorizes removal: only trash-reap with a reviewed manifest can do that.
    pub gc_trash_keep: usize,
    /// `work.gc_landed_idle_s`: how long a clean `lane/*` room in the lane root whose HEAD is on the trunk must sit
    /// unmoved before the pass collects it (gen3 fabd/workgc.py:704, gen 1's `work.reap_idle_s`; default 1h).
    pub gc_landed_idle_s: i64,
    /// `work.gc_idle_s`: the same bound for every other lane-root room, one whose HEAD a remote-tracking ref holds but
    /// the trunk does not yet (gen3 fabd/workgc.py:704, gen 1's park grace; default 3 days).
    pub gc_idle_s: i64,
    /// `work.reap.abandon_days`: days an unpushed branch-held room or gone record waits before abandonment (0 off).
    pub reap_abandon_days: u64,
    /// `work.reap.enabled`: `"off"`, `"report"`, or `"on"` (gen3 default `"on"`).
    pub reap_enabled: String,
    /// `work.reap.alarm_rooms`: registered rooms remaining after a pass before ALARM (0 off, gen3 default 900).
    pub reap_alarm_rooms: usize,
    /// `work.reap.kinds`: the branch patterns (fnmatch over the short branch name; `detached` names a room with no
    /// branch) that admit a registered room outside the lane root to `fab work gc` (gen3 fabd/workgc.py:61-66, its
    /// defaults fleetd/fab-defaults.json:1636). Empty admits none.
    pub reap_kinds: Vec<String>,
    /// `work.reap.min_idle_h`: hours a kind-admitted room sits unmoved before the pass names or collects it (gen3
    /// default 6); lane-root rooms keep `work.gc_landed_idle_s` and `work.gc_idle_s`.
    pub reap_min_idle_h: u64,
    /// `work.reap.max_per_pass`: the most kind-admitted rooms one pass judges with `git status`, rotating from the
    /// last applying pass's cursor (gen3 be82f1881098, default 128).
    pub reap_max_per_pass: usize,
    /// `trash.mount_dir`: per-mount trash directory name (`gcmounts`, gen3 default `.fleet-trash`); empty disables it.
    pub trash_mount_dir: String,
    /// `trash.copy_out_fstypes`: filesystem types whose victims keep the configured trash (`gcmounts`, gen3 default `["tmpfs", "ramfs"]`).
    pub trash_copy_out_fstypes: Vec<String>,
    /// `trash.size_audit_every_s`: cadence in seconds for rare full-tree trash size audits (0 = manifest-only).
    pub trash_size_audit_every_s: u64,
    /// Every duty-8 ledger's and book's bounds: `ledger.lock_wait_s` and `ledger.lock_poll_ms`, how long a write waits
    /// on a writer lock, polled how often (gen3 fleetd/ledgerfile.py DEFAULT_LOCK_WAIT_S and its 5 ms step, code
    /// constants there), and `ledger.max_row_bytes`, the longest line one row may be (gen3 ledgerfile.MAX_EVENT_BYTES).
    pub ledger: Bounds,
    /// Default lookback for `fab dispatch melds` when `--hours` is absent.
    pub melds_window_h: u64,
    /// The owner's queues (gen3 fleetd/ownerqueue.py), each beneath the state root: `owner.asks_file` and
    /// `owner.decisions_file` keep gen3's file names (ASKS_LEDGER, DECISIONS_LEDGER, code constants there).
    pub asks_file: String,
    pub decisions_file: String,
    /// `chat.owner_names` (gen3 key and default): the owner's names; empty reads the login, as gen3's does.
    pub owner_names: Vec<String>,
    /// `asks.needs_command_words` and `asks.needs_command_verbs` (gen3 keys and defaults): what reads an ask's --needs as
    /// a command line the owner would have to run.
    pub needs_command_words: Vec<String>,
    pub needs_command_verbs: Vec<String>,
    /// `owner_asks.enabled` and `owner_asks.update_due_h` (gen3 keys and defaults): whether a card's close records what
    /// cites it, and the hours its citers have to follow the answer.
    pub citations: bool,
    pub citation_due_h: u64,
    /// `decide.max_options`: the most options a card carries (gen3 MAX_OPTIONS, a code constant there).
    pub max_options: usize,
    /// `decide.room`: the room the batch's pending-owner line posts to (gen3 ownerqueue.py:1349
    /// `queue.post(BATCH_SENDER, setting("decide.room"), ...)`; gen3 default "fleet").
    pub decide_room: String,
    /// `decide.push_retry_s`: seconds a failed owner push waits before it tries again (gen3 ownerqueue.py `Batch._arm`;
    /// gen3 default 300). The cards stay unstamped until one leaves.
    pub push_retry_s: u64,
    /// `custody.claims_file`: the custody book, a path beneath the state root; by default gen3's own book,
    /// `<fleetd.chat_dir>/.claims.json` (fabd/workclaims.py), so gen3 and gen5 hold one set of leases.
    pub claims_file: String,
    /// `custody.mode`: "shared" (the default: gen3 and gen5 hold one book, `<fleetd.chat_dir>/.claims.json`) or
    /// "standalone" (a gen5 with no gen3 writer). Only a root that declares standalone may move the book, since the absence
    /// of gen3's book proves nothing: a fresh mixed root has none until gen3's first claim.
    pub custody_mode: String,
    /// `custody.store_file`: task-row custody, its nouns' revisions and its leases, beneath the state root (gen3 keeps
    /// them in `custody.sqlite`; gen5 vendors no sqlite).
    pub custody_store_file: String,
    /// `custody.trust` (gen3 key and default): the actuator's authority spectrum — `yolo` acts, `propose` records a
    /// proposal, `approve-every-change` forces propose whatever a caller asks.
    pub custody_trust: String,
    /// `actuators.enabled` (gen3 key and default true): the master switch every custody act and fenced delivery reads
    /// inside its own transaction.
    pub actuators_enabled: bool,
    /// `custody.status_limit` (gen3 key and default): the most active leases one `custody status` answer lists.
    pub custody_status_limit: u64,
    /// `custody.status_stale_max_s` (gen3 key and default): how old the dated status evidence may be before it reads
    /// UNKNOWN rather than serve.
    pub custody_status_stale_max_s: f64,
    /// `custody.headroom_floor_pct` (gen3 key and default): the measured pool percentage below which admission is FAIL.
    pub custody_headroom_floor_pct: f64,
    /// `custody.any_project_seats` (gen3 key and default): seats admitted to serve rows outside their own project.
    pub custody_any_project_seats: Vec<String>,
    /// `capacity.provider_families` (gen3 key and default): `provider=family` words mapping a seat's provider onto the
    /// pool family its headroom is measured in.
    pub capacity_provider_families: Vec<String>,
    /// `custody.lease_grace_s` (gen3 key and default): the unclaimed-lease window `expire_leases` judges against.
    pub custody_lease_grace_s: u64,
    /// `override.force_by` (gen3 fleetd/override.py `policy`): who may force a move past a refusal — the role words
    /// `owner`, `lead`, `manage` and literal seat names. Resolved exactly as gen3's `policy()` resolves it: an absent
    /// or unreadable setting is the named default `["owner", "lead"]`; a list reads its trimmed non-empty entries, so
    /// an explicit `[]` is nobody.
    pub override_force_by: Vec<String>,
    /// `work.lease_ttl_s`: how long a `fab work claim` lease lives when --ttl names none (gen3 fleetd/fab-defaults.json).
    pub lease_ttl_s: u64,
    /// `work.lease_git_timeout_s`: how long one git call of a lease verb may take before it reads as failed (gen3 key).
    pub git_timeout: Duration,
    /// The lane board (`fab work list`, gen3 keys and defaults, fleetd/fab-defaults.json).
    pub board: Board,
    /// Room retirement and peek.
    pub retire: Retire,
    /// The owner's posture (gen3 fleetd/ownerposture.py). `fleetd.chat_dir` (gen3 key and default): the chat store beneath the
    /// state root, where the away flag and the notice live (gen3 fleetd/hooks/away.py marker_path). The flag's name is
    /// gen3's code constant, fleetd_chat::owneraway::MARKER_NAME, never a setting: every reader must find the one file.
    /// `away.notice_file` keeps gen3's ownernotice.py NOTICE_NAME.
    pub chat_dir: String,
    pub notice_file: String,
    /// `away.notice_max` (gen3 key and default): the longest notice, in characters, a reader trusts.
    pub notice_max: usize,
    /// `away.notice_read_bytes`: how much of the notice file one read takes (gen3 ownernotice.read_notice's 8192).
    pub notice_read_bytes: usize,
    /// `away.prompt_door_prefix` (gen3 key and default): the door a typed `/away` is recorded under; empty admits none.
    pub prompt_door_prefix: String,
    /// `owner.whoami_dir`: his profile and notes, beneath the state root (gen3 WhoAmI's `know-your-user`).
    pub whoami_dir: String,
    /// The morning report `fleet back` says (gen3 fleetd/follow.py report and quiet_line), each gen3's key and default:
    /// `follow.report_items`, `follow.quiet_roots`, `door.hook_homes` (the door's key, read here as gen3's census reads it),
    /// `away.turn_marker`, `away.ending_max_chars` and `away.census_max_scan_bytes`. `follow.quiet_probe_bytes` and
    /// `follow.quiet_probe_lines` bound the bisection that finds the window in a transcript (gen3 PROBE and its 64 lines).
    pub report_items: usize,
    pub quiet_roots: Vec<String>,
    pub hook_homes: Vec<String>,
    pub turn_marker: String,
    pub ending_max_chars: usize,
    pub census_max_scan_bytes: u64,
    pub quiet_probe_bytes: u64,
    pub quiet_probe_lines: usize,
    /// `follow.report_since_s`: the window `fab goal report` reads when --since names none (gen3 cmd_goal's last day).
    pub report_since_s: u64,
    /// `follow.check_inputs_max`: the staged input files a goal's check names (gen3 INPUTS_MAX).
    pub check_inputs_max: usize,
    /// The goal loop (gen3 `goalloop.*`), read by crate::goalround.
    pub goalloop: Goalloop,
    /// The placement door (gen3 fleetd/places.py, defaults.d/queue.json): its switch and allow-list (`project=seat+seat`,
    /// shipped empty: off everywhere), the placing roles' briefs (`role=PATH`), the families a `needs:strong` row takes, and
    /// its outcome ledger beneath the state root (gen3 `<global>/.state/places.jsonl`).
    pub places_projects: Vec<String>,
    pub places_briefs: Vec<String>,
    pub strong_families: Vec<String>,
    pub places_ledger_file: String,
    /// `places.placer_role` and `places.book_refusals` (gen3 keys and defaults, defaults.d/queue.json): the role the
    /// placer acts as, and how many of the door's latest refusals `fleet q places` keeps.
    pub places_placer_role: String,
    pub places_book_refusals: usize,
    /// `bones.lanecap.claim_tip_after_s` and `bones.lanecap.alert_repeat_s` (gen3 keys and defaults, defaults.d/bones.json):
    /// how long a claimed row may sit with no pushed lane tip before paused work flags it, and how often a page repeats.
    pub lanecap_claim_tip_after_s: u64,
    pub lanecap_alert_repeat_s: u64,
    /// `fleet note` (gen3 fleetd/notes.py): its file beneath the state root (gen3 `fleet-notes.json`), and gen3's code
    /// constants as settings: MAX_KEYS, MAX_TEXT, MAX_HEADLINE, MAX_KEY_CHARS and FRESH_WINDOW_S.
    pub note_file: String,
    pub note_max_keys: usize,
    pub note_max_text: usize,
    pub note_max_headline: usize,
    pub note_max_key_chars: usize,
    pub note_fresh_window_s: u64,
    /// `note.receipts_file`: fab's events journal a note write leaves its receipt on (gen3 `<fab home>/_global/.state/
    /// events.jsonl`), an absolute path; empty is gen3's compose with no fab home, where the receipt is skipped.
    /// `note.receipt_max_bytes`, `note.summary_width` and `note.summary_max` are gen3 pk.py's EVENTS_MAX, SUMMARY_WIDTH and
    /// SUMMARY_MAX.
    pub note_receipts_file: String,
    pub note_receipt_max_bytes: u64,
    pub note_summary_width: usize,
    pub note_summary_max: usize,
    /// The routed task union (crate::union, gen3 fleetd/taskstate.py Owner as fleetd/cliverb.py bind_tasks composes it):
    /// `tasks.fab_home`, the fab home its every member must live under (empty: FAB_HOME, else ~/.fab, as gen3's
    /// fleethome.resolve_fab answers it), and beneath it `tasks.union_ledger` (the fleet ledger, gen3
    /// `_global/tasks.jsonl`) and `tasks.union_routes` (the route index, gen3 `_global/ledger-routes.json`), code
    /// literals in gen3.
    pub union_fab_home: String,
    pub union_ledger: String,
    pub union_routes: String,
    /// gen3 workread_live's task-fold checkpoint cadence and tail (fleetd/defaults: `tasks.fold_checkpoint_s`, 300;
    /// `tasks.fold_checkpoint_tail_bytes`, 32 MiB): the resident saves its union's checkpoint at its first read and then
    /// at most once per cadence, and only once its ledgers gained the tail past the checkpoint on disk.
    pub union_checkpoint_s: u64,
    pub union_checkpoint_tail_bytes: u64,
    /// `fleet stale sweep` (gen3 fleetd/defaults.d/stale.json keys and defaults): whether a pass runs, how long an open row
    /// may go untouched before its owner's digest names it, how long a proposed row waits before it is proposed again,
    /// and the latch (`{global}` the state root, `{fleet}` its parent, `~` the home).
    pub stale_sweep: bool,
    pub stale_untouched_after_s: u64,
    pub stale_repropose_s: u64,
    pub stale_file: String,
    /// `chat.alerts_room` (duty 9's key and default, read here as gen3's stale verb reads it): where the digests go.
    pub alerts_room: String,
    /// `fleet pause` (gen3 fleetd/defaults.d/pause.json keys and defaults): the registry's basename beneath the state root,
    /// the hours an add with no `--due` sets, and the furthest ahead a due may be. `health.read_max_bytes` is the most
    /// bytes the pause reader takes from the registry.
    pub pause_registry_file: String,
    pub pause_default_due_h: u64,
    pub pause_max_due_h: u64,
    pub health_read_max_bytes: u64,
    /// `tasks.commit_proof.lane_repos`: `<prefix>=<repo>[@<branch>]` mappings from lane prefix to candidate repo.
    pub commit_proof_lane_repos: Vec<String>,
    /// `fleetd.identity_scope_hold_budget_ms`: longest single writer-lock stretch before stderr logs a hold warning (gen3 55d7c3c40b9d).
    pub identity_scope_hold_budget_ms: u64,
}

/// gen3 fleetd/defaults.d/door-notes.json `door.hook_homes`.
const HOOK_HOMES: [&str; 6] = [
    "~/.claude",
    "~/.claude-homes/*",
    "~/.config/orca/claude-profiles/*/home",
    "{fleet_home}/fleet-claude-home",
    "{fleet_home}/_global/seats/*/claude",
    "{fleet_home}/_global/seats/*/instances/*/claude",
];

/// The keys gen3's `fab work gc` read from fab's settings (fabd/workgc.py:55-101, through fleetd/gcloop.py `build`'s
/// `work_setting`: every key but the fleet's own `gc.protected_paths` and per-mount trash keys is fab's).
/// `work.gc_trash_keep` is gen5's own bound and no catalog's key, so it stays the fleet file's.
pub const WORK_GC_FAB_KEYS: [&str; 12] = [
    "work.gc_idle_s",
    "work.gc_landed_idle_s",
    "work.gc_trash_dir",
    "work.gc_per_pass",
    "work.lease_git_timeout_s",
    "work.reap.enabled",
    "work.reap.kinds",
    "work.reap.min_idle_h",
    "work.reap.max_per_pass",
    "work.reap.abandon_days",
    "work.reap.alarm_rooms",
    "work.reflog_only_cap",
];

impl Settings {
    pub fn load(root: &Path) -> Result<Settings, String> {
        Settings::shared_book_holds(root, Settings::read(root)?)
    }

    fn shared_book_holds(root: &Path, settings: Settings) -> Result<Settings, String> {
        fleetd_infra::claimsbook::one_book(root, &settings.chat_dir, &settings.claims_file)?;
        Ok(settings)
    }

    /// The settings one `fab work gc` pass runs under (gen3 fleetd/gcloop.py `build`'s `work_setting`): every key in
    /// [`WORK_GC_FAB_KEYS`] is fab's, read through fab's settings product over `fab_home` (its host override, else its
    /// catalog default: what `fab settings get` answers), and every other key is the fleet's, from `root`'s
    /// settings.json as [`Settings::load`] reads it. So the pass and `fab settings get` never disagree on a work key.
    pub fn load_work_gc(root: &Path, fab_home: &Path) -> Result<Settings, String> {
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let path = root.join("settings.json");
        let mut values: Map<String, Value> = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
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

    /// settings.json parsed, from the stat-keyed cache when the file has not moved.
    fn read(root: &Path) -> Result<Settings, String> {
        use std::os::unix::fs::MetadataExt;
        type Stamp = (u64, u64, u64, i64, i64, i64, i64);
        type CacheEntry = (std::path::PathBuf, Stamp, Settings);
        static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CacheEntry>>> =
            std::sync::OnceLock::new();
        let path = root.join("settings.json");
        let stat = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => {
                let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
                let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
                let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
                Some((stamp, now - changed >= 2.0))
            }
            _ => None,
        };
        let cache = CACHE.get_or_init(Default::default);
        if let Some((stamp, true)) = stat {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
                let st = held[pos].2.clone();
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Ok(st);
            }
        }
        let values: Map<String, Value> = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => fleetd_infra::json::decode(&bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let parsed = Settings::from_values(&values)?;
        if let Some((stamp, true)) = stat {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            held.retain(|(p, _, _)| p != &path);
            while held.len() >= 16 {
                held.remove(0);
            }
            held.push((path, stamp, parsed.clone()));
        }
        Ok(parsed)
    }

    pub fn from_values(v: &Map<String, Value>) -> Result<Settings, String> {
        let ledger_file = text(v, "follow.ledger_file", "follow.jsonl")?;
        if ledger_file.is_empty() || ledger_file.contains('/') || ledger_file.starts_with('.') {
            return Err("follow.ledger_file names a file beneath the state root".into());
        }
        let fleetd_infra::claimsbook::Place { chat_dir, file: claims_file, mode: custody_mode } = fleetd_infra::claimsbook::place(v)?;
        Ok(Settings {
            ledger_file,
            claims_file,
            stalled_prior_art: crate::work::prior_art::Policy::from_values(|key| v.get(key)),
            custody_mode,
            custody_store_file: file_name(v, "custody.store_file", "custody.json")?,
            custody_trust: text(v, "custody.trust", "propose")?,
            actuators_enabled: switch(v, "actuators.enabled", true)?,
            custody_status_limit: count(v, "custody.status_limit", 16, 1, 1000)?,
            custody_status_stale_max_s: number(v, "custody.status_stale_max_s", 120.0, 1.0, 86_400.0)?,
            custody_headroom_floor_pct: number(v, "custody.headroom_floor_pct", 5.0, 0.0, 100.0)?,
            custody_any_project_seats: list(v, "custody.any_project_seats", &[])?,
            capacity_provider_families: list(
                v,
                "capacity.provider_families",
                &["anthropic=claude", "codex=codex", "openai=codex", "devin=devin", "gemini-agy=antigravity"],
            )?,
            custody_lease_grace_s: count(v, "custody.lease_grace_s", 300, 0, 86_400)?,
            override_force_by: match v.get("override.force_by") {
                // gen3 policy(): a list of strings reads its trimmed non-empty entries (an empty list is nobody);
                // anything else — absent, a scalar, a mixed list — is the named default, never an error.
                Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_owned)
                    .collect(),
                _ => crate::override_door::DEFAULT.iter().map(|d| d.to_string()).collect(),
            },
            lease_ttl_s: count(v, "work.lease_ttl_s", 14_400, 60, 604_800)?,
            git_timeout: Duration::from_secs(count(v, "work.lease_git_timeout_s", 60, 1, 600)?),
            retire: Retire {
                git_timeout: Duration::from_secs(count(v, "work.proposal_git_timeout_s", 5, 1, 60)?),
                record_cap: count(v, "work.proposal_record_cap", 4096, 1, 65_536)?,
                output_bytes: count(v, "work.proposal_output_bytes", 1 << 20, 1, 16 << 20)?,
                index_entry_cap: count(v, "work.proposal_index_entry_cap", 1 << 20, 1, 16 << 20)?,
                reflog_cap: count(v, "work.reflog_only_cap", 4096, 1, 200_000)?,
                regenerable: list(v, "work.regenerable_ignored", &["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", "target", "node_modules", ".venv"])?,
                regenerable_suffixes: list(v, "work.regenerable_suffixes", &[".pyc"])?,
                rescue_namespace: text(v, "work.gc_rescue_namespace", "refs/rescue/worktree")?,
                intent_dir: file_name(v, "work.gc_intent_dir", "worktree-retirement")?,
                hold_ttl_s: count(v, "work.peek_hold_ttl_s", 21_600, 300, 604_800)?,
                reason_max: count(v, "work.superseded_reason_max", 256, 1, 4096)? as usize,
            },
            board: Board {
                stale_behind: count(v, "work.stale_behind", 100, 0, 1 << 32)?,
                stale_idle_days: number(v, "work.stale_idle_days", 7.0, 0.0, 36_500.0)?,
                watch_max: count(v, "work.git_watch_max", 262_144, 0, 1 << 24)? as usize,
                kept_for: Duration::from_secs(count(v, "work.git_kept_s", 900, 0, 86_400)?),
                kept_bytes: count(v, "work.git_kept_bytes", 64 << 20, 0, 1 << 34)? as usize,
                inotify_buffer: count(v, "bones.inotify_buffer_bytes", 64 << 10, 4096, 16 << 20)? as usize,
                git_file_bytes: count(v, "work.git_file_bytes", 64 << 20, 0, 1 << 34)? as usize,
                legacy_lock_skew_s: number(v, "work.legacy_lock_skew_s", 2.0, 0.0, 3600.0)?,
                sequence_cap: count(v, "vcs.patch_sequence_cap", 500, 1, 1 << 20)? as usize,
                twin_window: count(v, "vcs.patch_twin_window", 10_000, 1, 1 << 24)? as usize,
                cherry_cap: count(v, "vcs.cherry_range_cap", 500, 1, 1 << 20)? as usize,
                walk_timeout: Duration::from_secs(count(v, "work.trunk_index_timeout_s", 120, 1, 3600)?),
                home_branch_template: text(v, "seats.home_branch_template", "seat/{seat}")?,
                warm_wait: Duration::from_millis(
                    count(v, "tasks.fold_warm_wait_ms", 1000, 0, 600_000)?.min(count(v, "tasks.fold_read_budget_ms", 2000, 100, 600_000)? / 2),
                ),
            },
            show_comment_count: count(v, "follow.show_comment_count", 5, 0, 100)? as usize,
            ledger_seat_projects: list(v, "follow.ledger_seat_projects", &["fleet", "fleet-rebuild", "arc", "fabric"])?,
            archive_trigger_pct: count(v, "tasks.archive_trigger_pct", 85, 10, 99)?,
            record_history_max_rows: count(v, "tasks.record_history_max_rows", 131_072, 1, 1 << 30)? as usize,
            record_history_max_bytes: count(v, "tasks.record_history_max_bytes", 64 << 20, 1, 1 << 40)? as usize,
            task_mirror_homes: list(
                v,
                "task_mirror.homes",
                &["{fleet_home}/_global/seats/*/claude", "{fleet_home}/_global/seats/*/instances/*/claude", "~/.claude"],
            )?,
            task_mirror_write_cap: count(v, "task_mirror.write_cap", 200, 1, 5000)?,
            field_max: count(v, "tasks.field_max", 600, 1, 16_000)? as usize,
            recheck_min_s: count(v, "follow.recheck_min_s", 300, 1, 86_400)?,
            page_retry_s: count(v, "follow.page_retry_s", 600, 10, 86_400)? as f64,
            page_tries: count(v, "follow.page_tries", 3, 1, 20)?,
            priorities: words(v, "tasks.priorities", &["P0", "P1", "P2", "P3"])?,
            rank: Rank {
                labels: list(v, "tasks.labels", &["live-agents", "awaiting-qa", "roadmap"])?,
                unranked_labels: list(v, "tasks.unranked_labels", &["awaiting-qa", "roadmap", "small"])?,
                p0_unstated_rank: text(v, "tasks.p0_unstated_rank", "P1")?,
            },
            lanes: Lanes {
                git_timeout: Duration::from_secs(count(v, "lanes.git_timeout_s", 5, 1, 120)?),
                recent_days: count(v, "lanes.recent_days", 7, 0, 3650)?,
                order_ledger: text(v, "lanes.order_ledger", "lanes-order.jsonl")?,
                order_lock_timeout: Duration::from_secs(count(v, "lanes.order_lock_timeout_s", 10, 0, 120)?),
                order_writers: list(v, "lanes.order_writers", &[])?,
                borrow_read_bytes: count(v, "vcs.borrow_read_bytes", 65_536, 1024, 16 << 20)? as usize,
                share_min: count(v, "project_state.share_min", 0, 0, 100)?,
                share_max: count(v, "project_state.share_max", 100, 0, 100)?,
                team_roles: words(v, "project_state.team_roles", &["lead", "builder", "reviewer", "checker"])?,
            },
            qa_label: text(v, "tasks.qa_label", "awaiting-qa")?,
            strict_close: switch(v, "tasks.strict_close", true)?,
            stale_days: number(v, "tasks.stale_days", 14.0, 0.0, 365.0)?,
            due_move_max_h: number(v, "task.due_move_max_h", 24.0, 0.0, 8760.0)?,
            integrator_seat: text(v, "seats.integrator_seat", "")?,
            exception_priorities: list(v, "bones.goal.ledger_exception_priorities", &["P3"])?,
            // gen3 `defaults.d/gc.json`: the fleet's own trash, the same directory the gc loop uses.
            gc_trash_dir: text(v, "work.gc_trash_dir", "~/.fleet/_global/.state/work-trash")?,
            gc_per_pass: count(v, "work.gc_per_pass", 32, 0, 10_000)? as usize,
            gc_trash_keep: count(v, "work.gc_trash_keep", 256, 0, 1_000_000)? as usize,
            gc_landed_idle_s: count(v, "work.gc_landed_idle_s", 3_600, 0, 30 * 86_400)? as i64,
            gc_idle_s: count(v, "work.gc_idle_s", 259_200, 0, 365 * 86_400)? as i64,
            reap_abandon_days: count(v, "work.reap.abandon_days", 14, 0, 365)?,
            reap_enabled: choice(v, "work.reap.enabled", "on", &["off", "report", "on"])?,
            reap_alarm_rooms: count(v, "work.reap.alarm_rooms", 900, 0, 1_000_000)? as usize,
            reap_kinds: list(v, "work.reap.kinds", &["lane/*", "detached", "pool/*", "xc/*", "review/*", "land/*",
                "inkling-step*/*", "inkling-single/*", "pi-autofold/*", "worktree-agent-*"])?,
            reap_min_idle_h: count(v, "work.reap.min_idle_h", 6, 1, 2160)?,
            reap_max_per_pass: count(v, "work.reap.max_per_pass", 128, 1, 4096)? as usize,
            trash_mount_dir: text(v, "trash.mount_dir", ".fleet-trash")?,
            trash_copy_out_fstypes: list(v, "trash.copy_out_fstypes", &["tmpfs", "ramfs"])?,
            trash_size_audit_every_s: count(v, "trash.size_audit_every_s", 604_800, 0, 31_536_000)?,
            melds_window_h: count(v, "review.melds_window_h", 168, 1, 8760)?,
            ledger: Bounds {
                lock_wait: Duration::from_secs(count(v, "ledger.lock_wait_s", 30, 1, 600)?),
                lock_poll: Duration::from_millis(count(v, "ledger.lock_poll_ms", 5, 1, 1000)?),
                max_row_bytes: count(v, "ledger.max_row_bytes", 64 << 10, 4 << 10, 16 << 20)?
                    as usize,
            },
            asks_file: file_name(v, "owner.asks_file", "owner-asks.jsonl")?,
            decisions_file: file_name(v, "owner.decisions_file", "owner-decisions.jsonl")?,
            owner_names: list(v, "chat.owner_names", &[])?,
            needs_command_words: list(v, "asks.needs_command_words", &NEEDS_COMMAND_WORDS)?,
            needs_command_verbs: list(v, "asks.needs_command_verbs", &NEEDS_COMMAND_VERBS)?,
            citations: switch(v, "owner_asks.enabled", true)?,
            citation_due_h: count(v, "owner_asks.update_due_h", 24, 1, 8760)?,
            max_options: count(v, "decide.max_options", 9, 2, 50)? as usize,
            decide_room: text(v, "decide.room", "fleet")?,
            push_retry_s: count(v, "decide.push_retry_s", 300, 1, 86_400)?,
            chat_dir,
            notice_file: file_name(v, "away.notice_file", "owner-notice")?,
            notice_max: count(v, "away.notice_max", 240, 1, 65_536)? as usize,
            notice_read_bytes: count(v, "away.notice_read_bytes", 8192, 1024, 1 << 20)? as usize,
            prompt_door_prefix: text(v, "away.prompt_door_prefix", "owner-prompt:")?,
            whoami_dir: file_name(v, "owner.whoami_dir", "know-your-user")?,
            report_items: count(v, "follow.report_items", 12, 1, 200)? as usize,
            quiet_roots: list(v, "follow.quiet_roots", &[])?,
            hook_homes: list(v, "door.hook_homes", &HOOK_HOMES)?,
            turn_marker: text(v, "away.turn_marker", ".")?,
            ending_max_chars: count(v, "away.ending_max_chars", 170, 1, 1 << 20)? as usize,
            census_max_scan_bytes: count(
                v,
                "away.census_max_scan_bytes",
                1 << 32,
                1 << 20,
                1 << 40,
            )?,
            quiet_probe_bytes: count(v, "follow.quiet_probe_bytes", 1 << 20, 4096, 1 << 30)?,
            quiet_probe_lines: count(v, "follow.quiet_probe_lines", 64, 1, 4096)? as usize,
            report_since_s: count(v, "follow.report_since_s", 86_400, 60, 31_536_000)?,
            check_inputs_max: count(v, "follow.check_inputs_max", 8, 0, 64)? as usize,
            goalloop: Goalloop {
                run_argv: words(v, "goalloop.run_argv", &["fab", "run", "--repo", "{repo}", "{input}", "--", "sh", "-c", "{cmd}"])?,
                check_timeout_s: count(v, "goalloop.check_timeout_s", 1800, 10, 86_400)?,
                raise_ratio: number(v, "goalloop.raise_ratio", 0.9, 0.1, 1.0)?,
                input_head_bytes: count(v, "goalloop.input_head_bytes", 16 << 20, 4096, 256 << 20)?,
                stage_dir: under_root(v, "goalloop.stage_dir", "goalloop-stage")?,
                metric_marker: text(v, "goalloop.metric_marker", "GOAL_METRIC=")?,
            },
            places_projects: list(v, "places.projects", &[])?,
            places_briefs: list(v, "places.briefs", &[])?,
            strong_families: list(v, "places.strong_families", &["claude", "codex"])?,
            places_ledger_file: file_name(v, "places.ledger_file", "places.jsonl")?,
            places_placer_role: text(v, "places.placer_role", "seat-manager")?,
            places_book_refusals: count(v, "places.book_refusals", 40, 1, 1000)? as usize,
            lanecap_claim_tip_after_s: count(
                v,
                "bones.lanecap.claim_tip_after_s",
                7200,
                600,
                86_400,
            )?,
            lanecap_alert_repeat_s: count(v, "bones.lanecap.alert_repeat_s", 3600, 60, 86_400)?,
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
            union_ledger: beneath(v, "tasks.union_ledger", "_global/tasks.jsonl")?,
            union_routes: beneath(v, "tasks.union_routes", "_global/ledger-routes.json")?,
            union_checkpoint_s: count(v, "tasks.fold_checkpoint_s", 300, 1, 86_400)?,
            union_checkpoint_tail_bytes: count(v, "tasks.fold_checkpoint_tail_bytes", 32 << 20, 0, 16 << 30)?,
            stale_sweep: switch(v, "stale.sweep", true)?,
            stale_untouched_after_s: count(v, "stale.untouched_after_s", 259_200, 3600, 2_592_000)?,
            stale_repropose_s: count(v, "stale.repropose_s", 86_400, 3600, 2_592_000)?,
            stale_file: text(v, "stale.file", "{global}/.state/stale/sweep.json")?,
            alerts_room: text(v, "chat.alerts_room", "alerts")?,
            pause_registry_file: file_name(v, "pause.registry_file", "pauses.jsonl")?,
            pause_default_due_h: count(v, "pause.default_due_h", 24, 1, 720)?,
            pause_max_due_h: count(v, "pause.max_due_h", 336, 1, 8760)?,
            health_read_max_bytes: count(v, "health.read_max_bytes", 1_048_576, 1, 16_777_216)?,
            commit_proof_lane_repos: list(v, "tasks.commit_proof.lane_repos", &[])?,
            identity_scope_hold_budget_ms: count(v, "fleetd.identity_scope_hold_budget_ms", 1000, 100, 30_000)?,
        })
    }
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

/// A relative directory beneath the state root (gen3 `under_state_root`).
fn under_root(v: &Map<String, Value>, key: &str, default: &str) -> Result<String, String> {
    // gen3 fleetd/defaults.d/fleetd.json `fleetd.chat_dir`: an override that would leave the root reads as the default.
    let dir = text(v, key, default)?;
    if dir.is_empty() || dir.starts_with('/') || dir.split('/').any(|p| p == "..") {
        return Ok(default.to_owned());
    }
    Ok(dir)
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

pub(crate) fn text(v: &Map<String, Value>, key: &str, default: &str) -> Result<String, String> {
    match v.get(key) {
        None => Ok(default.to_owned()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(_) => Err(format!("{key} wants text")),
    }
}

fn choice(v: &Map<String, Value>, key: &str, default: &str, allowed: &[&str]) -> Result<String, String> {
    let val = text(v, key, default)?;
    if allowed.contains(&val.as_str()) {
        Ok(val)
    } else {
        Err(format!("{key} wants one of {}", allowed.join(", ")))
    }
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

    fn root_with(tag: &str, settings: &str, gen3_book: bool) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("gen5-settings-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::write(root.join("settings.json"), settings).unwrap();
        if gen3_book {
            std::fs::write(root.join("chat/.claims.json"), b"{}\n").unwrap();
        }
        root
    }

    /// Mixed mode (gen3's book at `<chat>/.claims.json` in use) refuses the old-path override, naming the setting, rather
    /// than open a second book beside the one gen3 writes. RED before: the override was taken, two books, split custody.
    #[test]
    fn the_old_path_override_is_refused_beside_gen3s_book() {
        let root = root_with("mixed", r#"{"custody.claims_file": ".claims.json"}"#, true);
        let why = Settings::load(&root).expect_err("a second book was opened beside gen3's");
        assert!(why.contains("custody.claims_file"), "{why}");
        // Declaring standalone does not make a root that holds gen3's book standalone.
        let declared = root_with("declared", r#"{"custody.claims_file": ".claims.json", "custody.mode": "standalone"}"#, true);
        let why = Settings::load(&declared).expect_err("a declared standalone root beside gen3's book opened a second one");
        assert!(why.contains("in use"), "{why}");
    }

    /// The decisive fixture (fleet-codex 5b3f9c3e): a fresh mixed root before gen3's first claim has no book at gen3's path,
    /// and that absence is not standalone. With no positive custody.mode the override is refused, so the first gen5 claim
    /// cannot open a book gen3 will never read. Before this cure, absence was read as standalone and the override was taken.
    #[test]
    fn a_fresh_mixed_root_with_no_book_yet_refuses_the_override() {
        let root = root_with("fresh-mixed", r#"{"custody.claims_file": ".claims.json"}"#, false);
        let why = Settings::load(&root).expect_err("absence of gen3's book was taken as standalone");
        assert!(why.contains("custody.mode"), "{why}");
        let bad = root_with("bad-mode", r#"{"custody.mode": "solo"}"#, false);
        assert!(Settings::load(&bad).expect_err("an unknown mode was taken").contains("custody.mode"));
    }

    /// A root that declares standalone, with no book at gen3's path, keeps the old location: the rollback.
    #[test]
    fn the_old_path_override_holds_on_a_standalone_root() {
        let root = root_with("standalone", r#"{"custody.claims_file": ".claims.json", "custody.mode": "standalone"}"#, false);
        assert_eq!(Settings::load(&root).unwrap().claims_file, ".claims.json");
        let shared = root_with("default", "{}", true);
        assert_eq!(Settings::load(&shared).unwrap().claims_file, "chat/.claims.json");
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
}
