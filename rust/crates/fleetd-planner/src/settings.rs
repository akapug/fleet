//! The settings this duty reads, and the one write it makes (`subagent_cap.by_family` through `fleet capacity set`).
//!
//! Duty 11 owns the settings engine (catalog, overrides, ledger, grants). This module reads its flat override file
//! `<state root>/settings.json` (`{key: value}`) over the named defaults below, and writes through its one writer.

use fleetd_store::settings::{catalog::Catalog, products::Product, timed, val};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const OVERRIDES: &str = "settings.json";
pub const LEDGER: &str = "settings-changes.jsonl";
/// The bound one read of the override file is held to.
pub const OVERRIDES_MAX_BYTES: u64 = 16 << 20;

/// Every key this duty reads, its default, and why.
pub const DEFAULTS: &[(&str, &str)] = &[
    ("subagent_cap.by_family", r#"["none"]"#),
    ("subagent_cap.family_lanes", r#"["none"]"#),
    ("subagent_cap.family_plan_lanes", "[]"),
    // Divide a family budget among the seats spending it (capacity::ACTIVE_KEY, shipped on).
    ("subagent_cap.family_lanes_active_share", "true"),
    ("runnext.tick_s", "3600"),
    ("runnext.tick_first_s", "600"),
    ("runnext.count_budget_s", "10"),
    ("runnext.tick_top", "3"),
    ("runnext.tick_pairs", "5"),
    ("runnext.tick_close_asks", "5"),
    ("runnext.starved_after_s", "3600"),
    ("runnext.starved_again_s", "21600"),
    // The rows the tick hands to a seat with room (crate::rowmove).
    ("runnext.move_seats", "[]"),
    ("runnext.lend_projects", "[]"),
    ("custody.any_project_seats", "[]"),
    ("runnext.move_settle_s", "900"),
    ("runnext.keep_free_h", "2"),
    ("runnext.move_rows", "2"),
    ("chat.owner_names", "[]"),
    ("console.owner_ask_label", r#""owner-ask""#),
    ("owner_asks.ask_pattern", r#""(?i)\\b(?:owner (?:decides|to decide|will decide|must decide|has to decide)|open owner decisions?|pending (?:the )?owner|awaiting (?:the )?owner|needs? (?:an |the )?owner(?:'s)? (?:decision|ruling|call))\\b""#),
    ("runnext.move_never_words", r#"["login","credential","key","secret","money","release","public","delete","private"]"#),
    // Work moves down the tier list: the always-on seats are paired before a frontier seat (planlead.rs `match_pairs`).
    ("runnext.tier_fill", "true"),
    ("tasks.tier_briefs", r#"["none=claude,codex,gpt,opus,anthropic-api-opus,openai-api-astra","say=gemini-agy,antigravity,gemini","default=brief"]"#),
    ("bones.idleseat.advisory_modes", r#"["codex=SIP"]"#),
    ("tasks.tier_brief_grace_h", "48"),
    ("tasks.tier_brief_min_pct", "80"),
    ("capacity.teammate_families", r#"["savant","qwen4","devin"]"#),
    // How long a row the tick offered is not offered again (0 keeps no memory).
    ("runnext.pair_repeat_s", "43200"),
    // Whether an offered row whose cited paths the measured trunk no longer holds is flagged stale, and how it is read.
    ("runnext.stale_target_check", "true"),
    ("runnext.stale_target_max_paths", "8"),
    ("runnext.stale_target_suffixes", r#"[".rs",".py",".go",".ts",".tsx",".js",".mjs",".sh",".toml",".json",".jsonl",".yaml",".yml",".md",".sql"]"#),
    ("runnext.stale_target_projects", "[]"),
    ("tasks.priorities", r#"["P0","P1","P2","P3"]"#),
    ("runnext.task_statuses", r#"["open"]"#),
    ("runnext.tick_seat", r#""""#),
    ("runnext.plan_project", r#""""#),
    ("plan.hold_s", "15"),
    ("alive.feedback", "true"),
    ("plan.reliability_window_s", "3600"),
    ("plan.reliability_low", "0.75"),
    ("tasks.due_max_h", r#"["P0=2","P1=6","P2=16"]"#),
    ("subagent_cap.default", "1"),
    ("subagent_cap.declared_uncapped_width", "12"),
    ("subagent_cap.live_max_age_s", "14400"),
    ("subagent_cap.tail_bytes", "65536"),
    ("subagent_cap.notify_window_bytes", "67108864"),
    ("subagent_cap.notify_scan_max", "64"),
    ("subagent_cap.stop_statuses", r#"["completed","failed","killed","stopped"]"#),
    ("subagent_cap.interrupt_marker", r#""[Request interrupted by user""#),
    ("subagent_cap.waiting_marker", r#""background work of its own still running""#),
    // A parked helper, one that only waits for a machine, fills no lane (ceilings.rs `free_of`), as at the spawn door.
    ("subagent_cap.machine_call_s", "90"),
    ("subagent_cap.machine_wait_commands", r#"["fab job wait","fab test","fleet land","fleet chat wait","sleep"]"#),
    ("subagent_cap.waiting_holds_lane", "false"),
    // When a finished helper and a silent background task are named to their seat (census.rs).
    ("subagent_cap.reported_quiet_s", "600"),
    ("subagent_cap.quiet_task_s", "1800"),
    ("subagent_cap.unasked_call_s", "900"),
    ("subagent_cap.asked_call_s", "120"),
    ("subagent_cap.asked_min_stood_s", "30"),
    ("subagent_cap.waiting_ceiling_x", r#"["*=2"]"#),
    // From how much of its window a finished helper counts as nearly full when a message wakes it (resident.rs `nearly_full`).
    ("subagent_cap.full_share", r#"["qwen4=0.60"]"#),
    ("subagent_cap.count_budget_s", "0.7"),
    ("lane_ledger.shell_search_max", "400"),
    ("proxydrift.enabled", "true"),
    ("proxydrift.every_s", "300"),
    ("proxydrift.bucket_s", "300"),
    ("proxydrift.window_s", "3600"),
    ("proxydrift.baseline_s", "86400"),
    ("proxydrift.min_calls", "200"),
    ("proxydrift.rate429_floor_pct", "5.0"),
    ("proxydrift.rate429_factor", "2.0"),
    ("proxydrift.err_share_ceiling", "15.0"),
    ("proxydrift.cache_drop_points", "2.0"),
    ("proxydrift.overload_patterns", r#"["overload","temporarily unavailable"]"#),
    ("proxydrift.overload_window_s", "900"),
    ("proxydrift.overload_floor_pct", "10.0"),
    ("proxydrift.overload_ceiling_pct", "25.0"),
    ("proxydrift.hang_ms", "120000"),
    ("proxydrift.hang_statuses", r#"["499","408","504"]"#),
    ("proxydrift.hang_window_s", "900"),
    ("proxydrift.hang_floor_pct", "3.0"),
    ("proxydrift.hang_ceiling_pct", "10.0"),
    ("proxydrift.ttft_ms", "20000"),
    ("proxydrift.ttft_floor_pct", "5.0"),
    ("proxydrift.ttft_ceiling_pct", "25.0"),
    ("proxydrift.short_min_calls", "20"),
    ("proxydrift.short_min_hits", "5"),
    ("proxydrift.short_factor", "3.0"),
    ("proxydrift.short_clear_ratio", "0.5"),
    ("proxydrift.collector_dir", r#""{global}/eval""#),
    ("proxydrift.collector_lag_s", "900"),
    ("proxydrift.collector_providers", "[]"),
    ("proxydrift.collector_unit", r#""""#),
    ("proxydrift.remedy_enabled", "true"),
    ("proxydrift.room", r#""seats""#),
    ("proxywatch.outbox_enabled", "true"),
    ("capacity.one_ceiling", "false"),
    ("subagent_cap.ceiling", "[]"),
    (
        "capacity.provider_families",
        r#"["anthropic=claude","codex=codex","openai=codex","devin=devin","gemini-agy=antigravity"]"#,
    ),
    (
        "capacity.rules",
        r#"["name=codex-credit-floor:target=codex:source=codex-pool:metric=bonus_credits:op=lte:value=20900:cap=1:restore=default","name=native-5h-ceiling:target=native-seats:source=native:metric=window_5h_pct:op=gte:value=80:cap=0:restore=default:account=own","name=proxy-refusal-step:target=proxy-seats:source=proxy:metric=refusals:op=gte:value=5:cap=step"]"#,
    ),
    // The proxy source's window and the lanes its rule steps a refused seat down (probe.rs step_down).
    ("capacity.refusal_window_min", "30"),
    ("capacity.refusal_step_lanes", "1"),
    ("seats.native_family", r#""claude""#),
    ("seats.native_harness", r#""claude-native""#),
    ("seats.fresh_start_drain_h", "4"),
    ("seats.proxy_dead_wall", "true"),
    // Seconds of a seat's own proxy-usage rows the wall judges (clipped to the api fold's window), and how far ahead its
    // stated wall resets — or the proxy's Retry-After when later.
    ("seats.proxy_dead_window_s", "900"),
    // The fewest requests inside the window, none through, that let the wall judge a seat; fewer is too little evidence.
    ("seats.proxy_dead_min_requests", "20"),
    // The fewest rate-limit, overload or held answers that wall a window holding a request the provider held open with no
    // token (proxywall THE HOLD): the request minimum above does not apply to a hold.
    ("seats.proxy_hold_min", "2"),
    ("clock.zone", r#""America/Los_Angeles""#),
    ("clock.zoneinfo_dir", r#""/usr/share/zoneinfo""#),
    ("planner.seats_dir", r#""seats""#),
    // Duty 2's live seat records. Where this folder stands the records are read from it alone; the folder above is then
    // only the seats' own folders' root (capacity.rs `register_dir`). Empty reads none.
    ("planner.front_seats_dir", r#""fleetd-front/seats""#),
    ("planner.catalog_file", r#""seat-catalog.json""#),
    ("planner.pace_record", r#"".state/even-pace.json""#),
    ("planner.slots_dir", r#"".state""#),
    // Each seat's tool mix on the board (fleetd_seats::toolmix, written by the hooks' record settle): its folder beneath
    // the state root, the window the board sums and one row's span.
    ("seat_tools.dir", r#"".state/seat-tools""#),
    ("seat_tools.window_s", "86400"),
    ("seat_tools.bucket_s", "3600"),
    ("planner.modes_ledger", r#"".state/capacity-modes.jsonl""#),
    ("planner.pace_record_max_bytes", "16777216"),
    ("planner.accounts_file", r#""accounts.json""#),
    ("paceloop.enabled", "true"),
    ("paceloop.first_s", "30"),
    ("paceloop.min_gap_s", "300"),
    ("evenpace.band", "0.15"),
    ("evenpace.anthropic_window_h", "168"),
    ("evenpace.codex_window_h", "168"),
    ("evenpace.devin_window_h", "168"),
    ("evenpace.kimi_window_h", "168"),
    ("evenpace.antigravity_window_h", "168"),
    ("evenpace.antigravity_shared_groups", r#"["Gemini Models"]"#),
    ("evenpace.devin_free_families", r#"[]"#),
    ("evenpace.plan_weights", r#"[]"#),
    ("evenpace.pool_overrides", r#"[]"#),
    ("capacity.homed_pools", r#"[]"#),
    ("capacity.private_projects", "[]"),
    ("capacity.banked_resets", r#"[]"#),
    ("evenpace.drain_order", r#""earliest_reset""#),
    ("evenpace.drain_pin", r#"[]"#),
    ("evenpace.solve_iterations", "40"),
    ("evenpace.wall_evidence_until_reset", "true"),
    ("evenpace.carry_pct", "50"),
    ("evenpace.horizon_max_h", "168"),
    ("evenpace.hysteresis_clear_band", "0.05"),
    ("evenpace.assume_stale", "true"),
    ("evenpace.assume_stale_max_age_s", "1209600"),
    ("evenpace.assume_zero_supply", "true"),
    ("poolfold.fresh_s", "1200"),
    ("capacity.runway_min_refill_pct", "5"),
    ("pacefold.retain_s", "691200"),
    ("evenpace.homed_view", "true"),
    ("switchrule.idle_fresh_s", "28800"),
    ("claudepace.default_identity_source", r#""probe""#),
    ("seats.orca_user_data", r#""~/.config/orca""#),
    ("seats.orca_exe", r#""orca""#),
    ("usageread.dormant_gap_s", "1200"),
    ("claudepace.burn_window_s", "21600"),
    ("planner.slots_memo_max_bytes", "65536"),
    ("planner.memo_round_floor_s", "10"),
    // The modes ledger is read whole (reading.rs ledger); a row that does not read makes the holds UNKNOWN while it sits
    // in the ledger's last this many bytes, after which the rows past it have outlived it.
    ("planner.modes_tail_bytes", "65536"),
    ("stopguard.slots_memo_s", "300"),
    ("stopguard.slots_shell_snapshot_s", "15"),
    ("stopguard.spawn_recount_s", "2"),
    ("stopguard.unread_recount_s", "30"),
    ("mood.measured_window_s", "3600"),
    ("mood.measured_points", r#"["refusal=6", "repeat=10", "cap=50"]"#),
    ("mood.measured_grind_at", "25"),
    ("mood.measured_stuck_at", "60"),
    ("mood.measured_loop", r#"["at=4", "gap_s=120"]"#),
    ("subagent_cap.shell_snapshot_s", "2"),
    ("subagent_cap.shell_memo_max", "4096"),
    ("planner.roster_max_bytes", "16777216"),
    ("capacity.slots_memo_max", "512"),
    (
        "capacity.mode_table",
        r#"["burn:when=override:pace=until:says=spend the pool to empty by the override's end, reserve included","runahead:when=override:reserve=0:share=1.5:lead_model=fable:says=spend reset-backed surplus that would expire, above even pace, leads on the premium tier, until the override ends or its catch-up is recorded met (family=auto)","expiring:when=resets_expire_unspent>=10:reserve=0:share=1.5:says=spend held weekly resets that would lapse unspent at this pace: each member's week before its reset expires, the owner pressing each reset once its member's week reads full","coast:when=lands_near_zero<=5:reserve=0:lead_model=opus:says=even pace to the reset, leads back on the base tier","sip:when=dry_before_reset|at_reserve|floor<=10|overspend:share=0.8:says=rebuild room: run under break-even","middle:when=always:quiet:says=spend to the reserve by the reset"]"#,
    ),
    ("capacity.mode_words", r#"["none"]"#),
    ("capacity.usage_multipliers", r#"[]"#),
    ("capacity.usage_multiplier_lead_h", "24"),
    ("capacity.hard_reserve", r#"["zai=15"]"#),
    ("capacity.api_credit_budgets", r#"[]"#),
    ("capacity.api_credit_bank_days", "7"),
    ("capacity.api_credit_drain_days", "3"),
    ("capacity.api_credit_fallback_modes", r#"["WALLED"]"#),
    ("capacity.hard_reserve_margin_pct", "5"),
    ("capacity.bind_only_spent_pools", "true"),
    ("capacity.unspent_still_window_s", "7200"),
    ("capacity.mode_per_pool", "true"),
    ("capacity.local_meter_path", r#""~/.fleet/_global/.state/local-engine-meter.json""#),
    ("capacity.local_min_lane_tps", "20"),
    ("capacity.local_meter_max_age_s", "180"),
    ("capacity.local_meter_seats", "[]"),
    ("capacity.unmetered_pool_rooms", "true"),
    ("capacity.pool_accounts", "[]"),
    ("capacity.mode.overspend_share", "1.25"),
    // The room a family's paced modes land its pool on at the reset: break-even less this margin, never a share under
    // 1 or evenpace.reserve_pct, which stranded about a quarter of the codex pool.
    ("capacity.mode.land_margin_pct", r#"["codex=5"]"#),
    ("capacity.mode.unknown_hold_s", "600"),
    // How long a family keeps its last full-read mode while its pool reads only in part: every unread member was read
    // before (a stale pane-host reading), the read accounts' room printed beside it (crate::modes judge, Pool::floor_read).
    ("capacity.mode.floor_hold_s", "3600"),
    ("capacity.mode.min_hold_s", "1800"),
    ("capacity.mode.min_hold_escape_pct", "10"),
    // How long the reading must say a new mode, at every pass, before the mode moves (modes.rs judge), and the most lanes a
    // family's count moves in that time, up or down (modes.rs step_lanes). A wall, an empty pool and a reserve move at
    // once; a room that moved past capacity.mode.min_hold_escape_pct since the last edge moves the mode at once, and one
    // that ROSE past it since the last row (a refill, a reset) moves the lanes at once, each said; a drain never skips the
    // lane step. An hour, and two
    // lanes: a two-hour burn that swings either side of break-even moves the mode at most once an hour, and a family's
    // lanes ramp 10 -> 0 over five hours, never in one pass.
    ("capacity.mode_min_dwell_s", "3600"),
    // The hub's roof on growth (hubroof.rs): the wait of a landing job it stops at, and how old a reading may be.
    ("capacity.hub_roof_land_wait_min", "3"),
    ("capacity.hub_roof_max_age_s", "300"),
    ("capacity.lane_step_max", "2"),
    ("capacity.loop_test.mode", r#""shadow""#),
    ("capacity.loop_test.factor", "1.5"),
    ("capacity.loop_test.weak_factor", "2"),
    ("capacity.loop_test.least_pct", "3"),
    ("capacity.loop_test.by_meter", "[]"),
    ("capacity.door_b.mode", r#""""#),
    ("capacity.door_b.lead_model_roof", "[]"),
    ("capacity.door_b.timed_bounds", "[]"),
    ("capacity.door_b.card_gates", "[]"),
    ("capacity.mode.refill_waste_pct", "10"),
    ("capacity.mode.refill_waste_within_h", "24"),
    ("capacity.mode.refill_waste_max_age_s", "1800"),
    ("lane_plan.pass_s", "600"),
    ("capacity.mode.notice_quiet_s", "3600"),
    ("capacity.promised_resets", r#"["none"]"#),
    ("capacity.mode.band_tol_pct", "5"),
    ("capacity.seat_own_rows", "1"),
    ("capacity.overload_margin", "1"),
    ("capacity.idle_lanes_min", "1"),
    ("capacity.burst_seats", r#"["claude/lead", "claude/expert"]"#),
    ("capacity.finish_first_waiting", "3"),
    ("capacity.finish_first_share", "0.5"),
    ("capacity.needs_work_min", "1"),
    ("capacity.lead_lane_floor", "2"),
    ("lane_plan.seat_floor_lanes", "1"),
    ("capacity.measured_ceiling_binds", "true"),
    ("capacity.held_statuses", r#"["open", "in_progress"]"#),
    ("capacity.under_width_obligation_s", "1800"),
    ("capacity.owing_resurface_s", "300"),
    ("capacity.owing_retell_s", "0"),
    ("capacity.width_resources", r#"["*=credit"]"#),
    ("capacity.width_hardware_snapshot", r#""~/.local/state/box-booking/plan.json""#),
    ("capacity.width_resource_fresh_s", "300"),
    ("capacity.width_hardware_fresh_s", "2100"),
    ("capacity.width_resource_max_bytes", "1048576"),
    ("capacity.width_ready_statuses", r#"["open"]"#),
    // A row is held, so neither a ready row of the idle-credit nag nor owed by the lane deficit (width.rs `Holds`), when its
    // placement record (`placed.state`, the placement door's `fab task place --hold`) reads one of these states.
    ("capacity.width_hold_states", r#"["held"]"#),
    ("capacity.width_umbrella_links", r#"["parent", "continues"]"#),
    ("capacity.width_hold_standdown", "true"),
    ("tasks.standdown.principal_lift_max_h", "72"),
    ("capacity.lead_queue_statuses", r#"["open"]"#),
    ("bones.idleseat.enabled", "true"),
    ("bones.idleseat.look_s", "60"),
    ("capacity.priority_ranks", r#"["P0", "P1"]"#),
    ("burst.title_chars", "64"),
    ("evenpace.reserve_pct", "25"),
    ("capacity.mode.short_wall_h", "1.5"),
    // The owner's held weekly resets (capacity.banked_resets, or the provider's own count) count in the burn modes at
    // the holding member's share, as a promised reset does; off, they stay the reserve's note alone, as the board kept
    // them since f88bc43717. Read by modes.rs declared().
    ("capacity.mode_counts_held_resets", "true"),
    ("lane_plan.min_window_h", "0.5"),
    ("lane_plan.burn_per_lane", r#"["none"]"#),
    ("lane_plan.default_burn_pct_per_lane_h", "0.4"),
    ("planner.meters_catalog", r#""""#),
    ("planner.meters_catalog_max_bytes", "1048576"),
    ("planner.keyspend_record", r#"".state/keyspend.json""#),
    ("bones.key429.sample_s", "60"),
    ("bones.key429.enabled", "true"),
    ("bones.key429.window_min", "10"),
    ("bones.key429.share", "0.01"),
    ("bones.key429.share.morph", "0.01"),
    ("bones.key429.share.codex", "0.05"),
    ("bones.key429.share.openai", "0.05"),
    ("bones.key429.min_attempts", "100"),
    ("bones.key429.min_429", "10"),
    ("bones.key429.sustain_windows", "3"),
    ("bones.key429.tail_bytes", "8388608"),
    ("bones.key429.journal", "true"),
    ("bones.key429.nodes", "true"),
    ("bones.key429.node_every", "3"),
    ("bones.key429.node_timeout_s", "15"),
    ("bones.key429.page_seat", r#""""#),
    ("bones.key429.phone_after_s", "1800"),
    ("bones.key429.clear_after_s", "600"),
    ("incidents.lead_seat", r#""""#),
    ("proxyaddr.units", r#"["fleet-proxy-%s.service"]"#),
    ("seats.node_census_ssh", r#""ssh""#),
    ("seats.vendor_reset_zone", r#"["zai=Asia/Shanghai", "opencode=local"]"#),
    ("planner.money_record", r#"".state/money-readers.json""#),
    ("moneyread.enabled", "true"),
    // Whose usage readings fleet takes (`meter_off`): ours, orca, none.
    ("usage.meters", r#""ours""#),
    ("moneyread.first_s", "45"),
    ("moneyread.interval_s", "1800"),
    ("vendorread.max_age_s", "2400"),
    ("vendorread.poll_s", "600"),
    ("golimits.poll_s", "21600"),
    ("vendorread.record_name", r#""vendor-usage.json""#),
    ("vendorread.state_walls", "true"),
    ("vendorread.enabled", "true"),
    ("vendorread.first_s", "90"),
    ("vendorread.timeout_s", "20"),
    // How long the vendor pass's one worker (its probe, off duty 5's clock) may run before a look at it answers Failed
    // naming it; no second worker starts either way. One poll: a probe still running when its next poll comes due is late.
    ("vendorread.inflight_cap_s", "600"),
    ("orcaread.max_age_s", "1200"),
    ("capacity.probe_interval_s", "300"),
    ("capacity.native_history", r#""~/.cache/fleet/native-usage-history.jsonl""#),
    ("capacity.native_fresh_s", "4200"),
    ("capacity.rule_word_days", "1"),
    ("home.intent_log_file", r#""intent-log.txt""#),
    ("capacity.expiry_notice_lead_s", "86400"),
    ("capacity.expiry_notice_state_file", r#"".state/cap-expiry-notice.json""#),
    ("capacity.expiry_notice_state_max_bytes", "1048576"),
    ("usageread.interval_s", "600"),
    ("orcaread.enabled", "true"),
    ("orcaread.first_s", "60"),
    ("orcaread.poll_s", "300"),
    ("orcaread.timeout_s", "30"),
    ("orcaread.refresh_min_s", "900"),
    ("orcaread.refresh_max_s", "3600"),
    ("orcaread.record_name", r#""longtail-usage.json""#),
    ("orcaread.history_name", r#""longtail-usage-history.jsonl""#),
    // The status lines' own readings, shown beside the pane host's (statusreading.rs).
    ("statusline.dir", r#""{global}/.state/statusline""#),
    ("statusline.reading_max_age_s", "3600"),
    ("statusline.differ_pct", "3"),
    ("usageread.enabled", "true"),
    ("usageread.first_s", "45"),
    ("usageread.poll_s", "60"),
    ("usageread.max_per_tick", "2"),
    ("usageread.cooldown_default_s", "900"),
    ("usageread.cooldown_max_s", "3600"),
    ("usageread.pace_windows", r#"["1h", "24h"]"#),
    ("usageread.reset_field_words", r#"["reset"]"#),
    ("usageread.reset_field_skip", r#"["resets_at", "reset_at"]"#),
    ("usageread.keepalive_client", r#""claude""#),
    ("usageread.keepalive_min_s", "1800"),
    ("usageread.keepalive_timeout_s", "90"),
    ("usageread.stale_alarm_s", "2700"),
    // Off: an account no seat runs on reads unused and never breaks the alarm; on: every held account pages.
    ("usageread.alarm_unused_accounts", "false"),
    // Days past its last good reading after which a held account no seat runs on reads unused, never the red STALE.
    ("accounts.unused_retired_days", "14"),
    ("stack.wake_min", "10.0"),
    ("stack.lead_seat", r#""""#),
    ("tasks.trunk_keeper.escalation_seat", r#""""#),
    ("orcaread.merged_families", r#"["grok=cursor"]"#),
    ("orcaread.skip_providers", r#"["claude", "codex"]"#),
    ("orcaread.retired_providers", r#"["muse", "minimax", "zcode", "kimi"]"#),
    ("evenpace.reset_drop_pct", "2"),
    ("capacity.native_history", r#""~/.cache/fleet/native-usage-history.jsonl""#),
    ("quota.claude_homes", r#""~/.claude-homes""#),
    (
        "planner.usage_record",
        r#""~/.cache/fleet/usage-reader.json""#,
    ),
    ("planpace.error_window_s", "600"),
    ("planpace.max_age_s", "300"),
    ("planpace.refresh_s", "15"),
    ("planpace.first_read_bytes", "8388608"),
    ("planpace.skip_agents", r#"["Python-urllib"]"#),
    ("planpace.fair_minutes", "2"),
    ("planpace.fair_delay_max_s", "20"),
    ("planpace.headroom_cut_share", "0.85"),
    ("planpace.error_share_hold", "0.03"),
    ("planpace.error_min_calls", "50"),
    ("planpace.headroom_raise_share", "0.7"),
    ("planpace.target_step_s", "60"),
    ("planpace.target_step_up", "2"),
    ("planpace.target_cut", "0.8"),
    ("planpace.target_max", "64"),
    ("planpace.death_scan_age_s", "14400"),
    ("planpace.death_marks", r#"["Request rejected (429)","terminated early due to an API error"]"#),
    ("planpace.key_fields", r#"["provider","plan"]"#),
    ("planpace.limits_file", r#""{global}/providers/planpace/config.json""#),
    ("planpace.usage_dir", r#""{global}/eval/usage""#),
    ("planpace.state_file", r#""{global}/.state/planpace-targets.json""#),
    // The bound each read of the limits record, a provider card and the kept targets is held to (fleetd_infra::fs::read_no_follow).
    ("planpace.record_max_bytes", "1048576"),
    // Bytes one read of the resident's inotify queue takes (fleetd_infra::wait::Waiter; at least one record with a name).
    ("planner.watch_buffer_bytes", "65536"),
    ("planner.settings_lock_wait_s", "5.0"),
    ("planner.settings_lock_poll_s", "0.02"),
    ("usagestated.wall_pct", "100"),
    ("usagestated.wall_ttl_h", "12"),
    ("usagestated.stand_in_max_age_s", "43200"),
    // The live meter that covers a stated family a person typed under another word: such rows never stand as a second
    // pool beside the meter's own.
    ("usagestated.meter_families", r#"["gemini=antigravity"]"#),
    // The board folds a pool that does not read and whose newest reading is older than this (or whose every seat is
    // retired) into one line, its UNKNOWN mode with it (board.rs fold_unread); 0 folds none.
    ("capacity.board.fold_unread_s", "86400"),
    // Meters the owner cancelled (`meter=why`): every capacity surface drops them and names them once (offboard.rs).
    ("capacity.offboarded_meters", r#"[]"#),
    // A pane-host account no seat record ever drew is an account seen, not a fleet pool (offboard.rs drop_unused).
    ("capacity.hide_unused_accounts", "true"),
    ("evenpace.reset_tolerance_s", "300"),
    ("usagestated.lock_wait_s", "30.0"),
    ("usagestated.lock_poll_s", "0.005"),
    ("accounts.store", "true"),
    ("accounts.store_root", r#""{global}/accounts/claude""#),
    ("accounts.retire_suffix", r#"".retired-%Y-%m-%d""#),
    ("accounts.fleet_home_path", r#""{fleet}/fleet-claude-home""#),
    ("accounts.fleet_home_history_file", r#""fleet-home-targets.json""#),
    ("accounts.fleet_home_history_max", r#"8"#),
    ("autoswitch.state_file", r#""autoswitch.json""#),
    ("autoswitch.lock_file", r#""autoswitch.lock""#),
    ("autoswitch.log_file", r#""autoswitch.log""#),
    ("autoswitch.answer_s", "20"),
    ("autoswitch.chat_room", r#""alerts""#),
    ("autoswitch.chain_warn_s", "259200"),
    ("autoswitch.login_end_leave_s", "21600"),
    ("autoswitch.push_alarm_classes", r#"["verify","headroom","account_question"]"#),
    ("autoswitch.push_title", r#""fleet autoswitch""#),
    ("autoswitch.off_home_gauge_max", r#"4"#),
    ("autoswitch.off_home_move", r#"true"#),
    ("autoswitch.rehomed_seats_hold", r#"true"#),
    ("autoswitch.refusal_words", r#"["weekly limit"]"#),
    ("autoswitch.refusal_window_s", r#"600"#),
    ("autoswitch.refusal_min", r#"2"#),
    ("autoswitch.kick_settle_s", r#"15"#),
    ("autoswitch.resume_lookback_s", r#"21600"#),
    // The helpers a usage limit ended, named to their parent once the wall is over (autoswitch/helpers.rs).
    ("autoswitch.helper_refusal_words", r#"["weekly limit","session limit","5-hour limit"]"#),
    ("autoswitch.helpers_line", r#""[fleet] These background helpers of yours ended on a usage limit that is over now, and are not running: {helpers}. SendMessage to each: go on from where you stopped, look at git status first. Never start one again: its context and files carry on.""#),
    ("autoswitch.agy_enabled", r#"true"#),
    ("autoswitch.agy_seats", r#"["fleet-main-neon"]"#),
    ("autoswitch.agy_accounts", r#"["acct1=","acct2=HOME=~/.fleet/agy-homes/acct2 XDG_CONFIG_HOME=~/.fleet/agy-homes/acct2/.config AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"]"#),
    ("autoswitch.agy_orca_accounts", r#"[]"#),
    ("autoswitch.agy_source", r#""auto""#),
    ("autoswitch.agy_same_account_reset_s", r#"60"#),
    ("autoswitch.agy_same_account_fraction", r#"0.02"#),
    ("autoswitch.agy_proof_retry_s", r#"3600"#),
    // The choice between two logins with room (autoswitch/agy/pick.rs): burn_first or keep, how many times the week left per
    // day elsewhere must be to be worth a relaunch, and how long a move then stands.
    ("autoswitch.agy_pick", r#""burn_first""#),
    ("autoswitch.agy_pick_margin", r#"1.25"#),
    ("autoswitch.agy_pick_min_stay_s", r#"21600"#),
    ("autoswitch.agy_weekly_floor", r#"0"#),
    ("autoswitch.agy_weekly_bucket", r#""gemini-weekly""#),
    ("autoswitch.agy_usage_timeout_s", r#"60"#),
    ("capacity.agy_lanes_per_100pct", r#"10"#),
    ("capacity.agy_lanes_max", r#"20"#),
    ("capacity.unbound_seat_draws", "false"),
    ("pace.main_window_s", "7200"),
    ("pace.main_over_ratio", "1.25"),
    ("pace.main_stop_window_s", "86400"),
    ("pace.main_stop_ratio", "1.5"),
    ("pace.main_min_rest_s", "900"),
    ("pace.main_max_rest_s", "10800"),
    ("pace.main_rest_enabled", "true"),
    ("pace.main_multi_seat", "true"),
    ("autoswitch.codex_pace_enabled", "true"),
    ("autoswitch.prewall_drain_min", "30"),
    ("autoswitch.prewall_drain_refuse", "true"),
    ("pace.main_burst", r#"[]"#),
    ("autoswitch.agy_usage_record", r#""agy-usage.json""#),
    // How long the agy usage record keeps each account's samples (agymeter.rs `with_history`): the meter-read pools' pace.
    ("autoswitch.agy_usage_history_s", "86400"),
    ("autoswitch.agy_usage_max_age_s", r#"1200"#),
    ("autoswitch.agy_usage_first_s", r#"60"#),
    ("autoswitch.agy_usage_poll_s", r#"900"#),
    ("autoswitch.agy_binary", r#""agy""#),
    ("autoswitch.agy_settle_s", r#"900"#),
    ("autoswitch.agy_wall_quiet_s", r#"120"#),
    ("autoswitch.agy_start_s", r#"120"#),
    ("autoswitch.agy_resume_prompt", r#""You were cut off by the agy account wall at {at}: account {from} is spent for the week, so you now run on account {account}, resumed on this same conversation. Re-read your last turn and your in-flight lanes, re-arm your beacon, and re-check every builder or subagent that was mid-run: they died with your old process, so relaunch any whose work did not finish. Then continue.""#),
    ("autoswitch.agy_data_dir", r#"".gemini/antigravity-cli""#),
    ("autoswitch.agy_home_own", r#"[".gemini",".config/antigravity"]"#),
    ("autoswitch.agy_shared", r#"["conversations","brain","implicit","annotations","knowledge","conversation_summaries.db","history.jsonl","scratch","worktrees","settings.json"]"#),
    ("switchrule.hard_wall_pct", r#"100"#),
    ("switchrule.blind_destination", r#"false"#),
    ("switchrule.proof_models", r#"["opus","fable"]"#),
    ("switchrule.proof_fresh_s", r#"1800"#),
    ("switchrule.require_live_reading", r#"true"#),
    ("switchrule.week_room_pct", r#"90"#),
    ("switchrule.session_room_pct", r#"70"#),
    ("switchrule.reading_stale_pct", r#"80"#),
    ("switchrule.reading_max_age_s", r#"86400"#),
    ("switchrule.pool_plan", r#""Max""#),
    ("switchrule.excluded_homes", r#"[]"#),
    ("switchrule.reset_assumed_pct", r#"0"#),
    ("switchrule.fallback_order", r#"[]"#),
    ("switchrule.last_resort_homes", r#"[]"#),
    ("switchrule.notice_round_s", r#"3600"#),
    ("switchrule.session_wall_pct", r#"95"#),
    ("switchrule.week_wall_pct", r#"99.5"#),
    ("capacity.observed_readings", r#"[]"#),
    ("seats.integrator_seat", r#""""#),
    ("seats.orca_switch_guard", r#""warn""#),
    ("autoswitch.state_max_bytes", "16777216"),
    ("autoswitch.claude_json_max_bytes", "16777216"),
    ("autoswitch.token_margin_s", "60"),
    ("autoswitch.refusal_tail_bytes", "1048576"),
    ("autoswitch.resume_tail_bytes", "8388608"),
    ("autoswitch.dialog_settle_s", "1.0"),
    ("autoswitch.dialog_last_rows", "6"),
    ("autoswitch.dialog_auto_send", "true"),
    // Claude Code's account question after a switch (2.1.347: "This session belongs to another account"). Copying shares
    // the seat's conversation with the account the fleet home now burns, so answering it is the owner's choice: true chooses
    // "Copy to <that account> and continue", then "Continue"; false presses nothing and tells the seat's lead once.
    ("autoswitch.account_copy_auto_send", "false"),
    // Seats and projects that question is never answered for, whatever else holds: ones with an account of their own, or customer data.
    ("autoswitch.account_copy_never", "[]"),
    // Whose conversations may be copied though the switch holds the account out; and who hears of a question left standing.
    ("autoswitch.account_copy_shared", "[]"),
    ("console.voice_front_lead", r#""""#),
    // How many rows of a refused account question's screen the state file keeps, as the next cure's fixture. 0 keeps none.
    ("autoswitch.account_question_rows_max", "24"),
    // How long after the fleet home moved each pass still looks for that question: Claude Code asks at a seat's next
    // message, which can come hours after the switch was recorded. 0 looks only until the switch is recorded.
    ("autoswitch.account_question_look_s", "604800"),
    // How long after the fleet home moved a kick's pass goes on looking for that question, and how often (Kicker
    // follow_questions): the question comes at a seat's next message, minutes before the timer's next pass. 0 turns it off.
    ("autoswitch.account_question_follow_s", "300"),
    ("autoswitch.account_question_follow_every_s", "20"),
    // How many passes running may leave a switch unrecorded before the lead of a seat holding it is paged, once per
    // streak (claude_switch unrecorded_streak). 0 never pages.
    ("autoswitch.unrecorded_page_passes", "3"),
    // Just before the wall (autoswitch/near_wall.rs, Kicker watch_wall): the weekly percent the looks between two passes begin
    // at, how often and for how long after a pass they go on (0 is off), how long before the computed 100 the account is
    // left at the latest, and the minutes a percent taken when none was measured or the reading is past orcaread.max_age_s.
    ("autoswitch.wall_look_pct", "98"),
    ("autoswitch.wall_look_every_s", "60"),
    ("autoswitch.wall_look_for_s", "600"),
    ("autoswitch.wall_margin_s", "60"),
    ("autoswitch.wall_pace_default_min", "5"),
    ("autoswitch.owner_home", r#""~/.claude""#),
    ("tokencost.cache_read_ratio", "0.1"),
    ("tokencost.cache_write_5m_ratio", "1.25"),
    ("tokencost.cache_write_1h_ratio", "2.0"),
    (
        "tokencost.model_prices",
        r#"["claude-opus-5-6:4/20", "claude-opus-5-5:4/20", "claude-fable-5-2:8/40", "claude-sonnet-5-6:2/10", "claude-sonnet-5-5:2/10", "claude-haiku-5-5:0.1/0.5", "claude-haiku-4-5-20251001:1/5", "deepseek-v4.1-flash:0.3/1.2", "glm-5.3:1.4/4.4", "gpt-6.1-sol:2/10", "gpt-6.2-sol:2/10", "gpt-6-luna:0.1/0.5", "gpt-6.2-astra:8/40", "gpt-image-2:8/30"]"#,
    ),
    ("seatconfig.code_mode_seats", "[]"),
    ("seatconfig.claude_homes", r#"["{fleet_home}/fleet-claude-home"]"#),
    ("codemode.hours", "24.0"),
    ("codemode.lookback_hours", "48.0"),
    ("codemode.slack_s", "3600.0"),
    ("codemode.seek_grain_bytes", "1048576"),
    ("codemode.seek_probe_lines", "64"),
    ("codemode.read_chunk_bytes", "8388608"),
    ("codemode.cursor_idle_s", "86400.0"),
    // The head a cursor keeps beside the file's identity: a file truncated and regrown in place reads cold.
    ("codemode.head_bytes", "4096"),
    ("seat.helper_kind_models", r#"["build=claude-sonnet-5-6", "cure=claude-sonnet-5-6", "sweep=claude-sonnet-5-6", "read=claude-sonnet-5-6", "guard=claude-opus-5-6", "path=claude-opus-5-6", "login=claude-opus-5-6", "deletion=claude-opus-5-6", "design=claude-opus-5-6", "long-build=claude-opus-5-6", "last-read=claude-opus-5-6"]"#),
    ("seat.helper_kind_model_wins", "true"),
    ("agentcost.retain_h", "48"),
    ("agentcost.window_h", "24"),
    ("agentcost.checkpoint_every_s", "600"),
    ("agentcost.cache_lifetime_s", "3600"),
    ("agentcost.read_wall_s", "20"),
    ("contextcost.window_h", "24"),
    ("contextcost.retain_h", "48"),
    ("contextcost.refresh_s", "60"),
    ("contextcost.compaction_min_input", "50000"),
    ("contextcost.compaction_min_output", "1500"),
    ("contextcost.cached_weight", r#"["*:0.1"]"#),
    ("contextcost.output_weight", r#"["*:8"]"#),
    ("keyspend.cutoff_rows", r#""skip""#),
    ("seats.facts_publish_s", "300"),
    ("seats.facts_cold_fold_mb_s", "8"),
    ("seats.transcript_tail_bytes", "262144"),
    ("proxyusage.axes_retain_s", "7200"),
    ("proxyusage.axes_slack_s", "1800"),
    ("proxyusage.bucket_s", "60"),
    ("proxyusage.retain_s", "691200"),
    ("burn.pass_unit", r#""fleet-proxywatch""#),
    ("timerhealth.cadence", r#"["none"]"#),
    ("proxywatch.interval_s", "900"),
    ("proxywatch.cache_fresh_margin_s", "600"),
    ("proxywatch.pass_enabled", "true"),
    ("proxywatch.first_delay_s", "30"),
    ("proxywatch.dark_every_s", "60"),
    ("proxywatch.probe_timeout_s", "6"),
    ("proxywatch.canary_timeout_s", "30"),
    ("proxywatch.canary_reply_cap", "8"),
    ("proxywatch.canary_workers", "16"),
    ("proxywatch.canary_models", "[]"),
    ("proxywatch.canary_skip_families", r#"["cursor","openrouter"]"#),
    // A codex proxy's quota cooldown on an account the vendor's reading says is allowed again (proxyquota.rs).
    ("proxywatch.quota_clear_enabled", "true"),
    ("proxywatch.quota_clear_proxies", r#"["*"]"#),
    ("proxyusage.secret_file", r#""mgmt.token""#),
    ("proxyusage.timeout_s", "2"),
    ("codexpace.bonus_tokens_per_credit", "0"),
    ("codexbudget.usage_url", r#""https://chatgpt.com/backend-api/wham/usage""#),
    ("codexbudget.probe_timeout_s", "15"),
    ("codexbudget.soft_ceiling_pct", "90"),
    ("codexpace.window_h", "6"),
    ("codexpace.weight_span_s", "604800"),
    ("codexpace.weight_min_delta_pct", "3"),
    ("codexpace.weight_carry_max_age_s", "604800"),
    ("codexpace.restore_fraction", "0.5"),
    ("codexpace.top_seats_s", "10800"),
    ("codexpace.top_seats", "3"),
    ("codexpace.top_seat_min_share", "0.05"),
    ("codexpace.history_keep_s", "691200"),
    ("codexpace.history_max_bytes", "4194304"),
    ("codexpace.plan_change_at", r#""""#),
    ("codexpace.credit_expiry_from", r#""""#),
    ("evenpace.refresh_slack_s", "30"),
    ("paceloop.poll_s", "60"),
    ("seat.codex_pacing_exemption_until", r#""2026-10-31""#),
    ("evenpace.snapshot_name", r#""even-pace.json""#),
    ("proxy.freeze_record_dir", r#""freeze""#),
    ("seat_availability.cgroup_root", r#""/sys/fs/cgroup""#),
    ("seat_availability.overdue_grace_s", "300"),
    ("poolfold.dry_window", r#""24h""#),
    // fold::pace_basis: a burst or lull that departs from the dry window's pace by this ratio reads the recent pace;
    // autoswitch/near_wall.rs carries a reading near the wall forward at the longest pace measured inside the window.
    ("capacity.pace.recent_window_s", "7200"),
    ("capacity.pace.recent_ratio", "2.0"),
    ("claudepace.baseline_capacity_weight", "1"),
    ("capacity_pool.account_classes", r#"["pro","team"]"#),
    ("capacity_pool.wall_min_hours", "168"),
    ("burnflags.walled_until_max_s", "21600"),
    ("burnflags.change_dwell_s", "1200"),
    ("burnflags.elapsed_lead_pct", "25"),
    ("proxy.freeze_on_wall", "true"),
    // The bound one read of a burn record is held to, and how long `fleet burn certify` waits for its store's lock.
    ("burn.record_max_bytes", "16777216"),
    ("burn.certify_lock_wait_s", "5"),
    ("proxyusage.seek_slack_s", "86400"),
    ("quota.codex_homes", r#""~/.codex-homes""#),
    ("codexhomes.baseline_pro_seats", "3"),
    ("codexhomes.baseline_other_seats", "1"),
    ("codexhomes.tail_bytes", "65536"),
    ("fleetd.stat_racy_s", "2"),
];

/// One read of the overrides over the defaults.
#[derive(Clone, Debug)]
pub struct Settings {
    doc: std::sync::Arc<Map<String, Value>>,
}

type SettingsStamp = fleetd_infra::filecache::FileStamp;
type SettingsEntry = (std::path::PathBuf, SettingsStamp, std::sync::Arc<Map<String, Value>>);

fn settings_cache() -> &'static std::sync::Mutex<Vec<SettingsEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<SettingsEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// `file` with each keyed words setting (`"keyed": true` in the shipped catalog, the same law fleetd-seats' `read_settings_cached` and the store's resolver apply) merged over its shipped default by word, as `fleet settings get` answers it: an override of one word never takes the others off the list.
fn by_word(file: &std::sync::Arc<Map<String, Value>>) -> std::sync::Arc<Map<String, Value>> {
    let words = |v: &Value| v.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>();
    let mut map = (**file).clone();
    for (key, default) in DEFAULTS {
        let Ok(decoded) = fleetd_infra::json::decode::<Value>(default.as_bytes()) else { continue };
        let Some(base) = words(&decoded) else { continue };
        let Some(raw) = map.get(*key) else { continue };
        if let Some(merged) = fleetd_infra::settings_keyed::resolve_delta(&base, raw) {
            map.insert((*key).to_owned(), merged.into());
            continue;
        }
        let Some(over) = words(raw) else { continue };
        if !keyed(key) {
            continue;
        }
        map.insert((*key).to_owned(), fleetd_infra::settings_keyed::merge_words(&base, &over).into());
    }
    std::sync::Arc::new(map)
}

/// Whether `key` is a keyed words setting: `"keyed": true` on its entry in the shipped fleet catalog (the same list
/// `fleet settings get` answers over).
fn keyed(key: &str) -> bool {
    static KEYED: std::sync::OnceLock<std::collections::BTreeSet<String>> = std::sync::OnceLock::new();
    KEYED
        .get_or_init(|| {
            let catalog = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
            catalog
                .all_key_names()
                .into_iter()
                // The catalog holds duty 11's own value type (PyJson), not serde_json's.
                .filter(|k| catalog.entry(k).is_some_and(|e| e.get("keyed") == Some(&fleetd_store::settings::val::Value::Bool(true))))
                .collect()
        })
        .contains(key)
}

impl Settings {
    /// The overrides at `root`. An absent file is no override; a file that does not read is an error the caller says as
    /// UNKNOWN, never a silent fall back to the defaults.
    pub fn load(root: &Path) -> Result<Settings, String> {
        use std::os::unix::fs::MetadataExt;
        let path = root.join(OVERRIDES);
        let stat = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => {
                let stamp = fleetd_infra::filecache::FileStamp::from_meta(&m);
                let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
                let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
                Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
            }
            _ => None,
        };
        if let Some((stamp, true)) = stat {
            let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
                let doc = std::sync::Arc::clone(&held[pos].2);
                fleetd_infra::filecache::touch(&mut held, pos);
                return Ok(Settings { doc });
            }
        }
        match fleetd_infra::fs::read_no_follow(&path, OVERRIDES_MAX_BYTES, false) {
            Ok((bytes, _)) => {
                let raw = std::sync::Arc::new(
                    fleetd_infra::json::decode::<Map<String, Value>>(&bytes)
                        .map_err(|e| format!("{OVERRIDES} does not read: {e}"))?,
                );
                let doc = by_word(&raw);
                if let Some((stamp, true)) = stat {
                    let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
                    fleetd_infra::filecache::hold_newest(&mut held, 16, (path, stamp, std::sync::Arc::clone(&doc)), |a, b| a.0 == b.0);
                }
                Ok(Settings { doc })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::empty()),
            Err(e) => Err(format!("{OVERRIDES} does not read: {e}")),
        }
    }

    pub fn empty() -> Settings {
        Settings { doc: std::sync::Arc::new(Map::new()) }
    }

    pub fn from_doc(doc: Map<String, Value>) -> Settings {
        Settings { doc: by_word(&std::sync::Arc::new(doc)) }
    }

    /// Typed settings reader backed by this override document and `SettingSpec` definitions.
    pub fn spec(&self) -> fleetd_infra::settings_spec::SpecReader<'_> {
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        fleetd_infra::settings_spec::SpecReader::from_map(&self.doc, now)
    }

    /// Whether a setting of this root names the key, so its value is not only the shipped one.
    pub(crate) fn overridden(&self, key: &str) -> bool {
        self.doc.contains_key(key)
    }

    /// A key's value: the override, else its default (Null for a key this duty does not declare).
    pub fn get(&self, key: &str) -> Value {
        self.doc.get(key).cloned().or_else(|| Self::shipped(key)).unwrap_or(Value::Null)
    }

    fn shipped(key: &str) -> Option<Value> {
        DEFAULTS
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| fleetd_infra::json::decode(v.as_bytes()).ok())
            .or_else(|| {
                fleetd_infra::settings_spec::planner::ALL
                    .iter()
                    .find(|spec| spec.key == key)
                    .map(|spec| spec.kind.default_json())
            })
    }

    /// Compose the store's timed view with this duty's shipped fallback, without changing its raw readers.
    pub(crate) fn effective_at(&self, now: f64) -> impl Fn(&str) -> Option<Value> + '_ {
        let doc = val::map(self.doc.iter().map(|(key, value)| (key.as_str(), val::from_serde(value))).collect());
        move |key| timed::view(&doc, key, now).value.as_ref().map(val::to_serde).or_else(|| Self::shipped(key))
    }

    /// A words setting as its words: strings only, the `none` sentinel dropped.
    pub fn words(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .filter(|w| *w != "none")
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn text(&self, key: &str) -> String {
        self.get(key).as_str().unwrap_or_default().to_owned()
    }

    pub fn number(&self, key: &str) -> Option<f64> {
        self.get(key).as_f64()
    }

    /// `proxy.provider` above the proxy passes' own switches.
    pub fn own_proxy(&self) -> bool {
        fleetd_infra::parts::own_proxy(self.get(fleetd_infra::parts::PROXY).as_str())
    }

    pub fn flag(&self, key: &str) -> bool {
        self.get(key).as_bool().unwrap_or(false)
    }

    /// The setting that keeps the usage reader behind `switch` from running, None while it may run: `usage.meters` first
    /// (`none` rests every reader, `orca` every one that asks a vendor itself), then the reader's own switch.
    pub fn meter_off(&self, switch: &'static str) -> Option<&'static str> {
        let rests = match self.text("usage.meters").as_str() {
            "none" => true,
            "orca" => !matches!(switch, "orcaread.enabled" | "usageread.enabled" | "autoswitch.agy_enabled"),
            _ => false,
        };
        if rests { Some("usage.meters") } else { (!self.flag(switch)).then_some(switch) }
    }

    /// A path setting resolved beneath `root` (an absolute value stands as typed).
    pub fn path(&self, root: &Path, key: &str) -> PathBuf {
        root.join(self.text(key))
    }
}

/// The file exactly as written, never the merge a reader answers: the write path replaces the whole file, so it reads
/// and writes the words on disk (the same rule the seats cure left its writer under).
pub(crate) fn read_doc_raw(root: &Path) -> Result<Map<String, Value>, String> {
    let path = root.join(OVERRIDES);
    match fleetd_infra::fs::read_no_follow(&path, OVERRIDES_MAX_BYTES, false) {
        Ok((bytes, _)) => fleetd_infra::json::decode::<Map<String, Value>>(&bytes)
            .map_err(|e| format!("{OVERRIDES} does not read: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("{OVERRIDES} does not read: {e}")),
    }
}

/// Write `key` = `value` (a words list; empty follows the shipped default) through the settings writer, with its lock, ledger
/// row and version. `before` is what the caller judged against: a write whose standing value moved meanwhile is refused,
/// never merged over.
pub fn write_words(root: &Path, key: &str, before: &[String], value: &[String], who: &str, why: &str) -> Result<(), String> {
    Product::fleet(root, None, Catalog::shipped_fleet_arc()).rewrite_words(key, who, why, &mut |_| {
        // Read as this duty reads it, and refused when it does not read.
        if Settings::from_doc(read_doc_raw(root)?).words(key) != before {
            return Err(format!("{key} moved while this write was judged; nothing written, ask again"));
        }
        Ok(value.to_vec())
    }).map(|_| ())
}

/// The settings-ledger rows for `key`, oldest first: (`change` before, after, why, who, ts). An absent ledger has none.
/// The ledger is read a line at a time (`fleetd_infra::lines`), never whole, and cached incrementally per path+key
/// using `(dev, ino, offset)` + 256-byte head/tail fingerprints so warm `capacity-probe` and `publisher` passes read
/// only appended bytes while still refusing symlinks and detecting any in-place rewrite or truncation.
pub fn ledger_rows(root: &Path, key: &str) -> Result<Vec<Value>, String> {
    let mut got = ledger_rows_many(root, &[key])?;
    Ok(got.remove(key).unwrap_or_default())
}

const LEDGER_ROWS_MAX_FILES: usize = 8;
const LEDGER_ROWS_MAX_KEYS_PER_FILE: usize = 64;
const LEDGER_ROWS_MAX_BYTES: usize = 8 << 20;
const LEDGER_ROWS_MAX_KEY_BYTES: usize = 2 << 20;
const LEDGER_FINGERPRINT_BYTES: u64 = 256;

struct LedgerFileEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    offset: u64,
    marks: (Vec<u8>, Vec<u8>),
    /// `key -> (last_used_tick, approx_bytes, rows)` for complete `\n`-terminated lines up to `offset`.
    tracked: std::collections::HashMap<String, (u64, usize, Vec<Value>)>,
    approx_bytes: usize,
}

#[derive(Default)]
struct LedgerRowsCache {
    tick: u64,
    total_bytes: usize,
    files: std::collections::HashMap<PathBuf, LedgerFileEntry>,
}

impl LedgerRowsCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn drop_path(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_to(&mut self, keep_bytes: usize, keep_files: usize) {
        while self.files.len() > keep_files || self.total_bytes > keep_bytes {
            let Some(oldest) = self
                .files
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(p, _)| p.clone())
            else {
                break;
            };
            self.drop_path(&oldest);
        }
    }
}

static LEDGER_ROWS_CACHE: std::sync::OnceLock<std::sync::Mutex<LedgerRowsCache>> =
    std::sync::OnceLock::new();

fn ledger_rows_cache() -> &'static std::sync::Mutex<LedgerRowsCache> {
    LEDGER_ROWS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "planner.settings.ledger_rows_cache",
                "settings.rs:LEDGER_ROWS_CACHE",
                "incremental fingerprint-verified settings-changes.jsonl per-key cache",
            )
            .bound(LEDGER_ROWS_MAX_FILES * LEDGER_ROWS_MAX_KEYS_PER_FILE)
            .bound_bytes(LEDGER_ROWS_MAX_BYTES as u64);
            let Some(cache) = LEDGER_ROWS_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(cache, |r, c| {
                let keys: usize = c.files.values().map(|f| f.tracked.len()).sum();
                r.entries(keys).bytes(c.total_bytes as u64)
            })])
        });
        std::sync::Mutex::new(LedgerRowsCache::default())
    })
}

fn ledger_marks(file: &mut std::fs::File, offset: u64) -> Option<(Vec<u8>, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let n = offset.min(LEDGER_FINGERPRINT_BYTES) as usize;
    let mut head = vec![0u8; n];
    if n > 0 {
        file.seek(SeekFrom::Start(0)).ok()?;
        file.read_exact(&mut head).ok()?;
    }
    let mut tail = vec![0u8; n];
    if n > 0 {
        file.seek(SeekFrom::Start(offset - n as u64)).ok()?;
        file.read_exact(&mut tail).ok()?;
    }
    Some((head, tail))
}

fn row_approx_bytes(v: &Value) -> usize {
    fleetd_infra::heap::bytes_of(v) as usize + std::mem::size_of::<Value>()
}

fn entry_approx_bytes(path: &Path, entry: &LedgerFileEntry) -> usize {
    let base = path.as_os_str().len()
        + entry.marks.0.len()
        + entry.marks.1.len()
        + 128;
    let keys: usize = entry
        .tracked
        .iter()
        .map(|(k, (_, b, _))| k.len() + b + 64)
        .sum();
    base.saturating_add(keys)
}

/// Stream lines from `start` of `file`, delivering complete `\n`-terminated rows into `complete`
/// (returning the new end offset after the last complete line) and any trailing unterminated row
/// into `trailing` without advancing `complete_end` past it.
fn scan_ledger_span(
    file: &mut std::fs::File,
    start: u64,
    keys_before_split: &[String],
    split_offset: u64,
    keys_after_split: &[String],
    complete: &mut std::collections::BTreeMap<String, Vec<Value>>,
    trailing: &mut std::collections::BTreeMap<String, Vec<Value>>,
) -> Result<u64, String> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("the settings ledger did not read ({e})"))?;
    let mut reader = fleetd_infra::lines::Lines::new(&*file, start);
    let mut complete_end = start;
    while let Some(line) = reader
        .next_line()
        .map_err(|e| format!("the settings ledger did not read ({e})"))?
    {
        if line.over_long {
            return Err("the settings ledger did not read (a line past fleetd.ledger_line_max_bytes)".to_owned());
        }
        let raw = line.bytes().strip_suffix(b"\r").unwrap_or_else(|| line.bytes());
        let text = std::str::from_utf8(raw)
            .map_err(|_| "the settings ledger did not read (stream did not contain valid UTF-8)".to_owned())?;
        let active = if line.at < split_offset { keys_before_split } else { keys_after_split };
        if !active.is_empty() && active.iter().any(|k| text.contains(k.as_str())) {
            if let Ok(row) = fleetd_infra::json::decode::<Value>(text.as_bytes()) {
                if let Some(rk) = row["key"].as_str() {
                    if active.iter().any(|k| k == rk) {
                        let dest = if line.terminated { &mut *complete } else { &mut *trailing };
                        dest.entry(rk.to_owned()).or_default().push(row);
                    }
                }
            }
        }
        if line.terminated {
            complete_end = line.at.saturating_add(line.len);
        }
    }
    Ok(complete_end)
}

/// Read rows for several keys of `<root>/settings-changes.jsonl` in at most one ledger pass, backed by a
/// bounded incremental per-path+key cache verified by `(dev, ino, offset)` and 256-byte head/tail marks.
pub(crate) fn ledger_rows_many(
    root: &Path,
    keys: &[&str],
) -> Result<std::collections::BTreeMap<String, Vec<Value>>, String> {
    let path = root.join(LEDGER);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    // fail-open-allow: NotFound is the absent ledger; every other open error is carried to the caller.
    let mut file = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut guard) = ledger_rows_cache().lock() {
                guard.drop_path(&path);
            }
            return Ok(std::collections::BTreeMap::new());
        }
        Err(e) => {
            if let Ok(mut guard) = ledger_rows_cache().lock() {
                guard.drop_path(&path);
            }
            return Err(format!("the settings ledger did not read ({e})"));
        }
    };
    let meta = match file.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            if let Ok(mut guard) = ledger_rows_cache().lock() {
                guard.drop_path(&path);
            }
            return Err("the settings ledger did not read (not a regular file)".to_owned());
        }
        Err(e) => {
            if let Ok(mut guard) = ledger_rows_cache().lock() {
                guard.drop_path(&path);
            }
            return Err(format!("the settings ledger did not read ({e})"));
        }
    };
    let wanted: Vec<String> = {
        let mut set = std::collections::BTreeSet::new();
        for &k in keys {
            if !k.is_empty() {
                set.insert(k.to_owned());
            }
        }
        set.into_iter().collect()
    };
    if wanted.is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    let len = meta.len();

    // Extract any existing cached entry for `path` without holding the global cache lock during file I/O.
    let prior = ledger_rows_cache()
        .lock()
        .ok()
        .and_then(|mut guard| {
            guard.files.remove(&path).inspect(|old| {
                guard.total_bytes = guard.total_bytes.saturating_sub(old.approx_bytes);
            })
        });

    let valid_prior = prior.filter(|entry| {
        entry.dev == dev
            && entry.ino == ino
            && entry.offset <= len
            && ledger_marks(&mut file, entry.offset).as_ref() == Some(&entry.marks)
    });

    let mut entry = match valid_prior {
        Some(mut entry) => {
            let missing: Vec<String> = wanted
                .iter()
                .filter(|k| !entry.tracked.contains_key(k.as_str()))
                .cloned()
                .collect();
            let mut complete = std::collections::BTreeMap::new();
            let mut trailing = std::collections::BTreeMap::new();
            let new_offset = if missing.is_empty() {
                if len > entry.offset {
                    let all_tracked: Vec<String> = entry.tracked.keys().cloned().collect();
                    scan_ledger_span(
                        &mut file,
                        entry.offset,
                        &[],
                        entry.offset,
                        &all_tracked,
                        &mut complete,
                        &mut trailing,
                    )?
                } else {
                    entry.offset
                }
            } else {
                let mut all_after: std::collections::BTreeSet<String> =
                    entry.tracked.keys().cloned().collect();
                all_after.extend(missing.iter().cloned());
                let after_vec: Vec<String> = all_after.into_iter().collect();
                scan_ledger_span(
                    &mut file,
                    0,
                    &missing,
                    entry.offset,
                    &after_vec,
                    &mut complete,
                    &mut trailing,
                )?
            };
            // Merge newly read complete rows into entry.tracked; build caller answer including trailing.
            let mut out = std::collections::BTreeMap::new();
            for (k, new_rows) in complete {
                let extra_bytes: usize = new_rows.iter().map(row_approx_bytes).sum();
                if let Some((_, bytes, rows)) = entry.tracked.get_mut(&k) {
                    if bytes.saturating_add(extra_bytes) <= LEDGER_ROWS_MAX_KEY_BYTES {
                        rows.extend(new_rows);
                        *bytes = bytes.saturating_add(extra_bytes);
                    } else {
                        let mut combined = std::mem::take(rows);
                        combined.extend(new_rows);
                        entry.tracked.remove(&k);
                        if wanted.iter().any(|w| w == &k) {
                            out.insert(k, combined);
                        }
                    }
                } else if extra_bytes <= LEDGER_ROWS_MAX_KEY_BYTES {
                    entry.tracked.insert(k, (0, extra_bytes, new_rows));
                } else if wanted.iter().any(|w| w == &k) {
                    out.insert(k, new_rows);
                }
            }
            for k in &missing {
                if !entry.tracked.contains_key(k) && !out.contains_key(k) {
                    entry.tracked.insert(k.clone(), (0, 0, Vec::new()));
                }
            }
            if new_offset > entry.offset {
                if let Some(m) = ledger_marks(&mut file, new_offset) {
                    entry.offset = new_offset;
                    entry.marks = m;
                }
            }
            for k in &wanted {
                let rows = out
                    .entry(k.clone())
                    .or_insert_with(|| entry.tracked.get(k).map(|(_, _, r)| r.clone()).unwrap_or_default());
                if let Some(tail_rows) = trailing.remove(k) {
                    rows.extend(tail_rows);
                }
            }
            (entry, out)
        }
        None => {
            let mut complete = std::collections::BTreeMap::new();
            let mut trailing = std::collections::BTreeMap::new();
            let new_offset = scan_ledger_span(
                &mut file,
                0,
                &wanted,
                0,
                &wanted,
                &mut complete,
                &mut trailing,
            )?;
            let marks = ledger_marks(&mut file, new_offset).unwrap_or_default();
            let mut tracked = std::collections::HashMap::new();
            let mut out = std::collections::BTreeMap::new();
            for k in &wanted {
                let mut rows = complete.remove(k).unwrap_or_default();
                let approx: usize = rows.iter().map(row_approx_bytes).sum();
                if approx <= LEDGER_ROWS_MAX_KEY_BYTES {
                    tracked.insert(k.clone(), (0, approx, rows.clone()));
                }
                if let Some(tail_rows) = trailing.remove(k) {
                    rows.extend(tail_rows);
                }
                out.insert(k.clone(), rows);
            }
            let fresh = LedgerFileEntry {
                tick: 0,
                dev,
                ino,
                offset: new_offset,
                marks,
                tracked,
                approx_bytes: 0,
            };
            (fresh, out)
        }
    };

    if let Ok(mut guard) = ledger_rows_cache().lock() {
        let tick = guard.next_tick();
        entry.0.tick = tick;
        for k in &wanted {
            if let Some(slot) = entry.0.tracked.get_mut(k) {
                slot.0 = tick;
            }
        }
        while entry.0.tracked.len() > LEDGER_ROWS_MAX_KEYS_PER_FILE {
            let Some(oldest_k) = entry
                .0
                .tracked
                .iter()
                .min_by_key(|(_, (t, _, _))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            entry.0.tracked.remove(&oldest_k);
        }
        entry.0.approx_bytes = entry_approx_bytes(&path, &entry.0);
        if entry.0.approx_bytes <= LEDGER_ROWS_MAX_BYTES / 2 {
            let need = LEDGER_ROWS_MAX_BYTES.saturating_sub(entry.0.approx_bytes);
            guard.evict_to(need, LEDGER_ROWS_MAX_FILES.saturating_sub(1));
            guard.total_bytes = guard.total_bytes.saturating_add(entry.0.approx_bytes);
            guard.files.insert(path, entry.0);
        }
    }
    Ok(entry.1)
}

/// Compare the compiled table, including multiline entries, with the two catalogs the CLI serves.
/// Remove a name when its setting ships. Neither a missing key nor a stale exception is silent.
#[test]
fn planner_defaults_have_catalog_entries() {
    use fleetd_store::settings::catalog::Catalog;
    use std::collections::BTreeSet;
    const OUTSTANDING: &[&str] = &["autoswitch.agy_seats"];
    let (fleet, fab) = Catalog::shipped_merged_arcs();
    let names: BTreeSet<_> = DEFAULTS.iter().map(|(name, _)| *name).collect();
    let missing: BTreeSet<_> = names.iter().copied().filter(|k| !fleet.has(k) && !fab.has(k)).collect();
    let known: BTreeSet<_> = OUTSTANDING.iter().copied().collect();
    let added: Vec<_> = missing.difference(&known).collect();
    let stale: Vec<_> = known.difference(&missing).collect();
    eprintln!("planner defaults: {} entries, {} distinct, {} missing", DEFAULTS.len(), names.len(), missing.len());
    assert!(added.is_empty() && stale.is_empty(), "uncatalogued defaults: {added:?}; remove resolved exceptions: {stale:?}");
}

/// danger: false-green: planner SettingSpec defaults silently drifting from DEFAULTS table
#[test]
fn planner_specs_match_defaults_table() {
    for spec in fleetd_infra::settings_spec::planner::ALL {
        let Some((_, raw)) = DEFAULTS.iter().find(|(k, _)| *k == spec.key) else {
            continue;
        };
        let table_val: Value = fleetd_infra::json::decode(raw.as_bytes())
            .unwrap_or_else(|e| panic!("DEFAULTS {} invalid JSON: {e}", spec.key));
        let spec_val = spec.kind.default_json();
        let equal = match (table_val.as_f64(), spec_val.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-12,
            _ => table_val == spec_val,
        };
        assert!(equal, "{}: spec default {spec_val} != DEFAULTS {table_val}", spec.key);
    }
}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-planner-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_settings_ledger_reads_a_line_at_a_time() {
        let d = dir();
        tooth_ledger(&d.join(LEDGER), &line()).unwrap();
        let (got, held) = peak(|| ledger_rows(&d, "tooth.key").unwrap());
        assert!(got.is_empty());
        assert!(held < TOOTH_PEAK_MAX, "ledger_rows held {held} bytes over a 64 MiB ledger");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn write_words_refuses_symlinked_settings_ledger() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("audit11-planner-settings-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"SENTINEL").unwrap();
        symlink(&victim, dir.join(LEDGER)).unwrap();

        let err = write_words(&dir, "subagent_cap.by_family", &[], &["seat-a=1".into()], "owner", "audit");
        assert!(err.is_err_and(|why| why.contains("ledger")), "write_words must refuse symlinked settings ledger");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "SENTINEL");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn write_words_refuses_a_list_that_moved_since_it_was_judged() {
        let dir = std::env::temp_dir().join(format!("g5-w2-settings-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let text = r#"{"subagent_cap.by_family": ["seat-a=1", "seat-b=2"]}"#;
        std::fs::write(dir.join(OVERRIDES), text).unwrap();
        let judged = ["seat-a=1".to_owned()];
        let res = write_words(&dir, "subagent_cap.by_family", &judged, &["seat-a=3".into()], "owner", "hardening");
        let after = std::fs::read_to_string(dir.join(OVERRIDES)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.as_ref().is_err_and(|why| why.contains("moved while")), "{res:?}");
        assert_eq!(after, text);
    }

    #[test]
    fn ledger_rows_refuses_symlinked_settings_ledger() {
        let dir = std::env::temp_dir().join(format!(
            "g5-w2-settings-ledger-sym-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.jsonl");
        std::fs::File::create(&empty).unwrap();
        assert!(ledger_rows(&dir, "test.words").unwrap().is_empty());
        symlink(&empty, dir.join(LEDGER)).unwrap();

        let res = ledger_rows(&dir, "test.words");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "ledger_rows must refuse symlinked ledger");
    }

    /// danger: stuck: ledger_rows rescans the full 5 MB settings-changes.jsonl on every capacity-probe and publisher pass
    #[test]
    fn ledger_rows_incremental_cache_skips_reread_and_catches_append_rewrite_symlink() {
        use serde_json::json;
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("g5-14093-ledger-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(LEDGER);
        let first_line = json!({"ts": "2026-12-25T00:00:01Z", "key": "console.worker_devices", "who": "a", "change": [[], ["w1"]]}).to_string();
        let rewritten_line = json!({"ts": "2026-12-25T00:00:01Z", "key": "console.worker_devices", "who": "Z", "change": [[], ["w1"]]}).to_string();
        assert_eq!(first_line.len(), rewritten_line.len());
        {
            let mut f = std::fs::File::create(&path).unwrap();
            writeln!(f, "{first_line}").unwrap();
            writeln!(f, "{}", json!({"ts": "2026-12-25T00:00:02Z", "key": "subagent_cap.by_family", "who": "b", "change": [[], ["s=1"]]})).unwrap();
            let pad = "x".repeat(4000);
            for i in 0..1000 {
                writeln!(f, "{}", json!({"ts": "2026-12-25T00:00:03Z", "key": format!("other.key.{i}"), "why": &pad})).unwrap();
            }
            writeln!(f, "{}", json!({"ts": "2026-12-25T00:00:04Z", "key": "capacity.banked_resets", "who": "c", "change": [[], ["r1"]]})).unwrap();
        }
        let keys = ["console.worker_devices", "subagent_cap.by_family", "capacity.banked_resets"];
        for k in keys {
            assert_eq!(ledger_rows(&dir, k).unwrap().len(), 1);
        }
        // Warm repeated lookups across multiple keys must not rescan the 4 MB ledger.
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            for k in keys {
                assert_eq!(ledger_rows(&dir, k).unwrap().len(), 1);
            }
        }
        let warm_read = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(warm_read < 256 * 1024, "30 warm ledger_rows calls over 4 MB ledger must read < 256 KiB, got {warm_read} B");

        // Append one row: must pick it up incrementally without rescanning the 4 MB prefix.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{}", json!({"ts": "2026-12-25T00:00:05Z", "key": "console.worker_devices", "who": "d", "change": [["w1"], ["w1", "w2"]]})).unwrap();
        }
        let mark2 = fleetd_infra::proc::thread_read_mark();
        let after_append = ledger_rows(&dir, "console.worker_devices").unwrap();
        let append_read = fleetd_infra::proc::thread_read_delta(mark2).unwrap_or(0);
        assert_eq!(after_append.len(), 2);
        assert_eq!(after_append[1]["who"], "d");
        assert!(append_read < 128 * 1024, "append fold must read < 128 KiB, got {append_read} B");

        // In-place head rewrite at same inode and same size must invalidate via fingerprint.
        {
            use std::io::Seek;
            let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
            f.seek(std::io::SeekFrom::Start(0)).unwrap();
            f.write_all(rewritten_line.as_bytes()).unwrap();
        }
        let after_rewrite = ledger_rows(&dir, "console.worker_devices").unwrap();
        assert_eq!(after_rewrite[0]["who"], "Z", "in-place head rewrite must invalidate fingerprint");

        // Replacing ledger with symlink must fail closed, never serve cached rows.
        let target = dir.join("sym-target.jsonl");
        std::fs::write(&target, b"").unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(ledger_rows(&dir, "console.worker_devices").is_err(), "symlinked ledger must fail closed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod keyed_override_teeth {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_one_word_provider_families_override_keeps_the_planners_other_words() {
        let dir = std::env::temp_dir().join(format!(
            "g5-14044-keyed-override-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(OVERRIDES),
            json!({
                "capacity.provider_families": ["gemini-agy=gemini-pro"],
                "capacity.hard_reserve": ["zai=20"],
            })
            .to_string(),
        )
        .unwrap();

        let s = Settings::load(&dir).unwrap();
        // The override's word takes its value and keeps its place; every other word of the shipped list stands.
        assert_eq!(
            s.words("capacity.provider_families"),
            vec![
                "anthropic=claude",
                "codex=codex",
                "openai=codex",
                "devin=devin",
                "gemini-agy=gemini-pro",
            ],
            "a one-word override of capacity.provider_families must leave the planner's other words in force"
        );
        // Another keyed key reads its own override's word over its shipped default, same merge.
        assert_eq!(s.words("capacity.hard_reserve"), vec!["zai=20"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
