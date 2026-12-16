//! The settings this duty reads, and the one write it makes (`subagent_cap.by_family` through `fleet capacity set`).
//!
//! Duty 11 owns the settings engine (catalog, overrides, ledger, grants). Until it serves, this module reads gen3's flat
//! override file `<state root>/settings.json` (`{key: value}`, the file gen3's settings product writes) over the named
//! defaults below, and writes one key the way gen3's product does: under `settings.json.lock` (flock, shared with gen3's
//! writer), rereading inside the lock, every other key carried through unchanged, a durable replace, and one intent row
//! appended to `settings-changes.jsonl` in gen3's row shape. Duty 11 replaces this file behind the same functions.

use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_store::settings::{timed, val};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Gen3's override file and its ledger: names gen3's own writer uses (fleetd/settings_products.py), so both writers contend
/// on one lock and append one ledger.
pub const OVERRIDES: &str = "settings.json";
pub const LEDGER: &str = "settings-changes.jsonl";
/// The bound one read of the override file is held to. It cannot be a key of that file (a bound read from what it bounds
/// is no bound), so it is the one literal here: 16 MiB, past gen3's live overrides (~0.3 MB on 12-03) by fifty times.
pub const OVERRIDES_MAX_BYTES: u64 = 16 << 20;

/// Every key this duty reads, its default, and why. A key absent from the override file reads its default here; gen3's
/// catalog (fleetd/defaults.d/*.json) holds the same defaults.
pub const DEFAULTS: &[(&str, &str)] = &[
    // The subagent cap words and the family lane budgets (gen3 defaults.d/subagent-cap.json; ["none"] is the empty list).
    ("subagent_cap.by_family", r#"["none"]"#),
    ("subagent_cap.family_lanes", r#"["none"]"#),
    // The family budget's derivation and its rest (gen3 defaults.d/subagent-cap.json, bones.json; fleetd/familylanes.py).
    ("subagent_cap.family_lanes_derive_s", "3600"),
    ("subagent_cap.family_lanes_unread_retries", "3"),
    ("subagent_cap.family_lanes_floor", "1"),
    ("subagent_cap.family_lanes_ceiling", "15"),
    ("subagent_cap.family_lanes_max_read_age_s", "7200"),
    ("subagent_cap.family_lanes_per_lane_max_age_s", "86400"),
    ("subagent_cap.family_plan_lanes", "[]"),
    // Divide a family budget among the seats spending it (gen3 familylanes.py ACTIVE_KEY, shipped on).
    ("subagent_cap.family_lanes_active_share", "true"),
    // The lead's hourly row (gen3 defaults.d/queue.json; fleetd/queue_pull.py mount_lead_tick, runnext.py lead_sender).
    ("runnext.tick_s", "3600"),
    ("runnext.tick_first_s", "600"),
    ("runnext.tick_top", "3"),
    ("runnext.tick_seat", r#""""#),
    ("runnext.plan_project", r#""""#),
    // `fleet plan` (gen3 defaults.d/queue.json, alive.json; fleetd/queue_pull.py plan, feedback_read; fleetd/reliability.py):
    // how long an answer is held, the feedback control, and the reliability window and low line it prints.
    ("plan.hold_s", "15"),
    ("alive.feedback", "true"),
    ("plan.reliability_window_s", "3600"),
    ("plan.reliability_low", "0.75"),
    ("bones.family_rest.enabled", "true"),
    ("bones.family_rest.look_s", "120"),
    // The default lane cap of a seat no budget names (owner 11-27 16:41Z: one lane).
    ("subagent_cap.default", "1"),
    // The width a seat's own -1 word declares (gen3 defaults.d/subagent-cap.json).
    ("subagent_cap.declared_uncapped_width", "12"),
    // The live census (gen3 defaults.d/subagent-cap.json, hooks.json; fleetd/hooks/subagents.py): how old a child's transcript
    // may be and still be counted, how much of its tail is read, how far back the parent is searched for a stop envelope and
    // how many records naming it, which envelope statuses are stops, the harness's interrupt and waiting words, the walk's
    // wall budget, and how many transcripts a live shell's owner search reads.
    ("subagent_cap.live_max_age_s", "14400"),
    ("subagent_cap.tail_bytes", "65536"),
    ("subagent_cap.notify_window_bytes", "67108864"),
    ("subagent_cap.notify_scan_max", "64"),
    ("subagent_cap.stop_statuses", r#"["completed","failed","killed","stopped"]"#),
    ("subagent_cap.interrupt_marker", r#""[Request interrupted by user""#),
    ("subagent_cap.waiting_marker", r#""background work of its own still running""#),
    ("subagent_cap.count_budget_s", "0.7"),
    ("lane_ledger.shell_search_max", "400"),
    // Whether a proved family share bounds every limit (gen3 defaults.d/mood.json; shipped off there).
    ("capacity.one_ceiling", "false"),
    ("subagent_cap.ceiling", "[]"),
    (
        "capacity.provider_families",
        r#"["anthropic=claude","codex=codex","openai=codex","devin=devin","gemini-agy=antigravity"]"#,
    ),
    (
        "capacity.rules",
        r#"["name=codex-credit-floor:target=codex:source=codex-pool:metric=bonus_credits:op=lte:value=20900:cap=1:restore=default","name=native-5h-ceiling:target=native-seats:source=native:metric=window_5h_pct:op=gte:value=80:cap=0:restore=default:account=own"]"#,
    ),
    // The family a native Claude seat's record leaves out (gen3 seats.native_family).
    ("seats.native_family", r#""claude""#),
    ("seats.native_harness", r#""claude-native""#),
    // The proxy-dead wall (gen3 defaults.d/seats.json, fleetd/bones/proxywall.py): whether the seat-health pass states a
    // WALL on a seat whose proxy answered none of its requests for the window while it kept sending — one programmatic
    // row on the usage-stated ledger, by proxywall, account proxy-dead; false is the rollback (nothing written or lifted).
    // Off on a node: the hub's resident owns the stated ledger.
    ("seats.proxy_dead_wall", "true"),
    // Seconds of a seat's own proxy-usage rows the wall judges (clipped to the api fold's window), and how far ahead its
    // stated wall resets — or the proxy's Retry-After when later.
    ("seats.proxy_dead_window_s", "900"),
    // The fewest requests inside the window, none through, that let the wall judge a seat; fewer is too little evidence.
    ("seats.proxy_dead_min_requests", "20"),
    // The fewest rate-limit, overload or held answers that wall a window holding a request the provider held open with no
    // token (proxywall THE HOLD): the request minimum above does not apply to a hold.
    ("seats.proxy_hold_min", "2"),
    // The owner's clock (gen3 defaults.d/quota.json) and where its zone rules are read.
    ("clock.zone", r#""America/Los_Angeles""#),
    ("clock.zoneinfo_dir", r#""/usr/share/zoneinfo""#),
    // Where this duty finds gen3's records, beneath the state root (gen3: <fleet global>/seats/<seat>.json, seat-catalog.json,
    // .state/even-pace.json).
    ("planner.seats_dir", r#""seats""#),
    // Duty 2's gen5 seat records, read over the gen3 register above (a seat in both reads its gen5 record; a seat only
    // here is still on the board). gen3's dir is a subset: on 12-07 28 live seats written only by gen5 (fleet-front-expert,
    // cred-steward-seat-next, the fleet-rebuild-* seats) were absent from the board and the door (meta 120a326d). Empty reads none.
    ("planner.gen5_seats_dir", r#""fleetd-front/seats""#),
    ("planner.catalog_file", r#""seat-catalog.json""#),
    ("planner.pace_record", r#"".state/even-pace.json""#),
    // The capacity reading's other gen3 records beneath the state root: the seats' free-slots memos' folder (gen3
    // seatlive, `stopguard-slots-<seat>.json`) and the burn modes' ledger (gen3 capacity MODES_LEDGER), with the bounds each
    // read is held to (the record, one memo, the ledger's tail gen3 `_last_rows` reads).
    ("planner.slots_dir", r#"".state""#),
    // Each seat's tool mix on the board (fleetd_seats::toolmix, written by the hooks' record settle): its folder beneath
    // the state root, the window the board sums and one row's span.
    ("seat_tools.dir", r#"".state/seat-tools""#),
    ("seat_tools.window_s", "86400"),
    ("seat_tools.bucket_s", "3600"),
    ("planner.modes_ledger", r#"".state/capacity-modes.jsonl""#),
    ("planner.pace_record_max_bytes", "16777216"),
    // The common capacity record's producer (gen3 defaults.d/quota.json, mood.json, bones.json; crate::publisher): how its
    // record is judged (the pool authority over the account inventory, the posting period and margin of its age bound), the
    // resident clock and its switch (gen3 paceloop), the kernel's band, windows, sizes, overrides, drain, reset reading,
    // solver, reserve and horizon, the fold's pace windows and freshness, and the adapters' bounds and the pane host's record.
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
    // Read by no gen5 code yet, and hashed into the record's configuration stamp (gen3 pacefacts.STAMP_KEYS), so a record
    // gen3 wrote under the same settings carries its prior across the cutover.
    ("evenpace.homed_view", "true"),
    ("switchrule.idle_fresh_s", "28800"),
    // The Claude adapter's reads (gen3 defaults.d/quota.json, seats.json, plan-pace.json): the claude and codex homes the census
    // reads, the pane host's account store, whose probe names the default home's account, how far a dormant account's last
    // reading may precede its token's lapse, and the weekly spend's window.
    ("claudepace.default_identity_source", r#""probe""#),
    ("seats.orca_user_data", r#""~/.config/orca""#),
    ("seats.orca_exe", r#""orca""#),
    ("usageread.dormant_gap_s", "1200"),
    ("claudepace.burn_window_s", "21600"),
    ("planner.slots_memo_max_bytes", "65536"),
    // Seconds past the resident's last round before a moved free-slots memo is read: memos are restamped on every seat's
    // hook events, so a round per write held planner-resident at 32-82% of a core (12-07, meta b70cab24). A memo is fresh
    // for stopguard.slots_memo_s; 0 reads each write at once (the rollback).
    ("planner.memo_round_floor_s", "10"),
    ("planner.modes_tail_bytes", "65536"),
    // The free-slots memos (gen3 defaults.d/stop-clean.json, mood.json): how long one is fresh, and how many are read.
    ("stopguard.slots_memo_s", "300"),
    // Seconds after an admitted spawn call before the memo writer recounts that session's delayed child birth (gen3
    // defaults.d/stop-clean.json, seatlive.py).
    ("stopguard.spawn_recount_s", "2"),
    // Seconds before the memo writer retries a seat's count that did not read (an Antigravity session, a walk past its
    // budget), when no event that can move the count comes: on 12-07 such a seat recounted on every hook event (meta
    // b70cab24). 0 retries on every event (the rollback).
    ("stopguard.unread_recount_s", "30"),
    // The measured mood the memo writer keeps per seat (gen3 defaults.d/mood.json; fleetd/hooks/seatlive.py `measure`).
    ("mood.measured_window_s", "3600"),
    ("mood.measured_points", r#"["refusal=6", "repeat=10", "cap=50"]"#),
    ("mood.measured_grind_at", "25"),
    ("mood.measured_stuck_at", "60"),
    ("mood.measured_loop", r#"["at=4", "gap_s=120"]"#),
    // Seconds one pass over the process table's task-output holders answers every live-subagent count (the spawn door's
    // and the memo writer's): a pass reads every process's fd 1 and 2, 18-32 ms on the hub (12-07, meta b70cab24). A
    // shell born inside the window is counted at the next pass. 0 walks /proc at every count (the rollback).
    ("subagent_cap.shell_snapshot_s", "2"),
    // The most rows the live-shell owner memo and the transcripts' start indexes each hold (gen3 defaults.d/subagent-cap.json).
    ("subagent_cap.shell_memo_max", "4096"),
    // The bound one read of the chat roster is held to, where the memo writer reads a seat's project (gen3 seatwho.roster).
    ("planner.roster_max_bytes", "16777216"),
    ("capacity.slots_memo_max", "512"),
    // The burn modes (gen3 defaults.d/mood.json, quota.json, queue.json; fleetd/capacity.py MODE_DEFAULTS).
    (
        "capacity.mode_table",
        r#"["burn:when=override:pace=until:says=spend the pool to empty by the override's end, reserve included","runahead:when=override:reserve=0:share=1.5:lead_model=fable:says=spend reset-backed surplus that would expire, above even pace, leads on the premium tier, until the override ends or its catch-up is recorded met (family=auto)","coast:when=lands_near_zero<=5:reserve=0:lead_model=opus:says=even pace to the reset, leads back on the base tier","sip:when=dry_before_reset|at_reserve|floor<=10|overspend:share=0.8:says=rebuild room: run under break-even","middle:when=always:quiet:says=spend to the reserve by the reset"]"#,
    ),
    ("capacity.mode_words", r#"["none"]"#),
    ("capacity.hard_reserve", r#"["zai=15"]"#),
    // apicredit.rs: the dollar-balance ceilings (owner 12-12 18:32Z) and the days of allowance one bank holds.
    ("capacity.api_credit_budgets", r#"[]"#),
    ("capacity.api_credit_bank_days", "7"),
    ("capacity.hard_reserve_margin_pct", "5"),
    ("capacity.bind_only_spent_pools", "true"),
    // gen3 ead82e900f8e: an idle seat proves it does not draw a pool whose own meter measured no spend over this long.
    ("capacity.unspent_still_window_s", "7200"),
    // gen3 79c6fb287a20: a seat is told the mode and lanes of the pool it draws; off, every seat reads its family's one line.
    ("capacity.mode_per_pool", "true"),
    ("capacity.pool_accounts", "[]"),
    ("capacity.mode.overspend_share", "1.25"),
    ("capacity.mode.unknown_hold_s", "600"),
    // How long a family keeps its last full-read mode while its pool reads only in part: every unread member was read
    // before (a stale pane-host reading), the read accounts' room printed beside it (crate::modes judge, Pool::floor_read).
    ("capacity.mode.floor_hold_s", "3600"),
    ("capacity.mode.min_hold_s", "1800"),
    ("capacity.mode.min_hold_escape_pct", "10"),
    // The lane plan's pass (gen3 lane_plan.pass_s, 0 is off but the mode notices still go out hourly) and how long an
    // unchanged mode word is held untold after it was last said (gen3 capacity.mode.notice_quiet_s). A WALLED
    // told while the pool read 0% stays untold, flap and all, while the pool still reads 0% (modetell).
    ("lane_plan.pass_s", "600"),
    ("capacity.mode.notice_quiet_s", "3600"),
    // The promises the modes count until the readings show them applied, and how far a reading may move from what its
    // previous reading and pace predict before it is a band event (gen3 defaults.d/mood.json:26,39).
    ("capacity.promised_resets", r#"["none"]"#),
    ("capacity.mode.band_tol_pct", "5"),
    // The board's load verdict thresholds, the task statuses a seat holds and the priorities it lists, and the title width
    // of a priority row (gen3 defaults.d/mood.json:284-315,453-466; queue.json:91).
    ("capacity.seat_own_rows", "1"),
    ("capacity.overload_margin", "1"),
    ("capacity.idle_lanes_min", "1"),
    ("capacity.needs_work_min", "1"),
    // A lead's child-lane floor while its family's mode admits lanes, bounded by its authorized cap (gen3 capacity.py:523,
    // `seat_caps`; crate::ceilings).
    ("capacity.lead_lane_floor", "2"),
    ("capacity.held_statuses", r#"["open", "in_progress"]"#),
    // `fleet capacity longtail`: the families it leaves out (the native claude credential and the codex pool, whose
    // capacity the pools already show) and the presence floor, `family=N` words (gen3 defaults.d/mood.json, capboard.py
    // `longtail`/`presence_floors`). The floor ships empty: the lead sets it once the count it judges reads.
    ("capacity.baseload_families", r#"["anthropic", "codex"]"#),
    ("capacity.presence_floor", r#"["none"]"#),
    // The width sensor (gen3 defaults.d/mood.json:307-368,650; bones.json:368-370; fleetd/bones/width.py, widthread.py,
    // widthresource.py, idleseat.py): the obligation waits, the binding resources and their evidence ages and bound, the
    // ready and lead-queue statuses, and the idle-seat pass that reads every seat's width.
    ("capacity.under_width_obligation_s", "1800"),
    ("capacity.owing_resurface_s", "300"),
    // Seconds before a row a seat still owes is told again; 0 tells each (seat, row) once (12-07 meld R13, 12-09 hl/67: gen3's
    // episode-keyed post re-told one unchanged row at every memo lapse, every 10-25 minutes, after the seat had answered).
    ("capacity.owing_retell_s", "0"),
    ("capacity.width_resources", r#"["*=credit", "local-ai-claude=gpu:*"]"#),
    ("capacity.width_hardware_snapshot", r#""~/.local/state/box-booking/plan.json""#),
    ("capacity.width_resource_fresh_s", "300"),
    ("capacity.width_hardware_fresh_s", "2100"),
    ("capacity.width_resource_max_bytes", "1048576"),
    ("capacity.width_ready_statuses", r#"["open"]"#),
    // A row is held, so neither a ready row of the idle-credit nag nor owed by the lane deficit (width.rs `Holds`), when its
    // placement record (`placed.state`, the placement door's `fab task place --hold`) reads one of these states.
    ("capacity.width_hold_states", r#"["held"]"#),
    // The row fields that name a parent: a row an OPEN row names through one of them is an umbrella, whose children carry
    // the work, so it is never ready work nor owed (gen3 verbs open_children reads the same two links).
    ("capacity.width_umbrella_links", r#"["parent", "continues"]"#),
    // A row with a live stand-down (gen3 taskrows.standdown_blocks_offer) is held from the lane deficit and the idle-credit
    // nag as the work-offer rung holds it from an idle seat; false reads stand-downs nowhere here (12-09: hl/67, stood
    // down by the owner's pause since 10-28, was asked for four times in two hours).
    ("capacity.width_hold_standdown", "true"),
    // gen3 defaults.d (fab catalog) tasks.standdown.principal_lift_max_h: the most a stand-down whose until has passed
    // stays parked while its reason re-test is owed.
    ("tasks.standdown.principal_lift_max_h", "72"),
    ("capacity.lead_queue_statuses", r#"["open"]"#),
    ("bones.idleseat.enabled", "true"),
    ("bones.idleseat.look_s", "60"),
    ("capacity.priority_ranks", r#"["P0", "P1"]"#),
    ("burst.title_chars", "64"),
    ("evenpace.reserve_pct", "25"),
    ("lane_plan.min_window_h", "0.5"),
    ("lane_plan.burn_per_lane", r#"["none"]"#),
    ("lane_plan.default_burn_pct_per_lane_h", "0.4"),
    // The provider meter catalogue: empty reads the one shipped with gen5 (gen3 `meters.CATALOG` is its package file,
    // meters::SHIPPED_CATALOG); a path overrides it beneath the state root. The key-429 pass's record
    // (`keyspend.record_path`) beneath the state root. The pass cadence (gen3 defaults.d/bones.json) controls probe time
    // and staleness.
    ("planner.meters_catalog", r#""""#),
    ("planner.meters_catalog_max_bytes", "1048576"),
    ("planner.keyspend_record", r#"".state/keyspend.json""#),
    ("bones.key429.sample_s", "60"),
    // The key 429 alarm (gen3 defaults.d/bones.json, incidents.json, proxy-address.json, seats.json; key429/).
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
    // The readers' own records and the bounds their readings are judged by (gen3 defaults.d/quota.json, fleetd/meters.py
    // `_BOUNDS`): the money snapshot the moneyread pass writes, the vendor probe's record and its name, and each reader's
    // max age and probe period. The money snapshot has no gen3 setting (gen3 derives `<global>/.state/money-readers.json`).
    ("planner.money_record", r#"".state/money-readers.json""#),
    ("moneyread.enabled", "true"),
    ("moneyread.first_s", "45"),
    ("moneyread.interval_s", "1800"),
    ("vendorread.max_age_s", "2400"),
    ("vendorread.poll_s", "600"),
    ("vendorread.record_name", r#""vendor-usage.json""#),
    // Whether the vendor meter states the OpenCode Go walls it reads on the usage-stated ledger (gen3 defaults.d/quota.json,
    // 757223d19590; off is the rollback: the meter still reads, nothing is stated).
    ("vendorread.state_walls", "true"),
    // Whether fleetd holds the vendor meter's pass (gen3 defaults.d/quota.json:924).
    ("vendorread.enabled", "true"),
    // The vendor meter's probe (gen3 defaults.d/quota.json): its first tick after start and the bound on one vendor request.
    // gen3's vendorread.antigravity_quota is retired: no antigravity login is ever asked (owner policy 2026-12-02).
    ("vendorread.first_s", "90"),
    ("vendorread.timeout_s", "20"),
    // How long the vendor pass's one worker (its probe, off duty 5's clock) may run before a look at it answers Failed
    // naming it; no second worker starts either way. One poll: a probe still running when its next poll comes due is late.
    ("vendorread.inflight_cap_s", "600"),
    ("orcaread.max_age_s", "1200"),
    // The capacity probe (gen3 defaults.d: capacity.probe_interval_s, capacity.native_history, capacity.native_fresh_s,
    // capacity.rule_word_days, home.intent_log_file): its interval, the native usage history it reads and how fresh a row
    // must be, how many owner days a probe word stands, and the fleet intent log each ruling it moves is written to.
    ("capacity.probe_interval_s", "300"),
    ("capacity.native_history", r#""~/.cache/fleet/native-usage-history.jsonl""#),
    ("capacity.native_fresh_s", "4200"),
    ("capacity.rule_word_days", "1"),
    ("home.intent_log_file", r#""intent-log.txt""#),
    // The burn-to-reset mode (burnreset.rs, task/13677; owner 12-07 1:10am PT): its login words (none: off), the 5h percent
    // that stops new agents (owner 1:27am PT: 80) and the one that counts as the wall a seat stops at, the full week, how far
    // under it a noticed week must read to be the owner's reset, the pace slack, the raise step and the hub calm it waits
    // for (load5 under 16 for 10 min, the lead's rule after the 12-07 00:20 hub pin), its state file and bounds.
    ("capacity.burn_to_reset.logins", "[]"),
    ("capacity.burn_to_reset.stop_5h_pct", "80"),
    ("capacity.burn_to_reset.wall_5h_pct", "100"),
    ("capacity.burn_to_reset.week_full_pct", "100"),
    ("capacity.burn_to_reset.reset_drop_pct", "50"),
    ("capacity.burn_to_reset.pace_slack_pct", "5"),
    ("capacity.burn_to_reset.raise_step", "2"),
    ("capacity.burn_to_reset.calm_load5", "16"),
    ("capacity.burn_to_reset.calm_s", "600"),
    ("capacity.burn_to_reset.loadavg_file", r#""/proc/loadavg""#),
    ("capacity.burn_to_reset.state_file", r#"".state/burn-to-reset.json""#),
    ("capacity.burn_to_reset.state_max_bytes", "1048576"),
    // The cap word expiry notice (capexpiry.rs; row c5da727b item f, 12-07: four codex words ended on 12-05 untold): how
    // long before a word's owner-zone day ends its owners are told, and the record of what was told and its bound.
    ("capacity.expiry_notice_lead_s", "86400"),
    ("capacity.expiry_notice_state_file", r#"".state/cap-expiry-notice.json""#),
    ("capacity.expiry_notice_state_max_bytes", "1048576"),
    ("usageread.interval_s", "600"),
    // The longtail usage pass (orcaread.rs; gen3 defaults.d/quota.json): whether fleetd holds it, its first run and poll,
    // the host read's bound, the refresh spacing it doubles between, and its record and paced history under .state.
    ("orcaread.enabled", "true"),
    ("orcaread.first_s", "60"),
    ("orcaread.poll_s", "300"),
    ("orcaread.timeout_s", "30"),
    ("orcaread.refresh_min_s", "900"),
    ("orcaread.refresh_max_s", "3600"),
    ("orcaread.record_name", r#""longtail-usage.json""#),
    ("orcaread.history_name", r#""longtail-usage-history.jsonl""#),
    // The native usage pass (usageread.rs; gen3 defaults.d/quota.json, mood.json): whether fleetd holds it, its first run
    // and poll, the accounts a tick reads, the cooldown a rate-limited account waits, the pace windows, the banked-reset
    // field words, the keepalive's client and spacing, the native history, and the claude homes it walks.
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
    // The stale-read alarm (usageread.rs reads_item; gen3 defaults.d/quota.json, bones.json): the oldest a held account's
    // last good reading may be, and the stack wake that pages it: the minutes after onset, and the seat it goes to (the
    // lead seat, else the integrator, else the trunk keeper's escalation seat).
    ("usageread.stale_alarm_s", "2700"),
    // Off: an account no seat runs on reads unused and never breaks the alarm (12-12 02:57Z); on: every held account pages.
    ("usageread.alarm_unused_accounts", "false"),
    // Days past its last good reading after which a held account no seat runs on reads unused, never the red STALE.
    ("accounts.unused_retired_days", "14"),
    ("stack.wake_min", "10.0"),
    ("stack.lead_seat", r#""""#),
    ("tasks.trunk_keeper.escalation_seat", r#""""#),
    // The longtail pools (orcaread.rs pools; gen3 defaults.d/quota.json): the provider pairs read as one pool, the
    // providers another producer publishes, and the ones whose plan or credential ended.
    ("orcaread.merged_families", r#"["grok=cursor"]"#),
    ("orcaread.skip_providers", r#"["claude", "codex"]"#),
    ("orcaread.retired_providers", r#"["muse", "minimax", "zcode", "kimi"]"#),
    ("evenpace.reset_drop_pct", "2"),
    ("capacity.native_history", r#""~/.cache/fleet/native-usage-history.jsonl""#),
    ("quota.claude_homes", r#""~/.claude-homes""#),
    // The native usage reader's record: beside gen3's capacity.native_history, under the fleet user's home.
    (
        "planner.usage_record",
        r#""~/.cache/fleet/usage-reader.json""#,
    ),
    // The plan-pace reading (gen3 fleetd/defaults.d/plan-pace.json; pace.rs): its window, freshness, the resident's refresh
    // floor, the shelf's first read and the agents it skips, the fair-share span and delay bound, the pressure and hold
    // shares, the fewest calls judged, the key fields, and where the limits record, the collector's rows and the kept
    // targets are ({global} is the state root).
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
    // The target controller and the death scan (gen3 plan-pace.json): the raise share, cadence, step, cut and ceiling, and
    // how old a builder transcript is still read and the API-error texts that make its end a rate-limit death.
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
    // How long a settings write waits for gen3's writer to let go of the lock, and how often it retries.
    ("planner.settings_lock_wait_s", "5.0"),
    ("planner.settings_lock_poll_s", "0.02"),
    // STATED usage readings (gen3 usagestated.py, defaults.d/quota.json and mood.json): the used percent at or past which a
    // stated reading walls its account's seats, how many hours such a wall holds with no confirming refusal, and the reset
    // jitter within which a re-pasted countdown counts as the same reading.
    ("usagestated.wall_pct", "100"),
    ("usagestated.wall_ttl_h", "12"),
    // A stated pool stands in for a meter only while its newest reading is younger than this (gen3 12-06 13:03:55Z: a
    // 9-day-old row stood in for zai's failed meter and lifted its hard reserve).
    ("usagestated.stand_in_max_age_s", "43200"),
    // The live meter that covers a stated family a person typed under another word (owner-paste rows typed `gemini` for
    // the Neon pane's Antigravity quota, 12-08): such rows never stand as a second pool beside the meter's own.
    ("usagestated.meter_families", r#"["gemini=antigravity"]"#),
    // The board folds a pool that does not read and whose newest reading is older than this (or whose every seat is
    // retired) into one line, its UNKNOWN mode with it (board.rs fold_unread); 0 folds none.
    ("capacity.board.fold_unread_s", "86400"),
    ("evenpace.reset_tolerance_s", "300"),
    // How long a stated write waits for gen3's ledger writer to let go of its flock, and how often it retries (gen3
    // ledgerfile.DEFAULT_LOCK_WAIT_S is 30 s; the poll is the 5 ms gen3's pk.flock_ex steps by).
    ("usagestated.lock_wait_s", "30.0"),
    ("usagestated.lock_poll_s", "0.005"),
    // The account switch (gen3 fleetd/defaults.d/autoswitch.json, quota.json switchrule.*, capacity.observed_readings,
    // seats.json; the agy keys from gen3 e608c99a76, after the pin): autoswitch/mod.rs, autoswitch/agy.rs.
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
    ("autoswitch.push_alarm_classes", r#"["verify","headroom"]"#),
    ("autoswitch.push_title", r#""fleet autoswitch""#),
    ("autoswitch.off_home_gauge_max", r#"4"#),
    ("autoswitch.off_home_move", r#"true"#),
    ("autoswitch.refusal_words", r#"["weekly limit"]"#),
    ("autoswitch.refusal_window_s", r#"600"#),
    ("autoswitch.refusal_min", r#"2"#),
    ("autoswitch.kick_settle_s", r#"15"#),
    ("autoswitch.resume_lookback_s", r#"21600"#),
    ("autoswitch.agy_enabled", r#"true"#),
    ("autoswitch.agy_seats", r#"["fleet-rebuild-neon"]"#),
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
    // The agy account meter (agymeter.rs; gen3 agyswitch save_usage, capacity _agy_account_rooms): the record's name under
    // <state root>/.state (gen3 USAGE_RECORD), how long it stands as each account's reading (gen3 defaults.d/autoswitch.json
    // autoswitch.agy_usage_max_age_s, four passes), the pass's first run after mount and its period (gen3's was the
    // switch's autoswitch.every, 300s), and the vendor CLI it runs (gen3 took the managed seat's own binary; PATH-resolved).
    // The main-seat pace (modes.rs MainPace, autoswitch/agy.rs `pace`; owner 12-10, row af9993d1): the shortest fold pace
    // window of at least this long is the seat's burn; past this many times the pace that reaches the next refill of any
    // account, the one working seat on a SIP pool rests the overspend's payback, within these bounds; the switch; and the
    // owner's per-seat burst words (`seat=burst:until=YYYYMMDDTHHMMZ[:because=WORDS]`).
    // Whether a roster seat bound to no account stays a possible spender of an account-bound pool (gen3 c91801772739,
    // fd94411182c0: on) or reads UNKNOWN, never its spender (row af9993d1, 12-10: off, the default).
    ("capacity.unbound_seat_draws", "false"),
    ("pace.main_window_s", "7200"),
    ("pace.main_over_ratio", "1.25"),
    ("pace.main_min_rest_s", "900"),
    ("pace.main_max_rest_s", "10800"),
    ("pace.main_rest_enabled", "true"),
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
    ("switchrule.notice_round_s", r#"3600"#),
    ("switchrule.session_wall_pct", r#"95"#),
    ("switchrule.week_wall_pct", r#"99"#),
    ("capacity.observed_readings", r#"[]"#),
    ("seats.integrator_seat", r#""""#),
    ("seats.orca_switch_guard", r#""warn""#),
    // gen3 literals made settings (autoswitch.py and cli_autoswitch.rs): the bound of the state file's and a home's
    // .claude.json/.credentials.json reads (MAX_CLAUDE_JSON_BYTES), the access token's lapse margin (live margin_s), the
    // refusal and resume transcript tails (REFUSAL_TAIL_BYTES, RESUME_TAIL_BYTES), the limit dialog's settle and its rows from
    // the screen's end (DIALOG_SETTLE_S, DIALOG_LAST_ROWS), and the owner's own Claude home routing never targets.
    ("autoswitch.state_max_bytes", "16777216"),
    ("autoswitch.claude_json_max_bytes", "16777216"),
    ("autoswitch.token_margin_s", "60"),
    ("autoswitch.refusal_tail_bytes", "1048576"),
    ("autoswitch.resume_tail_bytes", "8388608"),
    ("autoswitch.dialog_settle_s", "1.0"),
    ("autoswitch.dialog_last_rows", "6"),
    // gen3 clear_dialogs answered every post-switch limit dialog with no switch: true restores it (task/13793). Off, no
    // pane is read or written and the dialogs read as unbound, as before the fenced write was bound.
    ("autoswitch.dialog_auto_send", "true"),
    // Claude Code's account question after a switch (2.1.347: "This session belongs to another account"). Copying shares
    // the seat's conversation with the account the fleet home now burns, so answering it is the owner's choice: true chooses
    // "Copy to <that account> and continue", then "Continue"; false presses nothing and tells the seat's lead once.
    ("autoswitch.account_copy_auto_send", "false"),
    // Seats and projects that question is never answered for, whatever else holds: ones with an account of their own, or customer data.
    ("autoswitch.account_copy_never", "[]"),
    // How long after the fleet home moved each pass still looks for that question: Claude Code asks at a seat's next
    // message, which can come hours after the switch was recorded. 0 looks only until the switch is recorded.
    ("autoswitch.account_question_look_s", "86400"),
    ("autoswitch.owner_home", r#""~/.claude""#),
    // The one price function's weights and model prices (gen3 defaults.d/quota.json:223-226, read by fleetd/tokencost.py
    // `ratios` and `model_price`): what one cached read, 5-minute and 1-hour cache write weigh against one uncached input
    // token (Anthropic's published multipliers, the fallback for a model without its vendor's own cache columns), and
    // `<model>:<input>/<output>[/<cache read>[/<5m write>[/<1h write>]]]` dollars per million tokens (the sourced list prices of
    // tokencost::model_prices; a word's own cache prices weigh its cache tokens in place of the ratios).
    ("tokencost.cache_read_ratio", "0.1"),
    ("tokencost.cache_write_5m_ratio", "1.25"),
    ("tokencost.cache_write_1h_ratio", "2.0"),
    (
        "tokencost.model_prices",
        r#"["claude-opus-5-5:4/20", "claude-fable-5-2:8/40", "claude-sonnet-5-5:2/10", "claude-haiku-5-5:0.1/0.5", "claude-haiku-4-5-20251001:1/5", "deepseek-v4.1-flash:0.3/1.2", "glm-5.3:1.4/4.4", "gpt-6.1-sol:2/10", "gpt-6.2-sol:2/10", "gpt-6-luna:0.1/0.5", "gpt-6.2-astra:8/40", "gpt-image-2:8/30"]"#,
    ),
    // Seconds past which the token-cost record reads UNKNOWN with its age instead of its numbers (gen3 defaults.d/quota.json, 4d260de0).
    ("tokencost.record_max_age_s", "172800"),
    // `fleet q code-mode` (codemode.rs, gen3 defaults.d/door.json): the listed seats and the Claude config homes their
    // transcripts are under, each arm's window and the lookback read for the split, the slack read before the window so a
    // mode row's time can come from the row before it (gen3 HOUR), the seek's bisection grain and probe (gen3 agentcost.seek's
    // 1 MiB and 64 lines), the read chunk (gen3 agentcost.CHUNK) and how long an unread transcript's cursor is kept.
    ("seatconfig.code_mode_seats", "[]"),
    ("seatconfig.claude_homes", r#"["~/.claude", "~/.claude-homes/*", "~/.config/orca/claude-profiles/*/home", "{fleet_home}/fleet-claude-home"]"#),
    ("codemode.hours", "24.0"),
    ("codemode.lookback_hours", "48.0"),
    ("codemode.slack_s", "3600.0"),
    ("codemode.seek_grain_bytes", "1048576"),
    ("codemode.seek_probe_lines", "64"),
    ("codemode.read_chunk_bytes", "8388608"),
    ("codemode.cursor_idle_s", "86400.0"),
    // The head a cursor keeps beside the file's identity: a file truncated and regrown in place reads cold.
    ("codemode.head_bytes", "4096"),
    ("agentcost.retain_h", "48"),
    ("agentcost.window_h", "24"),
    ("agentcost.checkpoint_every_s", "600"),
    // `fleet q context-cost` (gen3 defaults.d/quota.json:216-222).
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
    // The seat.facts model fallback's transcript tail (gen3 defaults.d/seats.json; cli_autocompact SeatModels).
    ("seats.transcript_tail_bytes", "262144"),
    // The board's minutes axes window (gen3 defaults.d/quota.json; cli_capacity_board.rs read_proxy_usage_minutes).
    ("proxyusage.axes_retain_s", "7200"),
    ("proxyusage.axes_slack_s", "1800"),
    ("proxyusage.bucket_s", "60"),
    ("proxyusage.retain_s", "691200"),
    // `fleet burn` (gen3 defaults.d: quota.json, proxywatch.json, evenpace.json, timerhealth.json, seats.json; burn.rs).
    ("burn.pass_unit", r#""fleet-proxywatch""#),
    ("timerhealth.cadence", r#"["none"]"#),
    ("proxywatch.interval_s", "900"),
    ("proxywatch.cache_fresh_margin_s", "600"),
    // Resident proxywatch posting pass (gen3 defaults.d/quota.json; proxywatch.rs).
    ("proxywatch.pass_enabled", "true"),
    ("proxywatch.first_delay_s", "30"),
    ("proxywatch.dark_every_s", "60"),
    ("proxywatch.probe_timeout_s", "6"),
    ("proxywatch.canary_timeout_s", "30"),
    ("proxywatch.canary_reply_cap", "8"),
    ("proxywatch.canary_workers", "16"),
    ("proxywatch.canary_models", "[]"),
    ("proxywatch.canary_skip_families", r#"["cursor","openrouter"]"#),
    ("codexpace.bonus_tokens_per_credit", "0"),
    // The Codex budget, history, runway and per-seat burn pass (gen3 defaults.d/quota.json; codexbudget.rs).
    ("codexbudget.usage_url", r#""https://chatgpt.com/backend-api/wham/usage""#),
    ("codexbudget.probe_timeout_s", "15"),
    ("codexbudget.soft_ceiling_pct", "90"),
    ("codexpace.window_h", "6"),
    ("codexpace.weight_span_s", "604800"),
    ("codexpace.weight_min_delta_pct", "3"),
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
    ("claudepace.baseline_capacity_weight", "1"),
    ("capacity_pool.account_classes", r#"["pro","team"]"#),
    ("capacity_pool.wall_min_hours", "168"),
    ("burnflags.walled_until_max_s", "21600"),
    ("proxy.freeze_on_wall", "true"),
    // The bound one read of a burn record is held to, and how long `fleet burn certify` waits for its store's lock.
    ("burn.record_max_bytes", "16777216"),
    ("burn.certify_lock_wait_s", "5"),
    ("proxyusage.seek_slack_s", "86400"),
    // Credential-home roots, codex seat-capacity baselines, and statkey's racy-clean window (gen3 defaults.d/quota.json
    // and defaults.d/fleetd.json; fleetd/credhomes.py).
    ("quota.codex_homes", r#""~/.codex-homes""#),
    ("codexhomes.baseline_pro_seats", "3"),
    ("codexhomes.baseline_other_seats", "1"),
    ("fleetd.stat_racy_s", "2"),
];

/// One read of the overrides over the defaults.
#[derive(Clone, Debug)]
pub struct Settings {
    doc: std::sync::Arc<Map<String, Value>>,
}

type SettingsStamp = (u64, u64, u64, i64, i64, i64, i64);
type SettingsEntry = (std::path::PathBuf, SettingsStamp, std::sync::Arc<Map<String, Value>>);

fn settings_cache() -> &'static std::sync::Mutex<Vec<SettingsEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<SettingsEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

impl Settings {
    /// The overrides at `root`. An absent file is no override; a file that does not read is an error the caller says as
    /// UNKNOWN, never a silent fall back to the defaults.
    pub fn load(root: &Path) -> Result<Settings, String> {
        use std::os::unix::fs::MetadataExt;
        let path = root.join(OVERRIDES);
        let stat = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => {
                let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
                let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
                let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
                Some((stamp, now - changed >= 2.0))
            }
            _ => None,
        };
        if let Some((stamp, true)) = stat {
            let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
                let doc = std::sync::Arc::clone(&held[pos].2);
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Ok(Settings { doc });
            }
        }
        match fleetd_infra::fs::read_no_follow(&path, OVERRIDES_MAX_BYTES, false) {
            Ok((bytes, _)) => {
                let doc = std::sync::Arc::new(
                    fleetd_infra::json::decode::<Map<String, Value>>(&bytes)
                        .map_err(|e| format!("{OVERRIDES} does not read: {e}"))?,
                );
                if let Some((stamp, true)) = stat {
                    let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
                    held.retain(|(p, _, _)| p != &path);
                    while held.len() >= 16 {
                        held.remove(0);
                    }
                    held.push((path, stamp, std::sync::Arc::clone(&doc)));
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
        Settings { doc: std::sync::Arc::new(doc) }
    }

    /// A key's value: the override, else its default (Null for a key this duty does not declare).
    pub fn get(&self, key: &str) -> Value {
        self.doc.get(key).cloned().or_else(|| Self::shipped(key)).unwrap_or(Value::Null)
    }

    fn shipped(key: &str) -> Option<Value> {
        DEFAULTS.iter().find(|(k, _)| *k == key)
            .and_then(|(_, v)| fleetd_infra::json::decode(v.as_bytes()).ok())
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

    pub fn flag(&self, key: &str) -> bool {
        self.get(key).as_bool().unwrap_or(false)
    }

    /// A path setting resolved beneath `root` (an absolute value stands as typed).
    pub fn path(&self, root: &Path, key: &str) -> PathBuf {
        root.join(self.text(key))
    }
}

/// Write `key` = `value` (a words list; empty writes the `none` sentinel) under the overrides' lock, with gen3's intent
/// row. `before` is what the caller judged against: a write whose standing value moved meanwhile is refused, never merged
/// over.
pub fn write_words(
    root: &Path,
    key: &str,
    before: &[String],
    value: &[String],
    who: &str,
    why: &str,
    now: f64,
) -> Result<(), String> {
    let standing = Settings::load(root)?;
    let wait_s = standing
        .number("planner.settings_lock_wait_s")
        .filter(|v| v.is_finite())
        .unwrap_or(5.0)
        .clamp(0.0, 3600.0);
    let poll_s = standing
        .number("planner.settings_lock_poll_s")
        .filter(|v| v.is_finite())
        .unwrap_or(0.05)
        .clamp(0.001, 60.0);
    let deadline = Instant::now()
        .checked_add(fleetd_infra::time::safe_duration_secs(wait_s))
        .unwrap_or_else(Instant::now);
    let lock = root.join(format!("{OVERRIDES}.lock"));
    let _held = LockGuard::exclusive_until(&lock, deadline, fleetd_infra::time::safe_duration_secs(poll_s))
        .map_err(|e| format!("the settings lock {} was not taken: {e}", lock.display()))?;
    let mut doc = (*Settings::load(root)?.doc).clone();
    let held = Settings::from_doc(doc.clone()).words(key);
    if held != before {
        return Err(format!(
            "{key} moved while this write was judged; nothing written, ask again"
        ));
    }
    let written: Vec<Value> = if value.is_empty() {
        vec![Value::from("none")]
    } else {
        value.iter().map(|w| Value::from(w.as_str())).collect()
    };
    let prior = doc.get(key).cloned().unwrap_or(Value::Null);
    doc.insert(key.to_owned(), Value::Array(written.clone()));
    let bytes = fleetd_infra::json::encode(&doc).map_err(|e| e.to_string())?;
    let row = json!({
        "action": "set", "key": key, "phase": "intent", "ts": crate::clock::utc_stamp(now), "who": who, "why": why,
        "change": [prior_list(&prior), written],
    });
    let mut line = fleetd_infra::json::encode(&row).map_err(|e| e.to_string())?;
    line.push(b'\n');
    // The intent row first: a crash after it and before the replace leaves a row naming a write that did not land, which a
    // reader sees as intent (its phase); the other order would leave a landed write with no reason.
    let ledger_path = root.join(LEDGER);
    let mut f = fleetd_infra::fs::open_no_follow(
        &ledger_path,
        std::fs::OpenOptions::new().create(true).append(true),
        true,
    )
    .map_err(|e| format!("the settings ledger did not take the row: {e}"))?;
    if !f
        .metadata()
        .map_err(|e| format!("the settings ledger did not take the row: {e}"))?
        .is_file()
    {
        return Err("the settings ledger did not take the row: not a regular file".to_owned());
    }
    f.write_all(&line)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("the settings ledger did not take the row: {e}"))?;
    // The file keeps the mode it had (gen3's writer leaves it group-readable); a new one is the owner's alone.
    let mode = std::fs::metadata(root.join(OVERRIDES))
        .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
        .unwrap_or(0o600);
    replace_atomic(&root.join(OVERRIDES), &bytes, ReplaceOptions { mode })
        .map_err(|e| format!("{OVERRIDES} was not replaced: {e}"))
}

fn prior_list(prior: &Value) -> Value {
    match prior {
        Value::Array(_) => prior.clone(),
        _ => Value::Array(Vec::new()),
    }
}

/// The settings-ledger rows for `key`, oldest first: (`change` before, after, why, who, ts). An absent ledger has none.
/// The ledger is read a line at a time (`fleetd_infra::lines`), never whole.
pub fn ledger_rows(root: &Path, key: &str) -> Result<Vec<Value>, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    // fail-open-allow: NotFound is the absent ledger; every other open error is carried to the caller.
    let file = match fleetd_infra::fs::open_no_follow(&root.join(LEDGER), &mut opts, true) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("the settings ledger did not read ({e})")),
    };
    if !file
        .metadata()
        .map_err(|e| format!("the settings ledger did not read ({e})"))?
        .is_file()
    {
        return Err("the settings ledger did not read (not a regular file)".to_owned());
    }
    let mut rows = Vec::new();
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let line = line.map_err(|e| format!("the settings ledger did not read ({e})"))?;
        if !line.contains(key) {
            continue;
        }
        if let Some(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()).ok().filter(|row| row["key"] == key) {
            rows.push(row);
        }
    }
    Ok(rows)
}

/// Compare the compiled table, including multiline entries, with the two catalogs the CLI serves.
/// Remove a name when its setting ships. Neither a missing key nor a stale exception is silent.
#[test]
fn planner_defaults_have_catalog_entries() {
    use fleetd_store::settings::catalog::Catalog;
    use std::collections::BTreeSet;
    const OUTSTANDING: &[&str] = &[
        "agentcost.checkpoint_every_s",
        "autoswitch.agy_accounts",
        "autoswitch.agy_binary",
        "autoswitch.agy_data_dir",
        "autoswitch.agy_enabled",
        "autoswitch.agy_home_own",
        "autoswitch.agy_resume_prompt",
        "autoswitch.agy_seats",
        "autoswitch.agy_settle_s",
        "autoswitch.agy_shared",
        "autoswitch.agy_start_s",
        "autoswitch.agy_usage_first_s",
        "autoswitch.agy_usage_history_s",
        "autoswitch.agy_usage_record",
        "autoswitch.agy_usage_timeout_s",
        "autoswitch.agy_wall_quiet_s",
        "autoswitch.agy_weekly_bucket",
        "autoswitch.agy_weekly_floor",
        "autoswitch.claude_json_max_bytes",
        "autoswitch.dialog_auto_send",
        "autoswitch.dialog_last_rows",
        "autoswitch.dialog_settle_s",
        "autoswitch.owner_home",
        "autoswitch.refusal_tail_bytes",
        "autoswitch.resume_tail_bytes",
        "autoswitch.state_max_bytes",
        "autoswitch.token_margin_s",
        "burn.certify_lock_wait_s",
        "burn.record_max_bytes",
        "capacity.expiry_notice_lead_s",
        "capacity.expiry_notice_state_file",
        "capacity.expiry_notice_state_max_bytes",
        "capacity.owing_retell_s",
        "capacity.width_hold_standdown",
        "capacity.width_hold_states",
        "capacity.width_umbrella_links",
        "clock.zoneinfo_dir",
        "codemode.cursor_idle_s",
        "codemode.head_bytes",
        "codemode.hours",
        "codemode.lookback_hours",
        "codemode.read_chunk_bytes",
        "codemode.seek_grain_bytes",
        "codemode.seek_probe_lines",
        "codemode.slack_s",
        "keyspend.cutoff_rows",
        "planner.accounts_file",
        "planner.catalog_file",
        "planner.gen5_seats_dir",
        "planner.keyspend_record",
        "planner.meters_catalog",
        "planner.meters_catalog_max_bytes",
        "planner.modes_ledger",
        "planner.modes_tail_bytes",
        "planner.money_record",
        "planner.pace_record",
        "planner.pace_record_max_bytes",
        "planner.roster_max_bytes",
        "planner.seats_dir",
        "planner.settings_lock_poll_s",
        "planner.settings_lock_wait_s",
        "planner.slots_dir",
        "planner.slots_memo_max_bytes",
        "planner.usage_record",
        "planner.watch_buffer_bytes",
        "planpace.record_max_bytes",
        "seats.facts_cold_fold_mb_s",
        "seats.native_harness",
        "usagestated.lock_poll_s",
        "usagestated.lock_wait_s",
        "vendorread.state_walls",
    ];
    let (fleet, fab) = Catalog::shipped_merged_arcs();
    let names: BTreeSet<_> = DEFAULTS.iter().map(|(name, _)| *name).collect();
    let missing: BTreeSet<_> = names.iter().copied().filter(|k| !fleet.has(k) && !fab.has(k)).collect();
    let known: BTreeSet<_> = OUTSTANDING.iter().copied().collect();
    let added: Vec<_> = missing.difference(&known).collect();
    let stale: Vec<_> = known.difference(&missing).collect();
    eprintln!("planner defaults: {} entries, {} distinct, {} missing", DEFAULTS.len(), names.len(), missing.len());
    assert!(added.is_empty() && stale.is_empty(), "uncatalogued defaults: {added:?}; remove resolved exceptions: {stale:?}");
}

#[cfg(test)]
mod ledger_stream_tooth {
    //! The 12-07 memory tooth: this reader over a 64 MiB ledger whose answer is small holds at most a quarter of the file
    //! at once (the thread's heap high water, crate::teeth::PeakCounting); read whole, it held the file and more.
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

        let err = write_words(&dir, "test.words", &[], &["a".into()], "owner", "audit", 1_700_000_000.0);
        assert!(err.is_err(), "write_words must refuse symlinked settings ledger");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "SENTINEL");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn write_words_handles_huge_lock_wait_and_poll() {
        for (tag, wait_val, poll_val) in [
            ("huge", 1e30_f64, 1e30_f64),
            ("instant-overflow", 1e15_f64, 0.01_f64),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "g5-w2-settings-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = json!({
                "planner.settings_lock_wait_s": wait_val,
                "planner.settings_lock_poll_s": poll_val
            });
            std::fs::write(dir.join(OVERRIDES), cfg.to_string()).unwrap();

            let res = write_words(
                &dir,
                "test.words",
                &[],
                &["a".into()],
                "owner",
                "hardening",
                1_700_000_000.0,
            );
            let _ = std::fs::remove_dir_all(&dir);
            assert!(res.is_ok(), "write_words failed for {tag}: {res:?}");
        }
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
}
