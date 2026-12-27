
use fleetd_infra::filecache::FileStamp;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Named default file-count cap for the `/trace` incremental transcript Shape cache (`trace.cache_max_files`).
pub const DEFAULT_TRACE_CACHE_MAX_FILES: usize = 2048;
/// Named default heap-byte cap for the `/trace` incremental transcript Shape cache (`trace.cache_max_bytes`).
pub const DEFAULT_TRACE_CACHE_MAX_BYTES: usize = 67_108_864;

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

const SPECS: &[Spec] = &[
    Spec {
        key: "bones.ring_events",
        kind: Kind::Count {
            default: 2000,
            min: 10,
            max: 1_000_000,
        },
    },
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
    Spec {
        key: "bones.q_wait_s",
        kind: Kind::Number {
            default: 10.0,
            min: 0.0,
            max: 600.0,
        },
    },
    Spec {
        key: "bones.clock_top",
        kind: Kind::Count {
            default: 25,
            min: 1,
            max: 100_000,
        },
    },
    Spec {
        key: "bones.events_shown",
        kind: Kind::Count {
            default: 200,
            min: 1,
            max: 1_000_000,
        },
    },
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
    Spec {
        key: "bones.job_budget_s",
        kind: Kind::Number {
            default: 30.0,
            min: 0.0,
            max: 3600.0,
        },
    },
    Spec {
        key: "clock.offload_slow_s",
        kind: Kind::Number {
            default: 2.0,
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
    Spec {
        key: "bones.units_read_timeout_s",
        kind: Kind::Number {
            default: 5.0,
            min: 0.1,
            max: 600.0,
        },
    },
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
    Spec {
        key: "bones.bnw.live_max_min",
        kind: Kind::Count {
            default: 60,
            min: 1,
            max: 10_080,
        },
    },
    Spec {
        key: "bones.bnw.owed_file",
        kind: Kind::File {
            default: ".state/bones-bnw-owed.json",
        },
    },
    Spec {
        key: "bones.bnw.wake_retry_s",
        kind: Kind::Number {
            default: 300.0,
            min: 1.0,
            max: 86_400.0,
        },
    },
    Spec { key: "stack.hub.births_per_s_bar", kind: Kind::Number { default: 150.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_window_s", kind: Kind::Count { default: 300, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.births_storm_per_s", kind: Kind::Number { default: 400.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_storm_s", kind: Kind::Count { default: 120, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_gap_s", kind: Kind::Count { default: 90, min: 1, max: 86_400 } },
    Spec { key: "stack.hub.births_slice_s", kind: Kind::Number { default: 1.0, min: 0.0, max: 10.0 } },
    Spec { key: "stack.hub.births_poll_ms", kind: Kind::Number { default: 10.0, min: 1.0, max: 1000.0 } },
    Spec { key: "stack.hub.births_slice_cpu_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 10_000.0 } },
    Spec { key: "stack.hub.births_top", kind: Kind::Count { default: 3, min: 1, max: 20 } },
    Spec { key: "stack.hub.births_rise_x", kind: Kind::Number { default: 2.0, min: 0.0, max: 1000.0 } },
    Spec { key: "stack.hub.births_rise_minutes", kind: Kind::Count { default: 2, min: 1, max: 60 } },
    Spec { key: "stack.hub.births_rise_trailing_min", kind: Kind::Count { default: 60, min: 2, max: 1440 } },
    Spec { key: "stack.hub.births_rise_cores_floor", kind: Kind::Number { default: 1.0, min: 0.0, max: 1024.0 } },
    Spec { key: "stack.hub.births_seat_bar_per_s", kind: Kind::Number { default: 100.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_seat_window_s", kind: Kind::Count { default: 60, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_seat_stop", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hub.births_seat_stop_s", kind: Kind::Count { default: 180, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_seat_lead_s", kind: Kind::Count { default: 600, min: 0, max: 86_400 } },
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
    // Per-parent births bar inside one seat's cgroup: catches a single spawning loop (19-28/s) under the 100/s
    // whole-seat bar without tripping on normal multi-helper seat work (~20/s total, <=6/s per parent).
    Spec { key: "stack.hub.births_parent_bar_per_s", kind: Kind::Number { default: 12.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_parent_stop", kind: Kind::Bool { default: false } },
    // Short-window arm beside the 60 s long window: catches a 12-08-class 20 s storm (372 git in 20 s = 18.6/s, 558
    // python3 in 20 s = 27.9/s) that finishes under 60 s without tripping on brief 2-5 s bursts (<100).
    Spec { key: "stack.hub.births_parent_short_bar_per_s", kind: Kind::Number { default: 15.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_parent_short_window_s", kind: Kind::Count { default: 20, min: 0, max: 86_400 } },
    Spec {
        key: "bones.deferred_retry_s",
        kind: Kind::Number {
            default: 60.0,
            min: 1.0,
            max: 86_400.0,
        },
    },
    Spec {
        key: "heal.enabled",
        kind: Kind::Bool { default: true },
    },
    Spec {
        key: "heal.window_days",
        kind: Kind::Number {
            default: 7.0,
            min: 0.04,
            max: 90.0,
        },
    },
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
    Spec { key: "heal.lead_seat", kind: Kind::Text { default: "" } },
    Spec {
        key: "heal.guard_source_paths",
        kind: Kind::Words { default: &["*.py", "*.go", ":(exclude)tests/**", ":(exclude)staging/**", ":(exclude)*_test.go"] },
    },
    Spec {
        key: "bones.look_clock",
        kind: Kind::Bool { default: true },
    },
    Spec {
        key: "bones.hold_runs_until_serving",
        kind: Kind::Bool { default: true },
    },
    Spec {
        key: "bones.release.flip_actions",
        kind: Kind::Words {
            default: &["flip-intent", "deploy", "rollback"],
        },
    },
    Spec { key: "stack.look_s", kind: Kind::Count { default: 30, min: 5, max: 3600 } },
    Spec { key: "servicetier.slice_cpu_weight", kind: Kind::TextCount { default: 100, min: 1, max: 10_000 } },
    Spec { key: "stack.hub.resident_slice", kind: Kind::Name { default: "fleet.slice" } },
    Spec { key: "stack.hub.resident_units", kind: Kind::Words { default: &["fleet-fleetd-*.service"] } },
    Spec { key: "stack.hub.resident_read_window_s", kind: Kind::Count { default: 600, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.children_cpu_window_s", kind: Kind::Count { default: 1800, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.children_cpu_bars", kind: Kind::Words { default: &["*=600"] } },
    Spec { key: "stack.hub.resident_read_mbps", kind: Kind::Number { default: 2.0, min: 0.0, max: 100_000.0 } },
    Spec { key: "stack.hub.resident_write_mbps", kind: Kind::Number { default: 2.0, min: 0.0, max: 100_000.0 } },
    Spec { key: "stack.hub.resident_growth_window_s", kind: Kind::Count { default: 3600, min: 300, max: 604_800 } },
    Spec { key: "stack.hub.resident_growth_min_s", kind: Kind::Count { default: 900, min: 60, max: 604_800 } },
    Spec { key: "stack.hub.resident_growth_floor_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.resident_growth_mb_h", kind: Kind::Number { default: 200.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.resident_growth_warmup_s", kind: Kind::Count { default: 1800, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.call_cores_pct", kind: Kind::Number { default: 50.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.hub.call_walk", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hub.accept_sockets", kind: Kind::Words { default: &["fleetd.sock", "fleetd-seat.sock"] } },
    Spec { key: "stack.hub.accept_queue_floor", kind: Kind::Count { default: 100, min: 0, max: 1_000_000 } },
    Spec { key: "stack.hub.accept_trend_s", kind: Kind::Count { default: 30, min: 1, max: 3600 } },
    Spec { key: "stack.hub.accept_start_grace_s", kind: Kind::Count { default: 120, min: 0, max: 3600 } },
    Spec { key: "stack.hub.deadline_window_s", kind: Kind::Count { default: 600, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.deadline_share_pct", kind: Kind::Number { default: 5.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.deadline_min_count", kind: Kind::Count { default: 3, min: 1, max: 100_000 } },
    Spec { key: "front.attempt_age_max_s", kind: Kind::Number { default: 1800.0, min: 1.0, max: 86_400.0 } },
    Spec { key: "bones.cost.window_s", kind: Kind::Count { default: 600, min: 60, max: 86_400 } },
    // A clock job or an obligation family is judged on cost per call from this many calls in the window.
    Spec { key: "bones.cost.family_calls", kind: Kind::Count { default: 5, min: 1, max: 1000 } },
    Spec { key: "bones.cost.share_pct", kind: Kind::Number { default: 5.0, min: 0.1, max: 100.0 } },
    // A window wholly inside this grace after the front starts is the start's cost, read on its own and never broken.
    Spec { key: "stack.hub.front_start_grace_s", kind: Kind::Count { default: 600, min: 0, max: 3600 } },
    Spec { key: "stack.hub.load_per_core", kind: Kind::Number { default: 1.5, min: 0.1, max: 100.0 } },
    Spec { key: "stack.hub.psi_cpu_pct", kind: Kind::Number { default: 40.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.psi_memory_pct", kind: Kind::Number { default: 20.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.mem_available_min_pct", kind: Kind::Number { default: 10.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.disk_free_min_pct", kind: Kind::Number { default: 8.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.disk_runway_min_h", kind: Kind::Number { default: 48.0, min: 0.0, max: 720.0 } },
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
    Spec { key: "stack.hub.discard_guard_enabled", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hub.discard_sustained_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.discard_psi_pct", kind: Kind::Number { default: 30.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.fstrim_sustained_s", kind: Kind::Count { default: 600, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.discard_probe_timeout_s", kind: Kind::Count { default: 3, min: 1, max: 30 } },
    Spec { key: "stack.hook_recent_window_s", kind: Kind::Count { default: 900, min: 60, max: 7200 } },
    Spec { key: "stack.hook_recent_min_calls", kind: Kind::Count { default: 100, min: 100, max: 100_000 } },
    // Desktop-stall receipt hub readings (`timer-wake p99`, `keystroke echo`; stack_pass/stall.rs).
    Spec { key: "bones.goal.stall_receipt_file", kind: Kind::Text { default: "{global}/staging/desktop-stall-1108-full.json" } },
    Spec { key: "stack.hub.stall_run_max_age_s", kind: Kind::Count { default: 604_800, min: 60, max: 31_536_000 } },
    Spec { key: "stack.hub.stall_runs_judged", kind: Kind::Count { default: 4, min: 1, max: 64 } },
    Spec { key: "stack.hub.timer_wake_p99_ms", kind: Kind::Number { default: 2.0, min: 0.1, max: 10_000.0 } },
    Spec { key: "stack.hub.timer_wake_max_ms", kind: Kind::Number { default: 16.7, min: 0.1, max: 60_000.0 } },
    Spec { key: "stack.hub.echo_p99_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 60_000.0 } },
    Spec { key: "stack.hub.echo_p99_runs", kind: Kind::Count { default: 3, min: 1, max: 64 } },
    Spec { key: "stack.hub.echo_tail_ms", kind: Kind::Number { default: 100.0, min: 1.0, max: 60_000.0 } },
    Spec { key: "stack.hub.echo_tail_trips_max", kind: Kind::Count { default: 10, min: 0, max: 100_000 } },
    Spec { key: "stack.hub.echo_hard_max_ms", kind: Kind::Number { default: 250.0, min: 1.0, max: 60_000.0 } },
    Spec { key: "stack.fab_max_age_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.fab.min_up_pct", kind: Kind::Number { default: 75.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.fab.queue_wait_max_min", kind: Kind::Number { default: 10.0, min: 0.0, max: 10_080.0 } },
    Spec { key: "stack.fab.disk_fill_max_pct", kind: Kind::Number { default: 95.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.fab.infra_fail_max_pct", kind: Kind::Number { default: 10.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.land.p50_max_min", kind: Kind::Number { default: 5.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.land.oldest_wait_max_min", kind: Kind::Number { default: 120.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.live.max_behind_min", kind: Kind::Number { default: 240.0, min: 1.0, max: 100_000.0 } },
    Spec { key: "stack.routes.max_old", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    Spec { key: "stack.fab_look_s", kind: Kind::Count { default: 60, min: 10, max: 3600 } },
    Spec { key: "stack.fab_timeout_s", kind: Kind::Count { default: 10, min: 1, max: 120 } },
    Spec { key: "stack.fab.capacity_argv", kind: Kind::Words { default: &["fab", "capacity", "--json"] } },
    Spec { key: "stack.fab.held_cores_max_pct", kind: Kind::Number { default: 25.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.fab.held_excludes_stated_bookings", kind: Kind::Bool { default: true } },
    Spec { key: "stack.fab.idle_claimed_max_pct", kind: Kind::Number { default: 90.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.work.abandoned_after_h", kind: Kind::Number { default: 24.0, min: 1.0, max: 8760.0 } },
    Spec { key: "stack.work.abandoned_max", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    Spec { key: "stack.work.landed_rooms_max", kind: Kind::Number { default: 0.0, min: 0.0, max: 100_000.0 } },
    Spec { key: "stack.work.gc_ok_max_h", kind: Kind::Number { default: 4.0, min: 1.0, max: 8760.0 } },
    Spec { key: "stack.work.census_max_age_h", kind: Kind::Number { default: 24.0, min: 1.0, max: 8760.0 } },
    Spec { key: "stack.work.lane_refs", kind: Kind::Words { default: &["refs/remotes/origin/lane/"] } },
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
    Spec { key: "box_weight.tool_stall_pct", kind: Kind::Count { default: 20, min: 0, max: 100 } },
    Spec { key: "box_weight.tool_stall_s", kind: Kind::Count { default: 300, min: 0, max: 86_400 } },
    Spec { key: "bones.afteronly.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.afteronly.sample_s", kind: Kind::Count { default: 60, min: 15, max: 3600 } },
    Spec { key: "bones.afteronly.page_seat", kind: Kind::Text { default: "" } },
    Spec { key: "bones.afteronly.clear_after_s", kind: Kind::Count { default: 1800, min: 0, max: 86_400 } },
    Spec { key: "incidents.lead_seat", kind: Kind::Text { default: "" } },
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
    Spec { key: "sensors.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "sensors.stage_s", kind: Kind::Number { default: 3600.0, min: 0.0, max: 604_800.0 } },
    Spec { key: "sensors.stage_min_looks", kind: Kind::Count { default: 20, min: 1, max: 100_000 } },
    Spec { key: "sensors.disagree_looks", kind: Kind::Count { default: 3, min: 1, max: 1000 } },
    Spec { key: "sensors.agree_pct", kind: Kind::Number { default: 25.0, min: 0.0, max: 100.0 } },
    Spec { key: "sensors.unmeasure_stack", kind: Kind::Bool { default: true } },
    Spec { key: "sensors.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "stack.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "stack.tokens.wall_route_grace_s", kind: Kind::Number { default: 600.0, min: 0.0, max: 86_400.0 } },
    Spec { key: "stack.tokens.wall_short_s", kind: Kind::Number { default: 3600.0, min: 0.0, max: 86_400.0 } },
    Spec { key: "stack.tokens.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.comms.unanswered_max_s", kind: Kind::Number { default: 5400.0, min: 0.0, max: 604_800.0 } },
    Spec { key: "stack.comms.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.memory.window_s", kind: Kind::Number { default: 86_400.0, min: 60.0, max: 2_592_000.0 } },
    Spec { key: "stack.memory.carry_grace_s", kind: Kind::Number { default: 600.0, min: 0.0, max: 86_400.0 } },
    Spec { key: "stack.memory.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.esteem.disagree_max", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    Spec { key: "stack.esteem.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.fab.probe_cwd", kind: Kind::Text { default: "" } },
    Spec { key: "stack.fab.shell_probe", kind: Kind::Bool { default: true } },
    Spec { key: "stack.fab.shell_seen_s", kind: Kind::Count { default: 600, min: 30, max: 86_400 } },
    Spec { key: "sensors.log_file", kind: Kind::Text { default: "sensor-guidance.jsonl" } },
    Spec { key: "sensors.hook_recent_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "fleetd.watch_revalidate_s", kind: Kind::Number { default: 30.0, min: 1.0, max: 3600.0 } },
    Spec { key: "bones.desktop_wake.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.desktop_wake.every_s", kind: Kind::Count { default: 300, min: 10, max: 86_400 } },
    Spec { key: "bones.desktop_wake.sample_s", kind: Kind::Number { default: 2.0, min: 0.1, max: 600.0 } },
    Spec { key: "bones.desktop_wake.period_ms", kind: Kind::Number { default: 10.0, min: 1.0, max: 1000.0 } },
    Spec { key: "bones.desktop_wake.echo_samples", kind: Kind::Count { default: 100, min: 1, max: 5000 } },
    Spec { key: "bones.desktop_wake.echo_gap_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 10_000.0 } },
    Spec { key: "bones.desktop_wake.echo_timeout_s", kind: Kind::Number { default: 2.0, min: 0.1, max: 60.0 } },
    Spec { key: "bones.desktop_wake.echo_ready_s", kind: Kind::Number { default: 60.0, min: 1.0, max: 600.0 } },
    Spec { key: "bones.desktop_wake.orca_runtime_file", kind: Kind::Text { default: "~/.config/orca/orca-runtime.json" } },
    Spec { key: "bones.desktop_wake.pane_folder", kind: Kind::Text { default: "" } },
    Spec { key: "bones.desktop_wake.max_runs_kept", kind: Kind::Count { default: 64, min: 4, max: 1000 } },
    // Route rollout counter (`fleet q rollout`, `timer:kernel:tick:routes`): the pulse's old-route count and its counter status.
    Spec { key: "bones.read_timeout_s", kind: Kind::Count { default: 60, min: 5, max: 600 } },
    Spec { key: "bones.pulse.routes_look_s", kind: Kind::Count { default: 60, min: 10, max: 3600 } },
    Spec { key: "bones.pulse.routes_window_min", kind: Kind::Count { default: 60, min: 5, max: 10_080 } },
    Spec { key: "bones.pulse.old_route_values", kind: Kind::Words { default: &["old", "not-yet"] } },
    Spec { key: "sensors.counter_freshness_s", kind: Kind::Number { default: 300.0, min: 1.0, max: 86_400.0 } },
    Spec { key: "sensors.counter_min_observations", kind: Kind::Count { default: 3, min: 2, max: 500 } },
    Spec { key: "sensors.counter_stuck_s", kind: Kind::Number { default: 172_800.0, min: 1.0, max: 2_592_000.0 } },
    Spec { key: "bones.latch.every_s", kind: Kind::Count { default: 60, min: 5, max: 3600 } },
    Spec { key: "bones.latch.outcome_window", kind: Kind::Count { default: 6, min: 0, max: 20 } },
    Spec { key: "bones.latch.outcome_proxy_window", kind: Kind::Count { default: 12, min: 0, max: 50 } },
    Spec { key: "bones.latch.tail_bytes", kind: Kind::Count { default: 67_108_864, min: 65_536, max: 1_073_741_824 } },
    Spec { key: "bones.latch.page_seat", kind: Kind::Text { default: "" } },
    Spec { key: "bones.latch.relaunch_again_s", kind: Kind::Count { default: 86_400, min: 3600, max: 2_592_000 } },
    Spec { key: "hookless.row_stale_factor", kind: Kind::Count { default: 3, min: 1, max: 100 } },
    // Bounded LRU file-count and heap-byte caps for the `/trace` incremental transcript Shape cache
    // (`trace.rs:TRACE_SHAPE_CACHE`); setting either to 0 turns the cache off and clears it on the next read. Read at
    // start, as every key here.
    Spec {
        key: "trace.cache_max_files",
        kind: Kind::Count {
            default: DEFAULT_TRACE_CACHE_MAX_FILES as u64,
            min: 0,
            max: 4096,
        },
    },
    Spec {
        key: "trace.cache_max_bytes",
        kind: Kind::Count {
            default: DEFAULT_TRACE_CACHE_MAX_BYTES as u64,
            min: 0,
            max: 268_435_456,
        },
    },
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

const FILE_VALUES_CACHE_CAP: usize = 8;

struct CachedFileValues {
    path: std::path::PathBuf,
    stamp: FileStamp,
    values: Map<String, Value>,
}

static FILE_VALUES_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CachedFileValues>>> =
    std::sync::OnceLock::new();

/// What every reader of fab says where a person chose none.
pub const NO_FAB: &str = "fab is not set up: forge.fab_cli is empty";

/// Whether `values` (a settings.json object) say this box uses no fab: `forge.fab_cli` is there and empty. Unset is fab.
pub fn fab_off(values: &Map<String, Value>) -> bool {
    values.get("forge.fab_cli").and_then(Value::as_str).is_some_and(|name| name.trim().is_empty())
}

fn file_values_cache() -> &'static std::sync::Mutex<Vec<CachedFileValues>> {
    FILE_VALUES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "bones.settings.file_values",
                "fleetd-bones/src/settings.rs:FILE_VALUES_CACHE",
                "stat-keyed settings.json cache for bones file_values",
            )
            .bound(FILE_VALUES_CACHE_CAP);
            let Some(held) = FILE_VALUES_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        std::sync::Mutex::new(Vec::new())
    })
}

pub(crate) fn now_secs() -> f64 {
    if let Some(ns) = fleetd_infra::time::unix_now_ns() {
        return ns as f64 / 1e9;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn file_values(state_root: &Path) -> Map<String, Value> {
    let path = state_root.join("settings.json");
    let pre_stamp = match std::fs::symlink_metadata(&path) {
        Ok(md) if md.file_type().is_file() => Some(FileStamp::from_meta(&md)),
        _ => None,
    };
    if let Some(stamp) = pre_stamp {
        if let Ok(held) = file_values_cache().lock() {
            if let Some(hit) = held.iter().find(|e| e.path == path && e.stamp == stamp) {
                return hit.values.clone();
            }
        }
    }
    let parsed: Option<Map<String, Value>> = match std::fs::read(&path).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(Value::Object(mut map))) => {
            fleetd_infra::settings_keyed::merge_shipped(&mut map, fleetd_infra::settings_read::shipped_fleet_json());
            Some(map)
        }
        _ => None,
    };
    if let Some(map) = parsed {
        if let Some(stamp) = pre_stamp {
            let still_same = std::fs::symlink_metadata(&path)
                .is_ok_and(|md| md.file_type().is_file() && FileStamp::from_meta(&md) == stamp);
            if still_same {
                if let Ok(mut held) = file_values_cache().lock() {
                    fleetd_infra::filecache::hold_newest(&mut held, FILE_VALUES_CACHE_CAP, CachedFileValues {
                        path,
                        stamp,
                        values: map.clone(),
                    }, |a, b| a.path == b.path);
                }
            }
        }
        return map;
    }
    if let Ok(mut held) = file_values_cache().lock() {
        held.retain(|e| e.path != path);
    }
    Map::new()
}

#[derive(Clone, Debug)]
pub struct Live(Arc<LiveCell>);

#[derive(Debug)]
struct LiveCell {
    root: PathBuf,
    held: Mutex<(Option<FileStamp>, Arc<Settings>)>,
}

impl Live {
    pub(crate) fn new(root: &Path, start: &Settings) -> Live {
        Live(Arc::new(LiveCell { root: root.to_path_buf(), held: Mutex::new((None, Arc::new(start.clone()))) }))
    }

    pub fn now(&self) -> Arc<Settings> {
        let stamp = std::fs::symlink_metadata(self.0.root.join("settings.json"))
            .ok()
            .filter(|md| md.file_type().is_file())
            .map(|md| FileStamp::from_meta(&md));
        let mut held = self.0.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if stamp.is_some() && held.0 == stamp {
            return Arc::clone(&held.1);
        }
        match Settings::load(&self.0.root) {
            Ok(read) => held.1 = Arc::new(read),
            Err(why) => eprintln!("bones settings: the last settings that read stay in force: {why}"),
        }
        held.0 = stamp;
        Arc::clone(&held.1)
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
    /// Wall-time threshold past which a bones-clock pass automatically offloads onto a worker thread (`clock.offload_slow_s`).
    pub offload_slow: Duration,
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
    pub deferred_retry: Duration,
    pub release_flip_actions: Vec<String>,
    /// Whether the look clock's jobs run on their own thread.
    pub look_clock: bool,
    /// Whether a held start (`Bones::start_held`) runs nothing until the front serves.
    pub hold_runs_until_serving: bool,
    /// Bounded LRU file-count cap for `/trace` incremental transcript Shape cache (`trace.cache_max_files`).
    pub trace_cache_max_files: usize,
    /// Bounded LRU heap-byte cap for `/trace` incremental transcript Shape cache (`trace.cache_max_bytes`).
    pub trace_cache_max_bytes: usize,
    /// The whole file, for the keys other duties' rows name (a timer's schedule setting).
    pub values: Map<String, Value>,
}

impl Settings {
    pub fn defaults() -> Settings {
        Settings::from_values(Map::new()).expect("the named defaults are within their own bounds")
    }

    /// Read `<state root>/settings.json`.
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
        for spec in SPECS.iter().filter(|s| s.key.starts_with("heal.") || s.key.starts_with("sensors.") || s.key == "stack.lead_seat" || s.key == "fleetd.watch_revalidate_s" || s.key == "hookless.row_stale_factor") {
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
            offload_slow: secs("clock.offload_slow_s")?,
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
            deferred_retry: secs("bones.deferred_retry_s")?,
            release_flip_actions: get("bones.release.flip_actions")?
                .as_array()
                .expect("checked as words")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            look_clock: get("bones.look_clock")?.as_bool().expect("checked as a bool"),
            hold_runs_until_serving: get("bones.hold_runs_until_serving")?.as_bool().expect("checked as a bool"),
            trace_cache_max_files: count("trace.cache_max_files")? as usize,
            trace_cache_max_bytes: count("trace.cache_max_bytes")? as usize,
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

/// A Text key's named default, read from the SPEC rather than copied into a caller. A writer that hardcodes its own
/// copy silently disagrees with the reader's default when the spec changes.
pub fn default_text(key: &str) -> Option<String> {
    SPECS.iter().find(|s| s.key == key).and_then(|s| match &s.kind {
        Kind::Text { default } => Some((*default).to_owned()),
        _ => None,
    })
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
        assert_eq!(s.offload_slow, Duration::from_secs(2));
        let with = |v: Value| Settings::from_values(v.as_object().unwrap().clone());
        assert_eq!(with(json!({"clock.offload_slow_s": 0})).unwrap().offload_slow, Duration::ZERO);
        assert!(with(json!({"clock.offload_slow_s": -1})).is_err());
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

    #[test]
    fn trace_cache_settings_defaults_overrides_and_bounds() {
        let defaults = Settings::defaults();
        assert_eq!(defaults.trace_cache_max_files, DEFAULT_TRACE_CACHE_MAX_FILES);
        assert_eq!(defaults.trace_cache_max_bytes, DEFAULT_TRACE_CACHE_MAX_BYTES);
        assert_eq!(defaults.trace_cache_max_files, 2048);
        assert_eq!(defaults.trace_cache_max_bytes, 67_108_864);

        let empty = Map::new();
        assert_eq!(
            value(&empty, "trace.cache_max_files")
                .expect("trace.cache_max_files must be declared")
                .as_u64(),
            Some(2048)
        );
        assert_eq!(
            value(&empty, "trace.cache_max_bytes")
                .expect("trace.cache_max_bytes must be declared")
                .as_u64(),
            Some(67_108_864)
        );

        let with = |v: Value| Settings::from_values(v.as_object().unwrap().clone());
        let zero = with(json!({"trace.cache_max_files": 0, "trace.cache_max_bytes": 0})).unwrap();
        assert_eq!(zero.trace_cache_max_files, 0);
        assert_eq!(zero.trace_cache_max_bytes, 0);

        let custom = with(json!({"trace.cache_max_files": 64, "trace.cache_max_bytes": 4_194_304})).unwrap();
        assert_eq!(custom.trace_cache_max_files, 64);
        assert_eq!(custom.trace_cache_max_bytes, 4_194_304);

        let upper = with(json!({"trace.cache_max_files": 4096, "trace.cache_max_bytes": 268_435_456})).unwrap();
        assert_eq!(upper.trace_cache_max_files, 4096);
        assert_eq!(upper.trace_cache_max_bytes, 268_435_456);

        assert!(with(json!({"trace.cache_max_files": -1})).is_err());
        assert!(with(json!({"trace.cache_max_files": 4097})).is_err());
        assert!(with(json!({"trace.cache_max_files": "256"})).is_err());
        assert!(with(json!({"trace.cache_max_bytes": -1})).is_err());
        assert!(with(json!({"trace.cache_max_bytes": 268_435_457})).is_err());
        assert!(with(json!({"trace.cache_max_bytes": true})).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_values_caches_unchanged_settings_json_and_invalidates_on_change() {
        let dir = std::env::temp_dir().join(format!(
            "bones-settings-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pad = "a".repeat(256 * 1024);
        let path = dir.join("settings.json");
        std::fs::write(&path, serde_json::json!({"stack.fab_look_s": 45, "pad": pad}).to_string()).unwrap();

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };

        let c0 = rchar();
        let first = file_values(&dir);
        let cold = rchar().saturating_sub(c0);
        assert_eq!(first.get("stack.fab_look_s").and_then(Value::as_u64), Some(45));
        assert!(cold >= 250_000, "cold read must read settings.json: {cold}");

        let w0 = rchar();
        for _ in 0..5 {
            let v = file_values(&dir);
            assert_eq!(v.get("stack.fab_look_s").and_then(Value::as_u64), Some(45));
        }
        let warm = rchar().saturating_sub(w0);
        assert!(
            warm < 16_384,
            "5 unchanged file_values calls must hit stat cache (< 16 KiB, got {warm} B vs cold {cold} B)"
        );

        // Mutation invalidates immediately.
        std::fs::write(&path, r#"{"stack.fab_look_s": 90}"#).unwrap();
        let updated = file_values(&dir);
        assert_eq!(updated.get("stack.fab_look_s").and_then(Value::as_u64), Some(90));

        // Corrupt file fails open to defaults without returning stale cached values.
        std::fs::write(&path, "{").unwrap();
        assert!(file_values(&dir).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
