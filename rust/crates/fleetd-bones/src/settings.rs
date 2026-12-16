//! Duty 5's settings: every bound the clock runs under, each with its named default, read from the state root's flat
//! `settings.json` (gen3's override file, `{key: value}`), the file the front reads its own keys from. DECISIONS.md in the plan home: no
//! hardcodes. Duty 11 owns the settings engine; until it lands this reads its own keys, a key the file does not name
//! takes the default below, and a value of the wrong type or out of range refuses the start.

use serde_json::{Map, Value};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
enum Kind {
    Count { default: u64, min: u64, max: u64 },
    Number { default: f64, min: f64, max: f64 },
    File { default: &'static str },
    Bool { default: bool },
    Words { default: &'static [&'static str] },
    /// One path component (a cgroup's name): relative, no `..`, no separator.
    Name { default: &'static str },
    /// A whole number stored as text in the catalog (e.g. `servicetier.slice_cpu_weight`: `"100"`) or JSON integer.
    TextCount { default: u64, min: u64, max: u64 },
    Text { default: &'static str },
}

struct Spec {
    key: &'static str,
    kind: Kind,
}

/// Gen3's key and default where gen3 had one (fleetd/defaults.d/bones.json); the rest are new with the event clock.
const SPECS: &[Spec] = &[
    // gen3: How many recent events the kernel keeps in memory for `fleet q events`.
    Spec {
        key: "bones.ring_events",
        kind: Kind::Count {
            default: 2000,
            min: 10,
            max: 1_000_000,
        },
    },
    // gen3: days a closed obligation stays listed (`fleet q obligations --all`) before it is pruned.
    Spec {
        key: "bones.retain_days",
        kind: Kind::Count {
            default: 7,
            min: 1,
            max: 90,
        },
    },
    // docs/duty5-bones.md rule 8: the clock's CPU at rest, as a share of one core, that the staging check holds it under.
    Spec {
        key: "bones.rest_cpu_budget_pct",
        kind: Kind::Number {
            default: 1.0,
            min: 0.0,
            max: 100.0,
        },
    },
    // Rule 8: the idle window the rest budget is judged over.
    Spec {
        key: "bones.rest_window_s",
        kind: Kind::Number {
            default: 600.0,
            min: 1.0,
            max: 86_400.0,
        },
    },
    // gen3 `Kernel.q` wait_s: the longest a `fleet q` read waits for a job that is running; past it rc 4, nothing read.
    Spec {
        key: "bones.q_wait_s",
        kind: Kind::Number {
            default: 10.0,
            min: 0.0,
            max: 600.0,
        },
    },
    // gen3 `fleet q clock --top`'s default (a literal 25 there).
    Spec {
        key: "bones.clock_top",
        kind: Kind::Count {
            default: 25,
            min: 1,
            max: 100_000,
        },
    },
    // gen3 `fleet q events` shows the newest 200 (a literal there).
    Spec {
        key: "bones.events_shown",
        kind: Kind::Count {
            default: 200,
            min: 1,
            max: 1_000_000,
        },
    },
    // gen3 `_short`: an event's data is cut to 160 characters on its line (a literal there).
    Spec {
        key: "bones.event_data_chars",
        kind: Kind::Count {
            default: 160,
            min: 16,
            max: 65_536,
        },
    },
    // Rule 4: the most one ledger input hands its job in one run; the rest comes on the next run.
    Spec {
        key: "bones.ledger_read_max_bytes",
        kind: Kind::Count {
            default: 4 << 20,
            min: 4096,
            max: 1 << 30,
        },
    },
    // gen3 (fleetd/defaults.d/bones.json, kernel.py `_job`/`over_budget`, hotfix d20fc3bdaf44): seconds one job of a
    // pass may hold the clock before a body that walks many items stops between two and answers `more`, to be run
    // again at the clock's next turn (`Ctx::job_budget_until`, `Ctx::more`). 0 is no budget; read at each job.
    Spec {
        key: "bones.job_budget_s",
        kind: Kind::Number {
            default: 30.0,
            min: 0.0,
            max: 3600.0,
        },
    },
    // One read of the inotify queue.
    Spec {
        key: "bones.inotify_buffer_bytes",
        kind: Kind::Count {
            default: 64 << 10,
            min: 4096,
            max: 16 << 20,
        },
    },
    // gen3 jobsread READ_TIMEOUT_S: the one systemctl read `fleet jobs` takes.
    Spec {
        key: "bones.units_read_timeout_s",
        kind: Kind::Number {
            default: 5.0,
            min: 0.1,
            max: 600.0,
        },
    },
    // gen3 `<fleet global>/.state/bones-outcomes.jsonl`: the remedy outcome record, beneath the state root.
    Spec {
        key: "bones.outcomes_file",
        kind: Kind::File {
            default: ".state/bones-outcomes.jsonl",
        },
    },
    // How long one outcome-row append waits on another writer of the record, and its retry step (a remedy's effect has
    // happened; its row must land).
    Spec {
        key: "bones.outcomes_lock_wait_s",
        kind: Kind::Number {
            default: 5.0,
            min: 0.01,
            max: 600.0,
        },
    },
    Spec {
        key: "bones.outcomes_lock_poll_s",
        kind: Kind::Number {
            default: 0.01,
            min: 0.001,
            max: 10.0,
        },
    },
    // gen3 (fleetd/defaults.d/bones.json; gen 1's BNW_LIVE_MAX_MIN): minutes a row marked with a bnw-override ref may stay
    // owed (open, not live, waiting on nothing open) before it reads RED and its holder is woken once (bnw.rs).
    Spec {
        key: "bones.bnw.live_max_min",
        kind: Kind::Count {
            default: 60,
            min: 1,
            max: 10_080,
        },
    },
    // New in gen5: the owed rows' first-observed instants, beneath the state root, so a restart keeps each window.
    Spec {
        key: "bones.bnw.owed_file",
        kind: Kind::File {
            default: ".state/bones-bnw-owed.json",
        },
    },
    // New in gen5 (gen3 recorded an undelivered wake as done): seconds before an undelivered bnw wake is tried again.
    Spec {
        key: "bones.bnw.wake_retry_s",
        kind: Kind::Number {
            default: 300.0,
            min: 1.0,
            max: 86_400.0,
        },
    },
    // The hub layer's task births (stack_pass/births.rs), read at each look: gen3 fleetd/defaults.d/bones.json at
    // a8e73dcfbc (hotfix 101e0cb2e15f, 673018347891), its keys, defaults and bounds; stack.look_s (the look's, below)
    // sizes the ring.
    Spec { key: "stack.hub.births_per_s_bar", kind: Kind::Number { default: 150.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_window_s", kind: Kind::Count { default: 300, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.births_storm_per_s", kind: Kind::Number { default: 400.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_storm_s", kind: Kind::Count { default: 120, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_gap_s", kind: Kind::Count { default: 90, min: 1, max: 86_400 } },
    Spec { key: "stack.hub.births_slice_s", kind: Kind::Number { default: 1.0, min: 0.0, max: 10.0 } },
    Spec { key: "stack.hub.births_poll_ms", kind: Kind::Number { default: 10.0, min: 1.0, max: 1000.0 } },
    Spec { key: "stack.hub.births_slice_cpu_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 10_000.0 } },
    Spec { key: "stack.hub.births_top", kind: Kind::Count { default: 3, min: 1, max: 20 } },
    // The rise over the trailing hour (stack_pass/rise.rs; gap-hub-load-pages-fork-rate.json, ported from example-project's
    // runaway-reaper HUB_FORK at 9a7387736d: twice the trailing-hour mean, two adjacent minutes).
    Spec { key: "stack.hub.births_rise_x", kind: Kind::Number { default: 2.0, min: 0.0, max: 1000.0 } },
    Spec { key: "stack.hub.births_rise_minutes", kind: Kind::Count { default: 2, min: 1, max: 60 } },
    Spec { key: "stack.hub.births_rise_trailing_min", kind: Kind::Count { default: 60, min: 2, max: 1440 } },
    Spec { key: "stack.hub.births_rise_cores_floor", kind: Kind::Number { default: 1.0, min: 0.0, max: 1024.0 } },
    // The seat bar (stack_pass/births.rs), gen3 fleetd/defaults.d/bones.json at bcf19ae19142.
    Spec { key: "stack.hub.births_seat_bar_per_s", kind: Kind::Number { default: 100.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_seat_window_s", kind: Kind::Count { default: 60, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_seat_stop", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hub.births_seat_stop_s", kind: Kind::Count { default: 180, min: 0, max: 86_400 } },
    Spec {
        key: "stack.hub.births_seat_spare",
        kind: Kind::Words {
            default: &[
                "*fleetd*", "*fabd*", "*orca*", "*Orca*", "claude*", "codex*", "node", "agy*", "opencode*",
                "devin*", "cursor*", "gemini*", "pi", "systemd*", "sshd*", "tmux*",
            ],
        },
    },
    Spec {
        key: "stack.hub.births_seat_cure",
        kind: Kind::Text { default: "batch it: one git cat-file --batch / one git log, or run it on fab" },
    },
    // gen3 (fleetd/defaults.d/bones.json): minutes a land-conflict DM to a lane's author may stand unanswered before its
    // obligation breaches (conflict.rs `conflict-unanswered`).
    Spec {
        key: "bones.conflict.unanswered_min",
        kind: Kind::Count {
            default: 720,
            min: 1,
            max: 10_080,
        },
    },
    // New in gen5: seconds a deferred source re-asks its resolution while unbound (gen3 retried every pass, bones.poll_s).
    Spec {
        key: "bones.deferred_retry_s",
        kind: Kind::Number {
            default: 60.0,
            min: 1.0,
            max: 86_400.0,
        },
    },
    // New in gen5 (12-06, fleet-seats-expert's idle-wake finding): the directory, relative to the fleet global dir, the
    // conflict latch's unbound re-ask watches — the front's own state root (`fleetd-front`) by default, never the
    // shared fleet home, whose unrelated writes woke `conflict-latch` while idle. The front joins it under the global
    // dir; the File inputs and the deferred_retry re-ask carry resolution either way.
    Spec {
        key: "bones.conflict.unbound_dir",
        kind: Kind::File { default: "fleetd-front" },
    },
    // gen3 (fleetd/defaults.d/bones.json): whether the kernel mounts self-healing's sources, read at start. Duty 5's ledger
    // tails of the rule labels, the inject ledger and the four loop records ride it (tails.rs), as gen3's heal.mount does.
    Spec {
        key: "heal.enabled",
        kind: Kind::Bool { default: true },
    },
    // gen3: days of rule labels and pinned fires the self-healing tails decode; older rows decode to nothing.
    Spec {
        key: "heal.window_days",
        kind: Kind::Number {
            default: 7.0,
            min: 0.04,
            max: 90.0,
        },
    },
    // gen3 heal.* (fleetd/defaults.d/bones.json, each at its shipped default and bounds), read by `fleet q heal` and the
    // self-healing subscriptions (heal.rs, heal/mount.rs): the thresholds that judge a check, rule, refusal or the pinned
    // lane unearned or not measurable, the drift bar, the land cost trend, and where and how often the obligations go.
    Spec { key: "heal.check.drift_fires", kind: Kind::Count { default: 3, min: 1, max: 100_000 } },
    Spec { key: "heal.check.real_max", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    Spec { key: "heal.rule.min_fires", kind: Kind::Count { default: 5, min: 1, max: 1_000_000 } },
    Spec { key: "heal.rule.legit_share", kind: Kind::Number { default: 1.0, min: 0.0, max: 1.0 } },
    Spec { key: "heal.refusal.min_fires", kind: Kind::Count { default: 5, min: 1, max: 1_000_000 } },
    Spec { key: "heal.refusal.legit_share", kind: Kind::Number { default: 0.5, min: 0.0, max: 1.0 } },
    Spec { key: "heal.pinned.overflow_share", kind: Kind::Number { default: 0.05, min: 0.0, max: 1.0 } },
    Spec { key: "heal.drift_bar.fires", kind: Kind::Count { default: 2, min: 1, max: 100_000 } },
    Spec { key: "heal.drift_bar.window_days", kind: Kind::Number { default: 7.0, min: 0.04, max: 90.0 } },
    Spec { key: "heal.drift_bar.page_retry_s", kind: Kind::Count { default: 300, min: 10, max: 86_400 } },
    Spec { key: "heal.stake_lands", kind: Kind::Count { default: 20, min: 1, max: 1000 } },
    Spec { key: "heal.max_open", kind: Kind::Count { default: 10, min: 0, max: 1000 } },
    Spec { key: "heal.answer_hours", kind: Kind::Number { default: 24.0, min: 0.1, max: 720.0 } },
    // Empty: the lead the front binds (gen3 reads the trunk keeper's escalation seat there).
    Spec { key: "heal.lead_seat", kind: Kind::Text { default: "" } },
    // gen3 fleetd/defaults.d/bones.json heal.* the presence reader and keeper-logs source read (heal/sources.rs,
    // heal/keeperlogs.rs): a judge log's settle time, the fix-classification path globs and the refusal-search pathspecs.
    Spec { key: "heal.log_settle_s", kind: Kind::Count { default: 120, min: 0, max: 86_400 } },
    Spec {
        key: "heal.drift_paths",
        kind: Kind::Words {
            default: &["tests/*", "gateaudits.json", "gateaudits.d/*", "fleetd/pieces.json", "fleetd/authority_keys.json", "docs/port-census.json", "*allow*", "*.md"],
        },
    },
    Spec {
        key: "heal.product_paths",
        kind: Kind::Words {
            default: &["fleetd/*", "fabd/*", "land/*", "client/*", "bin/*", "scripts/*", "culture/*", "entry-points/*", "export/*", "keysig.py", "routes.json"],
        },
    },
    Spec {
        key: "heal.guard_source_paths",
        kind: Kind::Words { default: &["*.py", "*.go", ":(exclude)tests/**", ":(exclude)staging/**", ":(exclude)*_test.go"] },
    },
    // New in gen5 (gen3 d20fc3bdaf44 has no switch; its tests pump a kernel that never started the look clock): whether
    // the jobs the ledger puts on the look clock (`"clock": "look"`, the stack's hub and fab looks) run on a thread of
    // their own. Off is the rollback: they run on the one clock, queued behind its other jobs, as before the look clock.
    Spec {
        key: "bones.look_clock",
        kind: Kind::Bool { default: true },
    },
    // New in gen5: whether a clock the front starts (`Bones::start_held`) holds every run (a mount's start run, a
    // deadline, a change) until the front serves (`Duty::serving`). A mount waits on the clock's answer, and the clock
    // answers only between runs, so with it off every mount after an at-start pass waits that pass's whole first run, and
    // on the hub estate the socket bound past 75 s (12-06). Off is the rollback: runs start as each job mounts.
    Spec {
        key: "bones.hold_runs_until_serving",
        kind: Kind::Bool { default: true },
    },
    // gen3: the release journal's actions that flip this fleet's release, read by the `release` tail as release.flipped.
    Spec {
        key: "bones.release.flip_actions",
        kind: Kind::Words {
            default: &["flip-intent", "deploy", "rollback"],
        },
    },
    // The stack look's keys (stack_pass/look.rs), read at each look, never at start: gen3 fleetd/defaults.d/bones.json
    // stack.* and slice-limits.json box_weight.*, with gen3's defaults and bounds.
    Spec { key: "stack.look_s", kind: Kind::Count { default: 30, min: 5, max: 3600 } },
    Spec { key: "servicetier.slice_cpu_weight", kind: Kind::TextCount { default: 100, min: 1, max: 10_000 } },
    Spec { key: "stack.hub.resident_slice", kind: Kind::Name { default: "fleet.slice" } },
    Spec { key: "stack.hub.resident_units", kind: Kind::Words { default: &["fleet-fleetd-*.service"] } },
    Spec { key: "stack.hub.resident_read_window_s", kind: Kind::Count { default: 600, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.resident_read_mbps", kind: Kind::Number { default: 2.0, min: 0.0, max: 100_000.0 } },
    Spec { key: "stack.hub.resident_write_mbps", kind: Kind::Number { default: 2.0, min: 0.0, max: 100_000.0 } },
    Spec { key: "stack.hub.resident_growth_window_s", kind: Kind::Count { default: 3600, min: 300, max: 604_800 } },
    Spec { key: "stack.hub.resident_growth_min_s", kind: Kind::Count { default: 900, min: 60, max: 604_800 } },
    Spec { key: "stack.hub.resident_growth_floor_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.resident_growth_mb_h", kind: Kind::Number { default: 200.0, min: 0.0, max: 1_000_000.0 } },
    // Gen3 dc326d1ec627: seconds of kernel age before a resident process's memory growth is judged (0 judges from start).
    Spec { key: "stack.hub.resident_growth_warmup_s", kind: Kind::Count { default: 1800, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.call_cores_pct", kind: Kind::Number { default: 50.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.hub.call_walk", kind: Kind::Bool { default: true } },
    // The outside-in front health reads (stack_pass/acceptq.rs, deadlines.rs; gen3 fleetd/defaults.d/bones.json
    // stack.hub.accept_*/deadline_*, hotfix 6b1d8bf74fa0).
    // fleetd-rs.sock (the gen3 rust-sole front's socket) left the default with the gen3 archive 12-12: nothing in
    // gen5 binds it (measured on the hub 12-12: the one listener under the front's run dir is fleetd.sock, which
    // fleetd-seat.sock symlinks to), so naming it read a permanent "no listener" row.
    Spec { key: "stack.hub.accept_sockets", kind: Kind::Words { default: &["fleetd.sock", "fleetd-seat.sock"] } },
    Spec { key: "stack.hub.accept_queue_floor", kind: Kind::Count { default: 100, min: 0, max: 1_000_000 } },
    Spec { key: "stack.hub.accept_trend_s", kind: Kind::Count { default: 30, min: 1, max: 3600 } },
    Spec { key: "stack.hub.accept_start_grace_s", kind: Kind::Count { default: 120, min: 0, max: 3600 } },
    Spec { key: "stack.hub.deadline_window_s", kind: Kind::Count { default: 600, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.deadline_share_pct", kind: Kind::Number { default: 5.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.deadline_min_count", kind: Kind::Count { default: 3, min: 1, max: 100_000 } },
    Spec { key: "front.attempt_age_max_s", kind: Kind::Number { default: 1800.0, min: 1.0, max: 86_400.0 } },
    // The hub layer's bars and readers (gen3 stack.py `sample_hub`, `hub_items`; stack_pass/hub.rs).
    Spec { key: "bones.cost.window_s", kind: Kind::Count { default: 600, min: 60, max: 86_400 } },
    // gen5's own: an obligation family is judged on cost per call from this many calls in the window.
    Spec { key: "bones.cost.family_calls", kind: Kind::Count { default: 3, min: 1, max: 1000 } },
    Spec { key: "bones.cost.share_pct", kind: Kind::Number { default: 5.0, min: 0.1, max: 100.0 } },
    Spec { key: "stack.hub.load_per_core", kind: Kind::Number { default: 1.5, min: 0.1, max: 100.0 } },
    Spec { key: "stack.hub.psi_cpu_pct", kind: Kind::Number { default: 40.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.psi_memory_pct", kind: Kind::Number { default: 20.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.mem_available_min_pct", kind: Kind::Number { default: 10.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.disk_free_min_pct", kind: Kind::Number { default: 8.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.inodes_free_min_pct", kind: Kind::Number { default: 10.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.hook_p99_ms", kind: Kind::Number { default: 1000.0, min: 1.0, max: 600_000.0 } },
    Spec { key: "stack.hub.disk_paths", kind: Kind::Words { default: &["/", "~"] } },
    Spec { key: "stack.hub.hook_start_grace_s", kind: Kind::Number { default: 420.0, min: 0.0, max: 3600.0 } },
    Spec { key: "stack.hub.hook_min_calls", kind: Kind::Count { default: 100, min: 100, max: 512 } },
    Spec { key: "hub.dead_trigger_ignore", kind: Kind::Words { default: &[] } },
    Spec { key: "stack.hub.store_open_steps_max_pct", kind: Kind::Number { default: 50.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.hub.store_pages_max_pct", kind: Kind::Number { default: 80.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.hub.pass_stale_multiple", kind: Kind::Number { default: 2.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.hub.page_p50_ms", kind: Kind::Number { default: 100.0, min: 1.0, max: 600_000.0 } },
    Spec { key: "stack.hub.page_p95_ms", kind: Kind::Number { default: 250.0, min: 1.0, max: 600_000.0 } },
    Spec { key: "stack.hub.page_min_draws", kind: Kind::Count { default: 20, min: 1, max: 256 } },
    // Discard/fstrim guard (gen3 fleetd/bones/discards.py; stack_pass/hub.rs + work_passes/checks.rs).
    Spec { key: "stack.hub.discard_guard_enabled", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hub.discard_sustained_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.discard_psi_pct", kind: Kind::Number { default: 30.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.fstrim_sustained_s", kind: Kind::Count { default: 600, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.discard_probe_timeout_s", kind: Kind::Count { default: 3, min: 1, max: 30 } },
    Spec { key: "stack.hook_recent_window_s", kind: Kind::Count { default: 900, min: 60, max: 7200 } },
    Spec { key: "stack.hook_recent_min_calls", kind: Kind::Count { default: 100, min: 100, max: 100_000 } },
    // Desktop-stall receipt hub readings (`timer-wake p99`, `keystroke echo`; stack_pass/stall.rs).
    Spec { key: "bones.goal.stall_receipt_file", kind: Kind::Text { default: "staging/desktop-stall-1108-full.json" } },
    Spec { key: "stack.hub.stall_run_max_age_s", kind: Kind::Count { default: 604_800, min: 60, max: 31_536_000 } },
    Spec { key: "stack.hub.stall_runs_judged", kind: Kind::Count { default: 4, min: 1, max: 64 } },
    Spec { key: "stack.hub.timer_wake_p99_ms", kind: Kind::Number { default: 2.0, min: 0.1, max: 10_000.0 } },
    Spec { key: "stack.hub.timer_wake_max_ms", kind: Kind::Number { default: 16.7, min: 0.1, max: 60_000.0 } },
    Spec { key: "stack.hub.echo_p99_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 60_000.0 } },
    Spec { key: "stack.hub.echo_tail_ms", kind: Kind::Number { default: 100.0, min: 1.0, max: 60_000.0 } },
    Spec { key: "stack.hub.echo_tail_trips_max", kind: Kind::Count { default: 10, min: 0, max: 100_000 } },
    Spec { key: "stack.hub.echo_hard_max_ms", kind: Kind::Number { default: 250.0, min: 1.0, max: 60_000.0 } },
    // The bars of the layers above the hub (gen3 stack.py `fab_items`, `land_items`, `live_items`, `routes_items`).
    Spec { key: "stack.fab_max_age_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.fab.min_up_pct", kind: Kind::Number { default: 75.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.fab.queue_wait_max_min", kind: Kind::Number { default: 10.0, min: 0.0, max: 10_080.0 } },
    Spec { key: "stack.fab.disk_fill_max_pct", kind: Kind::Number { default: 95.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.fab.infra_fail_max_pct", kind: Kind::Number { default: 10.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.land.red_max_min", kind: Kind::Number { default: 30.0, min: 0.0, max: 10_080.0 } },
    Spec { key: "stack.land.verdict_max_min", kind: Kind::Number { default: 120.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.land.p50_max_min", kind: Kind::Number { default: 60.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.live.max_behind_min", kind: Kind::Number { default: 240.0, min: 1.0, max: 100_000.0 } },
    Spec { key: "stack.routes.max_old", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    // The layers look's readers and the bars of its gen5 readings (stack_pass/layers.rs): gen3's stack-fab look keys, then
    // the fab, land and work items gen5 reads beside gen3's.
    Spec { key: "stack.fab_look_s", kind: Kind::Count { default: 60, min: 10, max: 3600 } },
    Spec { key: "stack.fab_timeout_s", kind: Kind::Count { default: 10, min: 1, max: 120 } },
    Spec { key: "stack.fab.capacity_argv", kind: Kind::Words { default: &["fab", "capacity", "--json"] } },
    Spec { key: "stack.fab.held_cores_max_pct", kind: Kind::Number { default: 25.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.fab.idle_claimed_max_pct", kind: Kind::Number { default: 90.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.land.oldest_wait_max_min", kind: Kind::Number { default: 120.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.land.bounce_max_pct", kind: Kind::Number { default: 50.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.land.bounce_min_answers", kind: Kind::Count { default: 6, min: 1, max: 100_000 } },
    Spec { key: "stack.land.window_h", kind: Kind::Count { default: 6, min: 1, max: 24 } },
    Spec { key: "stack.land.no_land_max_min", kind: Kind::Number { default: 30.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.work.abandoned_after_h", kind: Kind::Number { default: 24.0, min: 1.0, max: 8760.0 } },
    Spec { key: "stack.work.abandoned_max", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    Spec { key: "stack.work.census_max_age_h", kind: Kind::Number { default: 24.0, min: 1.0, max: 8760.0 } },
    Spec { key: "stack.work.lane_refs", kind: Kind::Words { default: &["refs/remotes/origin/lane/"] } },
    // gen3 fleetd/bones/andon.py: the hook-regression stop judged on each hub look (look.rs, health_passes::andon).
    Spec { key: "stack.andon.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "stack.andon.readings", kind: Kind::Count { default: 20, min: 1, max: 2880 } },
    Spec { key: "stack.andon.lift_s", kind: Kind::Count { default: 60, min: 1, max: 300 } },
    Spec { key: "stack.andon.rooms", kind: Kind::Words { default: &["seats"] } },
    Spec { key: "stack.andon.exempt_seats", kind: Kind::Words { default: &[] } },
    Spec { key: "seats.integrator_seat", kind: Kind::Text { default: "" } },
    Spec { key: "box_weight.pane_slices", kind: Kind::Words { default: &["orca_ptys_*.slice=1"] } },
    Spec { key: "box_weight.weight", kind: Kind::Count { default: 40, min: 1, max: 100 } },
    Spec { key: "box_weight.pane_memory_high_gb", kind: Kind::Count { default: 32, min: 0, max: 1024 } },
    Spec { key: "box_weight.pane_watch", kind: Kind::Bool { default: true } },
    Spec { key: "box_weight.pane_pass_s", kind: Kind::Count { default: 5, min: 1, max: 60 } },
    Spec { key: "box_weight.tool_scopes", kind: Kind::Words { default: &["fleet-call-*.scope", "fleet-escape-run-*.scope"] } },
    Spec { key: "box_weight.tool_memory_high_mb", kind: Kind::Count { default: 2048, min: 0, max: 1_048_576 } },
    Spec { key: "box_weight.tool_io_weight", kind: Kind::Count { default: 1, min: 0, max: 10_000 } },
    Spec { key: "box_weight.tool_watch", kind: Kind::Bool { default: true } },
    Spec { key: "box_weight.tool_pass_s", kind: Kind::Count { default: 5, min: 1, max: 60 } },
    // gen3 fleetd/bones/afterloss.py: afterloss.rs.
    Spec { key: "bones.afteronly.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.afteronly.sample_s", kind: Kind::Count { default: 60, min: 15, max: 3600 } },
    Spec { key: "bones.afteronly.page_seat", kind: Kind::Text { default: "" } },
    Spec { key: "bones.afteronly.clear_after_s", kind: Kind::Count { default: 1800, min: 0, max: 86_400 } },
    Spec { key: "incidents.lead_seat", kind: Kind::Text { default: "" } },
    // gen3 fleetd/bones/pressure.py (the cores arm on gen 1's keys, the memory ring): pressure.rs.
    Spec { key: "bones.pressure.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.pressure.memory_sample_s", kind: Kind::Count { default: 10, min: 1, max: 600 } },
    Spec { key: "bones.pressure.memory_ring_h", kind: Kind::Count { default: 6, min: 1, max: 168 } },
    Spec { key: "bones.pressure.memory_ring_max_bytes", kind: Kind::Count { default: 2_097_152, min: 65_536, max: 268_435_456 } },
    Spec { key: "bones.pressure.memory_ring_trim_to_pct", kind: Kind::Count { default: 75, min: 10, max: 99 } },
    Spec { key: "bones.pressure.memory_top", kind: Kind::Count { default: 5, min: 0, max: 50 } },
    Spec { key: "pressurewatch.cores_enabled", kind: Kind::Bool { default: true } },
    Spec { key: "pressurewatch.cores_busy_pct", kind: Kind::Number { default: 95.0, min: 50.0, max: 100.0 } },
    Spec { key: "pressurewatch.cores_sustain_s", kind: Kind::Count { default: 30, min: 5, max: 600 } },
    Spec { key: "pressurewatch.cores_sample_s", kind: Kind::Number { default: 5.0, min: 1.0, max: 30.0 } },
    Spec { key: "pressurewatch.cores_clear_pct", kind: Kind::Number { default: 80.0, min: 10.0, max: 99.0 } },
    Spec { key: "pressurewatch.cores_clear_s", kind: Kind::Count { default: 30, min: 5, max: 3600 } },
    // gen3 fleetd/bones/sensors.py (sensors, sensor-look, sensor-disagree, sensor-page): sensors.rs, gen3's keys, defaults
    // and bounds (fleetd/defaults.d/bones.json); stack.look_s is the stack look's, above.
    Spec { key: "sensors.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "sensors.stage_s", kind: Kind::Number { default: 3600.0, min: 0.0, max: 604_800.0 } },
    Spec { key: "sensors.stage_min_looks", kind: Kind::Count { default: 20, min: 1, max: 100_000 } },
    Spec { key: "sensors.disagree_looks", kind: Kind::Count { default: 3, min: 1, max: 1000 } },
    Spec { key: "sensors.agree_pct", kind: Kind::Number { default: 25.0, min: 0.0, max: 100.0 } },
    Spec { key: "sensors.unmeasure_stack", kind: Kind::Bool { default: true } },
    Spec { key: "sensors.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "stack.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "sensors.log_file", kind: Kind::Text { default: "sensor-guidance.jsonl" } },
    // The hook p99 sensor's second method's window (gen3 sensors.hook_recent_s, int 300 30..86400).
    Spec { key: "sensors.hook_recent_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    // gen3 fleetd/watched.py REVALIDATE_S (fleetd.json): how often the clock re-stats its watched files for a move no
    // inotify event says (clock.rs FILE_WATCH).
    Spec { key: "fleetd.watch_revalidate_s", kind: Kind::Number { default: 30.0, min: 1.0, max: 3600.0 } },
    // Live desktop_wake probe timer settings (desktop_wake.rs; ports gen3 staging/desktop_wake.py + watch.json).
    Spec { key: "bones.desktop_wake.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.desktop_wake.every_s", kind: Kind::Count { default: 300, min: 10, max: 86_400 } },
    Spec { key: "bones.desktop_wake.sample_s", kind: Kind::Number { default: 2.0, min: 0.1, max: 600.0 } },
    Spec { key: "bones.desktop_wake.period_ms", kind: Kind::Number { default: 10.0, min: 1.0, max: 1000.0 } },
    Spec { key: "bones.desktop_wake.echo_samples", kind: Kind::Count { default: 100, min: 1, max: 5000 } },
    Spec { key: "bones.desktop_wake.echo_gap_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 10_000.0 } },
    Spec { key: "bones.desktop_wake.echo_timeout_s", kind: Kind::Number { default: 2.0, min: 0.1, max: 60.0 } },
    Spec { key: "bones.desktop_wake.echo_ready_s", kind: Kind::Number { default: 60.0, min: 1.0, max: 600.0 } },
    Spec { key: "bones.desktop_wake.orca_runtime_file", kind: Kind::Text { default: "~/.config/orca/orca-runtime.json" } },
    Spec { key: "bones.desktop_wake.max_runs_kept", kind: Kind::Count { default: 64, min: 4, max: 1000 } },
    // gen3 cutover.py (`fleet q cutover`, `timer:kernel:tick:routes`): the pulse's old-route count and its counter status.
    Spec { key: "bones.read_timeout_s", kind: Kind::Count { default: 60, min: 5, max: 600 } },
    Spec { key: "bones.pulse.routes_look_s", kind: Kind::Count { default: 60, min: 10, max: 3600 } },
    Spec { key: "bones.pulse.routes_window_min", kind: Kind::Count { default: 60, min: 5, max: 10_080 } },
    Spec { key: "bones.pulse.old_route_values", kind: Kind::Words { default: &["old", "not-yet"] } },
    Spec { key: "sensors.counter_freshness_s", kind: Kind::Number { default: 300.0, min: 1.0, max: 86_400.0 } },
    Spec { key: "sensors.counter_min_observations", kind: Kind::Count { default: 3, min: 2, max: 500 } },
    Spec { key: "sensors.counter_stuck_s", kind: Kind::Number { default: 172_800.0, min: 1.0, max: 2_592_000.0 } },
    // gen3 fleetd/bones/latch.py + precompute.py `Detector` (fleetd/defaults.d/bones.json `bones.latch.*`): the LATCHED
    // read's cadence, its per-harness outcome windows, its transcript tail budget and its refusal page seat.
    Spec { key: "bones.latch.every_s", kind: Kind::Count { default: 60, min: 5, max: 3600 } },
    Spec { key: "bones.latch.outcome_window", kind: Kind::Count { default: 6, min: 0, max: 20 } },
    Spec { key: "bones.latch.outcome_proxy_window", kind: Kind::Count { default: 12, min: 0, max: 50 } },
    Spec { key: "bones.latch.tail_bytes", kind: Kind::Count { default: 67_108_864, min: 65_536, max: 1_073_741_824 } },
    Spec { key: "bones.latch.page_seat", kind: Kind::Text { default: "" } },
    // gen5's own: how long one latch relaunch of a seat stands before the remedy may restart that seat again.
    Spec { key: "bones.latch.relaunch_again_s", kind: Kind::Count { default: 86_400, min: 3600, max: 2_592_000 } },
];

fn spec(key: &str) -> Result<&'static Spec, String> {
    SPECS.iter().find(|s| s.key == key).ok_or_else(|| format!("setting {key}: no spec"))
}

/// One key of `values` against its spec: its named default when the file does not name it, else the value, else why
/// it is refused. For a reader that reads its keys at each run, not at start (the stack look).
pub(crate) fn value(values: &Map<String, Value>, key: &str) -> Result<Value, String> {
    checked(spec(key)?, values.get(key))
}

/// As `value`, but honor expiry before GC without letting a timed record hide a malformed override.
pub(crate) fn timed_value(values: &Map<String, Value>, key: &str, now: f64) -> Result<Value, String> {
    let spec = spec(key)?;
    checked(spec, values.get(key))?;
    checked(spec, fleetd_infra::settings_until::over(values, key, now))
}

/// `<state root>/settings.json` as it reads now: its object, or empty when the whole file does not read (unreadable, not
/// JSON, not an object), as gen3 reads it. For a reader that reads its keys at each run, not at start.
pub(crate) fn file_values(state_root: &Path) -> Map<String, Value> {
    // fail-open-allow: a whole settings file that does not read is every default, as gen3 reads it (Settings::load's read).
    match std::fs::read(state_root.join("settings.json")).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(Value::Object(map))) => map,
        _ => Map::new(),
    }
}

/// The settings the clock runs under, read once at start.
#[derive(Clone, Debug)]
pub struct Settings {
    pub ring_events: usize,
    pub retain: Duration,
    pub rest_cpu_budget_pct: f64,
    pub rest_window: Duration,
    pub q_wait: Duration,
    pub clock_top: usize,
    pub events_shown: usize,
    pub event_data_chars: usize,
    pub ledger_read_max_bytes: u64,
    pub job_budget: Duration,
    pub inotify_buffer_bytes: usize,
    pub units_read_timeout: Duration,
    pub outcomes_file: String,
    pub outcomes_lock_wait: Duration,
    pub outcomes_lock_poll: Duration,
    pub bnw_window: Duration,
    pub bnw_wake_retry: Duration,
    pub bnw_owed_file: String,
    pub heal_enabled: bool,
    pub heal_window: Duration,
    pub conflict_unanswered: Duration,
    pub deferred_retry: Duration,
    /// The conflict latch's unbound watch dir, relative to the fleet global dir (`bones.conflict.unbound_dir`).
    pub conflict_unbound_dir: String,
    pub release_flip_actions: Vec<String>,
    /// Whether the look clock's jobs run on their own thread.
    pub look_clock: bool,
    /// Whether a held start (`Bones::start_held`) runs nothing until the front serves.
    pub hold_runs_until_serving: bool,
    /// The whole file, for the keys other duties' rows name (a timer's schedule setting).
    pub values: Map<String, Value>,
}

impl Settings {
    pub fn defaults() -> Settings {
        Settings::from_values(Map::new()).expect("the named defaults are within their own bounds")
    }

    /// Read `<state root>/settings.json`. Absent is every default; a bad value refuses. A whole file that does not read
    /// (unreadable, not JSON, not an object) is every default, as gen3 reads it ("default (override did not read: ...)",
    /// gen3 oracle job_c540df1900489aba08b5f99d): gen3's fleetd starts on such a file, so this duty does not stop it. The
    /// front says the file did not read, once, at its start (fleetd-front settings.rs `Settings::read`).
    pub fn load(state_root: &Path) -> Result<Settings, String> {
        Settings::from_values(file_values(state_root))
    }

    pub fn from_values(values: Map<String, Value>) -> Result<Settings, String> {
        let get = |key: &str| {
            checked(
                SPECS
                    .iter()
                    .find(|s| s.key == key)
                    .expect("a key read has a spec"),
                values.get(key),
            )
        };
        let count = |key: &str| get(key).map(|v| v.as_u64().expect("checked as a count"));
        let num = |key: &str| get(key).map(|v| v.as_f64().expect("checked as a number"));
        let secs = |key: &str| num(key).map(crate::clock::safe_duration_secs);
        // Every heal.* key refuses the start here, though `fleet q heal` and the heal mount read them (heal::HealSettings);
        // so does every key read through `Settings::value` (the sensors, the file watch), which panics on an unchecked one.
        for spec in SPECS.iter().filter(|s| s.key.starts_with("heal.") || s.key.starts_with("sensors.") || s.key == "stack.lead_seat" || s.key == "fleetd.watch_revalidate_s") {
            checked(spec, values.get(spec.key))?;
        }
        Ok(Settings {
            ring_events: count("bones.ring_events")? as usize,
            retain: Duration::from_secs(count("bones.retain_days")? * 86_400),
            rest_cpu_budget_pct: num("bones.rest_cpu_budget_pct")?,
            rest_window: secs("bones.rest_window_s")?,
            q_wait: secs("bones.q_wait_s")?,
            clock_top: count("bones.clock_top")? as usize,
            events_shown: count("bones.events_shown")? as usize,
            event_data_chars: count("bones.event_data_chars")? as usize,
            ledger_read_max_bytes: count("bones.ledger_read_max_bytes")?,
            job_budget: secs("bones.job_budget_s")?,
            inotify_buffer_bytes: count("bones.inotify_buffer_bytes")? as usize,
            units_read_timeout: secs("bones.units_read_timeout_s")?,
            outcomes_file: get("bones.outcomes_file")?
                .as_str()
                .expect("checked as a file")
                .to_owned(),
            outcomes_lock_wait: secs("bones.outcomes_lock_wait_s")?,
            outcomes_lock_poll: secs("bones.outcomes_lock_poll_s")?,
            bnw_window: Duration::from_secs(count("bones.bnw.live_max_min")? * 60),
            bnw_wake_retry: secs("bones.bnw.wake_retry_s")?,
            bnw_owed_file: get("bones.bnw.owed_file")?.as_str().expect("checked as a file").to_owned(),
            heal_enabled: get("heal.enabled")?.as_bool().expect("checked as a bool"),
            heal_window: secs("heal.window_days")?.mul_f64(86_400.0),
            conflict_unanswered: Duration::from_secs(count("bones.conflict.unanswered_min")? * 60),
            deferred_retry: secs("bones.deferred_retry_s")?,
            conflict_unbound_dir: get("bones.conflict.unbound_dir")?
                .as_str()
                .expect("checked as a file")
                .to_owned(),
            release_flip_actions: get("bones.release.flip_actions")?
                .as_array()
                .expect("checked as words")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            look_clock: get("bones.look_clock")?.as_bool().expect("checked as a bool"),
            hold_runs_until_serving: get("bones.hold_runs_until_serving")?.as_bool().expect("checked as a bool"),
            values,
        })
    }

    /// A key another duty's row names, as the file holds it, or None.
    pub fn raw(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    /// One of this duty's keys as checked at load: the file's value, else its named default. A key with no spec is a bug.
    pub fn value(&self, key: &str) -> Value {
        let spec = SPECS.iter().find(|s| s.key == key).unwrap_or_else(|| panic!("{key} has no spec in settings.rs"));
        checked(spec, self.values.get(key)).unwrap_or_else(|e| panic!("checked at load: {e}"))
    }

    pub fn num(&self, key: &str) -> f64 {
        self.value(key).as_f64().unwrap_or_default()
    }

    pub fn secs(&self, key: &str) -> Duration {
        fleetd_infra::time::safe_duration_secs(self.num(key).max(0.0))
    }

    pub fn flag(&self, key: &str) -> bool {
        self.value(key).as_bool().unwrap_or_default()
    }

    pub fn text(&self, key: &str) -> String {
        self.value(key).as_str().unwrap_or_default().to_owned()
    }

    pub fn words(&self, key: &str) -> Vec<String> {
        self.value(key).as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
    }
}

fn checked(spec: &Spec, given: Option<&Value>) -> Result<Value, String> {
    let bad = |want: String| {
        Err(format!(
            "setting {}: {want} (got {})",
            spec.key,
            given.map_or("nothing".into(), |v| v.to_string())
        ))
    };
    match (spec.kind, given) {
        (Kind::Count { default, .. }, None) => Ok(Value::from(default)),
        (Kind::Count { min, max, .. }, Some(v)) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Value::from(n)),
            _ => bad(format!("a whole number from {min} to {max}")),
        },
        (Kind::Number { default, .. }, None) => Ok(Value::from(default)),
        (Kind::Number { min, max, .. }, Some(v)) => match v.as_f64() {
            Some(x) if x.is_finite() && x >= min && x <= max => Ok(Value::from(x)),
            _ => bad(format!("a number from {min} to {max}")),
        },
        (Kind::File { default }, None) => Ok(Value::from(default)),
        (Kind::File { .. }, Some(Value::String(name))) if confined(name) => {
            Ok(Value::from(name.as_str()))
        }
        (Kind::File { .. }, Some(_)) => bad("a relative file name beneath the state root".into()),
        (Kind::Bool { default }, None) => Ok(Value::from(default)),
        (Kind::Bool { .. }, Some(Value::Bool(b))) => Ok(Value::from(*b)),
        (Kind::Bool { .. }, Some(_)) => bad("true or false".into()),
        (Kind::Words { default }, None) => Ok(Value::from(default.to_vec())),
        (Kind::Words { .. }, Some(Value::Array(words))) if words.iter().all(Value::is_string) => {
            Ok(Value::Array(words.clone()))
        }
        (Kind::Words { .. }, Some(_)) => bad("a list of words".into()),
        (Kind::Text { default }, None) => Ok(Value::from(default)),
        (Kind::Text { .. }, Some(Value::String(text))) => Ok(Value::from(text.as_str())),
        (Kind::Text { .. }, Some(_)) => bad("a text".into()),
        (Kind::Name { default }, None) => Ok(Value::from(default)),
        (Kind::Name { .. }, Some(Value::String(name))) if confined(name) && !name.contains('/') => {
            Ok(Value::from(name.as_str()))
        }
        (Kind::Name { .. }, Some(_)) => bad("one path component".into()),
        (Kind::TextCount { default, .. }, None) => Ok(Value::from(default)),
        (Kind::TextCount { min, max, .. }, Some(Value::String(text))) => match text.trim().parse::<u64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(Value::from(n)),
            _ => bad(format!("a whole number from {min} to {max}")),
        },
        (Kind::TextCount { min, max, .. }, Some(v)) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Value::from(n)),
            _ => bad(format!("a whole number from {min} to {max}")),
        },
    }
}

fn confined(name: &str) -> bool {
    let path = Path::new(name);
    !name.is_empty()
        && path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_hold_and_a_bad_value_refuses() {
        let s = Settings::defaults();
        assert_eq!(s.ring_events, 2000);
        assert_eq!(s.rest_cpu_budget_pct, 1.0);
        let with = |v: Value| Settings::from_values(v.as_object().unwrap().clone());
        assert!(with(json!({"bones.ring_events": 1})).is_err());
        assert!(with(json!({"bones.outcomes_file": "../x"})).is_err());
        assert!(s.heal_enabled && s.heal_window == Duration::from_secs(7 * 86_400));
        assert_eq!(s.release_flip_actions, ["flip-intent", "deploy", "rollback"]);
        assert!(with(json!({"heal.enabled": "yes"})).is_err());
        assert!(with(json!({"bones.release.flip_actions": ["deploy", 3]})).is_err());
        assert_eq!(
            with(json!({"bones.q_wait_s": 0.5, "other.duty": 1}))
                .unwrap()
                .q_wait,
            Duration::from_millis(500)
        );
    }

    #[test]
    fn front_attempt_age_max_s_setting_is_declared_with_default_and_override() {
        let empty = Map::new();
        let default_v = value(&empty, "front.attempt_age_max_s")
            .expect("front.attempt_age_max_s must be declared in bones settings");
        assert_eq!(default_v.as_f64(), Some(1800.0), "unexpected default: {default_v}");

        let mut overridden = Map::new();
        overridden.insert("front.attempt_age_max_s".into(), json!(120));
        let got = value(&overridden, "front.attempt_age_max_s")
            .expect("front.attempt_age_max_s override must parse");
        assert_eq!(got.as_f64(), Some(120.0), "unexpected override: {got}");
    }
}
