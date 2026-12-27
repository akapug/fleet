
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use fleetd_store::store_model::StoreEntry;
use serde_json::{json, Map};

use crate::away_ending::{clock_refusal, ending_directive, ending_short, headline_ending, stop_ending};
use crate::ghosttip::{self, normalize, settle_after, turn_line, what_next};
use crate::heldwall::{step_wall, HeldStep, STATE_WALL_KEY, STORE_WALL_KEY};
use crate::inject_format::{
    entry_content_fp, is_cooled, lean_keeps, pointer_line, prompt_budget, prompt_pinned_budget,
    render_jit_entry, window_cap,
};
use crate::pinned::{order_by_prompt, pinned_admission, pinned_alarm, PinnedConfig, PinnedEntry, PinnedLane};
use crate::pinnedlane::PinnedSource;
use crate::prompt_lanes::{ending_lane, fill_clause, state_lane_with_fill, Arrival};

fn scratch(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("t14079-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_entry(id: &str, statement: &str, gloss: &str) -> StoreEntry {
    serde_json::from_value(json!({
        "entry_type": "premise",
        "id": id,
        "slug": id,
        "legacy": false,
        "term_scope": "",
        "status": "live",
        "statement": statement,
        "moves": "",
        "gloss": gloss,
        "keywords": "",
        "alias_triggers": "",
        "canonical": "",
        "gates": "",
        "gate_probes": "",
        "confidence": 0.9,
        "load_class": "",
        "pin": false,
        "project": "",
        "scope": "",
        "source_root": "",
        "path": "",
        "valid_until": "",
        "stated_ts": "",
        "last_updated": "",
        "evidence": [],
        "superseded_by": "",
        "retracted_reason": "",
        "owner_said": "",
        "body": ""
    }))
    .expect("sample StoreEntry")
}

// =========================================================================
// 1-9. away.ending_* (8 keys) + away.midturn_owner_present (1 key)
// =========================================================================

#[test]
fn away_ending_headline_format_legend_and_tz_drive_directive_and_short() {
    let mut settings = BTreeMap::from([
        ("away.ending_mode".into(), json!("headline")),
        ("away.ending_headline_format".into(), json!("<h:mm> // <change> | land N(P) | ACL<n>")),
        ("away.ending_headline_legend".into(), json!("N = read 0-100, (P) = next-hour")),
        ("away.ending_tz".into(), json!("America/New_York")),
    ]);
    let dir = ending_directive(&settings, None);
    assert!(dir.contains("headline format: <h:mm> // <change> | land N(P) | ACL<n>"), "{dir}");
    assert!(dir.contains("N = read 0-100, (P) = next-hour"), "{dir}");
    assert!(dir.contains("ACL = your alignment confidence"), "{dir}");
    assert!(dir.contains("TZ=America/New_York date"), "{dir}");

    // ending_lane picks up configured headline format/legend too.
    let lane = ending_lane(
        Path::new("."),
        &settings,
        &BTreeMap::new(),
        None,
        Some("sess-hl"),
        || Arrival::Passive,
        || Ok(None),
        || false,
        1024,
    );
    assert!(lane.block.as_deref().is_some_and(|b| b.contains("TZ=America/New_York")), "{lane:?}");

    let short_with = ending_short(&settings, None);
    assert!(short_with.contains("scores re-judged this turn"), "{short_with}");
    settings.insert("away.ending_headline_legend".into(), json!(""));
    let short_without = ending_short(&settings, None);
    assert!(!short_without.contains("scores re-judged this turn"), "{short_without}");
}

#[test]
fn away_ending_journal_clock_and_patterns_and_custom_drive_validation() {
    // away.ending_journal_clock toggles clock instruction in journal directive
    let mut s = BTreeMap::from([
        ("away.ending_mode".into(), json!("journal")),
        ("away.ending_journal_clock".into(), json!(false)),
        ("away.ending_tz".into(), json!("UTC")),
    ]);
    assert!(!ending_directive(&s, None).contains("<h:mma>/"));
    s.insert("away.ending_journal_clock".into(), json!(true));
    let with_clock = ending_directive(&s, None);
    assert!(with_clock.contains("<h:mma>/") && with_clock.contains("TZ=UTC date"), "{with_clock}");

    // away.ending_journal_pattern controls fullmatch in journal mode
    s.insert("away.ending_journal_pattern".into(), json!(r"J-\d+ // .+"));
    assert!(headline_ending(&s, "J-4 // fixed bug", None));
    assert!(!headline_ending(&s, "4 // fixed bug / ACL90", None));

    // away.ending_custom controls fullmatch in custom mode
    let mut custom = BTreeMap::from([
        ("away.ending_mode".into(), json!("custom")),
        ("away.ending_custom".into(), json!(r"OK:[a-z]+")),
    ]);
    assert!(headline_ending(&custom, "OK:done", None));
    assert!(!headline_ending(&custom, "BAD:123", None));
    custom.insert("away.ending_custom".into(), json!(r"BAD:\d+"));
    assert!(headline_ending(&custom, "BAD:123", None));

    // away.ending_time_pattern controls fullmatch in time mode
    let mut time_s = BTreeMap::from([
        ("away.ending_mode".into(), json!("time")),
        ("away.ending_time_pattern".into(), json!(r"\d{2}:\d{2}")),
    ]);
    assert!(headline_ending(&time_s, "14:05", None));
    assert!(!headline_ending(&time_s, "2:05pm", None));
    time_s.insert("away.ending_time_pattern".into(), json!(r"\d{1,2}:\d{2}(am|pm)"));
    assert!(headline_ending(&time_s, "2:05pm", None));
}

#[test]
fn away_ending_clock_skew_minutes_and_tz_refuse_stale_clock() {
    let now_s = 1_797_530_400_i64;
    let mut s = BTreeMap::from([
        ("away.ending_mode".into(), json!("time")),
        ("away.ending_tz".into(), json!("America/Los_Angeles")),
        ("away.ending_clock_skew_minutes".into(), json!(3)),
    ]);
    assert!(clock_refusal(&s, "10:02am", now_s).is_none());
    let refused = clock_refusal(&s, "10:10am", now_s);
    assert!(refused.as_deref().is_some_and(|r| r.contains("10 minutes apart")), "{refused:?}");

    // Raising away.ending_clock_skew_minutes admits 10:10am.
    s.insert("away.ending_clock_skew_minutes".into(), json!(15));
    assert!(clock_refusal(&s, "10:10am", now_s).is_none());

    // Changing away.ending_tz to UTC shifts expected clock to 6:00pm (18:00).
    s.insert("away.ending_tz".into(), json!("UTC"));
    s.insert("away.ending_clock_skew_minutes".into(), json!(3));
    assert!(clock_refusal(&s, "6:00pm", now_s).is_none());
    assert!(clock_refusal(&s, "10:00am", now_s).is_some());
}

#[test]
fn away_midturn_owner_present_toggles_stop_ending_refusal() {
    let dir = scratch("midturn");
    let session = "sess-midturn";
    let transcript = dir.join(format!("{session}.jsonl"));
    // Machine-opened turn followed by a proven owner mid-turn queued_command attachment.
    let opening = json!({
        "type": "user",
        "sessionId": session,
        "isSidechain": false,
        "turnOrigin": "cron",
        "promptId": "p-open",
        "timestamp": "2026-12-17T18:00:00Z",
        "message": {"role": "user", "content": "[fleet chat] wake"}
    });
    let midturn = json!({
        "type": "attachment",
        "sessionId": session,
        "isSidechain": false,
        "uuid": "u-mid-1",
        "timestamp": "2026-12-17T18:00:05Z",
        "attachment": {
            "type": "queued_command",
            "commandMode": "prompt",
            "humanTurn": true,
            "origin": {"kind": "human"},
            "delivery_id": "deliv-1",
            "timestamp": "2026-12-17T18:00:05Z",
            "prompt": "owner typed this mid-turn"
        }
    });
    fs::write(&transcript, format!("{opening}\n{midturn}\n")).unwrap();

    let mut payload = Map::new();
    payload.insert("session_id".into(), json!(session));
    payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
    payload.insert("last_assistant_message".into(), json!("Long multi-line prose reply\nwith details."));

    let mut settings = BTreeMap::from([
        ("away.ending_mode".into(), json!("headline")),
        ("away.ending_enforced".into(), json!(true)),
        ("away.midturn_owner_present".into(), json!(true)),
    ]);
    let admitted = stop_ending(&dir, &settings, &BTreeMap::new(), &payload, None, 1_797_530_400);
    assert!(admitted.is_none(), "midturn owner message makes turn present: {admitted:?}");

    settings.insert("away.midturn_owner_present".into(), json!(false));
    let refused = stop_ending(&dir, &settings, &BTreeMap::new(), &payload, None, 1_797_530_400);
    assert!(refused.as_deref().is_some_and(|r| r.contains("AWAY(ownerwords)")), "{refused:?}");
    let _ = fs::remove_dir_all(&dir);
}

// away.ghost_tip_* (4 keys) =========================================================================

#[test]
fn away_ghost_tip_seats_log_max_chars_and_next_max_bytes() {
    let dir = scratch("ghosttip");
    let log_name = "custom-ghost.jsonl";
    let transcript = dir.join("sess-gt.jsonl");
    fs::write(&transcript, "").unwrap();

    let mut settings = BTreeMap::from([
        ("away.ghost_tip_seats".into(), json!(["seat-a"])),
        ("away.ghost_tip_log".into(), json!(log_name)),
        ("away.ghost_tip_max_chars".into(), json!(30)),
        ("away.ghost_tip_next_max_bytes".into(), json!(4096)),
    ]);

    let mut payload = Map::new();
    payload.insert("session_id".into(), json!("sess-gt"));
    payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));

    // Non-listed seat receives nothing.
    let (none_line, none_after) = turn_line(
        &dir, &dir, None, &settings, Some("seat-b"), Some("sess-gt"),
        &payload, true, true, 100.0,
        Some(&|_| Ok((normalize("run full integration tests now please", 30), "nonempty"))),
    );
    assert!(none_line.is_none() && none_after.is_none());

    // Listed seat receives normalized tip truncated to away.ghost_tip_max_chars (30) and writes to away.ghost_tip_log.
    let raw_draft = "run the entire verification suite across all crates right now";
    let norm = normalize(raw_draft, ghosttip::max_chars(&settings));
    assert!(norm.chars().count() <= 30 && norm.ends_with('…'), "{norm}");
    let (line, after) = turn_line(
        &dir, &dir, None, &settings, Some("seat-a"), Some("sess-gt"),
        &payload, true, true, 100.0,
        Some(&move |_| Ok((norm.clone(), "nonempty"))),
    );
    assert!(line.as_deref().is_some_and(|l| l.starts_with("[ghost tip]") && l.contains("UNVERIFIED-GHOST")), "{line:?}");
    let after_val = after.expect("staged ghost tip after payload");
    settle_after(&dir, &settings, &after_val);

    let log_file = dir.join(log_name);
    let logged = fs::read_to_string(&log_file).expect("custom ghost log written");
    assert!(logged.contains("\"kind\":\"tip\""), "{logged}");

    // Test away.ghost_tip_next_max_bytes bounding what_next transcript read.
    let pad = "x".repeat(5000);
    let first_msg = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "first-step"}, {"type": "tool_use", "name": "Bash"}]}});
    let late_msg = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": pad}, {"type": "tool_use", "name": "LateTool"}]}});
    fs::write(&transcript, format!("{first_msg}\n{late_msg}\n")).unwrap();

    let (words_small, tools_small) = what_next(&transcript.to_string_lossy(), 0, &settings);
    assert_eq!(words_small.as_deref(), Some("first-step"));
    assert_eq!(tools_small, vec!["Bash"]);

    settings.insert("away.ghost_tip_next_max_bytes".into(), json!(16384));
    let (_words_big, tools_big) = what_next(&transcript.to_string_lossy(), 0, &settings);
    assert_eq!(tools_big, vec!["Bash", "LateTool"]);

    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// 14-16. inject.prompt_budget, inject.prompt_pinned_pct, inject.index_projects_max
// =========================================================================

#[test]
fn inject_prompt_budget_and_prompt_pinned_pct_reorder_and_cap_pinned() {
    let e_a = PinnedEntry {
        id: "rule-alpha".into(),
        etype: "premise".into(),
        statement: "Alpha rule about deployment pipeline verification steps.".into(),
        gloss: String::new(),
        source: String::new(),
        confidence: 0.9,
        status: "live".into(),
        load_class: "always".into(),
        stamp: String::new(),
        gates: vec![],
        valid_until: None,
        extra: BTreeMap::from([("keywords".into(), json!("deployment, pipeline"))]),
    };
    let e_b = PinnedEntry {
        id: "rule-beta".into(),
        etype: "premise".into(),
        statement: "Beta rule about rust clippy lints and compiler checks.".into(),
        gloss: String::new(),
        source: String::new(),
        confidence: 0.9,
        status: "live".into(),
        load_class: "always".into(),
        stamp: String::new(),
        gates: vec![],
        valid_until: None,
        extra: BTreeMap::from([("keywords".into(), json!("clippy, compiler"))]),
    };

    let mut settings = BTreeMap::from([
        ("inject.prompt_budget".into(), json!(150)),
        ("inject.prompt_pinned_pct".into(), json!(60)),
    ]);
    let pb = prompt_budget(&settings);
    assert_eq!(pb, 150);
    // 60% of 150 = 90 bytes -> fits ONE rule (~72B), drops the other!
    let share_60 = prompt_pinned_budget(&settings, pb, 1860);
    assert_eq!(share_60, 90);

    let mut lane = PinnedLane {
        always: vec![e_a.clone(), e_b.clone()],
        corpus: vec![e_a, e_b],
    };
    order_by_prompt(&mut lane.always, "please check rust clippy compiler warnings");
    assert_eq!(lane.always[0].id, "rule-beta", "prompt-matched rule walks first");

    let cfg = PinnedConfig { pinned_budget: share_60, ..PinnedConfig::default() };
    let mut admitted = pinned_admission(&lane, &[], &cfg).unwrap();
    admitted.by_prompt = true;
    assert_eq!(admitted.ids, vec!["rule-beta"]);
    assert_eq!(admitted.dropped_ids, vec!["rule-alpha"]);
    let alarm = pinned_alarm(&admitted, &cfg).unwrap();
    assert!(alarm.contains("inject.prompt_budget"), "{alarm}");

    // Raising inject.prompt_pinned_pct to 100 lets BOTH rules fit under 150B: 73B (rule-beta) + 1 + 35B (its source
    // line) + 76B (rule-alpha) = 185B, so the budget here is the room both need, source lines included.
    settings.insert("inject.prompt_pinned_pct".into(), json!(100));
    let share_100 = prompt_pinned_budget(&settings, pb, 1860);
    assert_eq!(share_100, 150);
    let cfg_all = PinnedConfig { pinned_budget: 190, ..PinnedConfig::default() };
    let admitted_all = pinned_admission(&lane, &[], &cfg_all).unwrap();
    assert_eq!(admitted_all.ids.len(), 2);
    assert!(admitted_all.lines.iter().any(|l| l.contains("no owner source")), "the first rule's source line is charged too: {:?}", admitted_all.lines);
}

#[test]
fn inject_index_projects_max_bounds_pinned_source_cache() {
    let dir = scratch("idx-max");
    let store = dir.join("premises");
    fs::create_dir_all(&store).unwrap();
    let rule = "---\nname: premise-test-pinned\nmetadata:\n  type: premise\n  id: test-pinned\n  statement: Always verify.\n  confidence: 1.00\n  load_class: always\n  status: live\n  stated_ts: 2026-12-01T00:00:00Z\n---\n\nAlways verify.\n";
    let rule_path = store.join("premise-test-pinned.md");
    fs::write(&rule_path, rule).unwrap();
    // Backdate mtime past racy_s so lens_snapshot caches entries.
    let old = std::time::SystemTime::now() - Duration::from_secs(30);
    let _ = fs::File::options().write(true).open(&rule_path).and_then(|f| f.set_modified(old));

    let settings = Arc::new(BTreeMap::from([("inject.index_projects_max".into(), json!(2))]));
    let src = PinnedSource::new(
        vec![],
        Some(dir.clone()),
        None,
        settings,
        PinnedConfig::default(),
    );
    assert!(src.build_pinned_lane(Some("proj-a")).is_some());
    assert!(src.build_pinned_lane(Some("proj-b")).is_some());
    assert!(src.build_pinned_lane(Some("proj-c")).is_some());
    assert_eq!(src.cached_lens_count(), 2, "inject.index_projects_max=2 must cap held lenses to 2");
    let _ = fs::remove_dir_all(&dir);
}

// =========================================================================
// 17-22. inject.jit_entry_chars, cut_marker, cut_exception_words,
//        entry_render, pointer_gloss_chars, cooldown_escape_pct
// =========================================================================

#[test]
fn inject_jit_entry_chars_cut_marker_and_cut_exception_words() {
    let long_stmt = "A finished lane lands through the gated land door rather than pushing straight to main. A plain git push to main is allowed only when the owner explicitly declares a break-glass override.";
    let entry = sample_entry("land-door", long_stmt, "");

    // Default: cut_marker=true, exception word detected from trailing sentence.
    let mut s = BTreeMap::from([
        ("inject.jit_entry_chars".into(), json!(120)),
        ("inject.cut_marker".into(), json!(true)),
        ("inject.cut_exception_words".into(), json!(["override", "allowed"])),
    ]);
    let rendered = render_jit_entry(&entry, &s, false);
    assert!(rendered.chars().count() <= 120, "must fit jit_entry_chars=120: {rendered}");
    assert!(rendered.contains("[cut +2 sentences: exception 'override']"), "{rendered}");

    // Customizing inject.cut_exception_words changes the named exception word.
    s.insert("inject.cut_exception_words".into(), json!(["break-glass"]));
    let custom_exc = render_jit_entry(&entry, &s, false);
    assert!(custom_exc.contains("exception 'break-glass'"), "{custom_exc}");

    // Disabling inject.cut_marker removes the marker.
    s.insert("inject.cut_marker".into(), json!(false));
    let no_mark = render_jit_entry(&entry, &s, false);
    assert!(!no_mark.contains("[cut +"), "{no_mark}");

    // Tightening inject.jit_entry_chars to 60 shortens the output.
    s.insert("inject.jit_entry_chars".into(), json!(60));
    let short = render_jit_entry(&entry, &s, false);
    assert!(short.chars().count() <= 60 && short.ends_with('…'), "{short}");
}

#[test]
fn inject_entry_render_and_pointer_gloss_chars() {
    let entry = sample_entry("short-rule", "Full long statement text.", "Short author gloss");
    let mut s = BTreeMap::from([
        ("inject.entry_render".into(), json!("pointer")),
        ("inject.pointer_gloss_chars".into(), json!(0)),
    ]);

    // Already in context + pointer mode + pointer_gloss_chars=0 -> bare pointer id.
    let ptr0 = render_jit_entry(&entry, &s, true);
    assert_eq!(ptr0, "PREMISE short-rule:");

    // Raising pointer_gloss_chars allows the author's gloss to ride beside the pointer.
    s.insert("inject.pointer_gloss_chars".into(), json!(40));
    let ptr40 = pointer_line(&entry, &s);
    assert_eq!(ptr40, "PREMISE short-rule: Short author gloss");

    // Switching inject.entry_render=gloss renders the whole gloss even when already in context.
    s.insert("inject.entry_render".into(), json!("gloss"));
    let full = render_jit_entry(&entry, &s, true);
    assert_eq!(full, "Short author gloss");
}

#[test]
fn inject_cooldown_escape_pct_controls_refire_threshold() {
    let entry = sample_entry("cool-rule", "Always verify.", "");
    let fp = entry_content_fp(&entry);
    let mut s = BTreeMap::from([("inject.cooldown_escape_pct".into(), json!(200))]);

    // 1.5x score stays suppressed under 200%, 2.0x escapes.
    assert!(is_cooled(&s, Some(0.4), Some(&fp), 0.6, &fp));
    assert!(!is_cooled(&s, Some(0.4), Some(&fp), 0.8, &fp));
    // Score 0 never escapes by score; rewritten content fingerprint always escapes.
    assert!(is_cooled(&s, Some(0.0), Some(&fp), 10.0, &fp));
    assert!(!is_cooled(&s, Some(0.4), Some("different-fp"), 0.1, &fp));

    // Raising cooldown_escape_pct to 300 keeps 2.0x suppressed until 3.0x.
    s.insert("inject.cooldown_escape_pct".into(), json!(300));
    assert!(is_cooled(&s, Some(0.4), Some(&fp), 0.8, &fp));
    assert!(!is_cooled(&s, Some(0.4), Some(&fp), 1.2, &fp));
}

// =========================================================================
// 23-27. inject.window_cap_ladder, fill_share, lean_keeps,
//        store_wall_ms, state_wall_ms
// =========================================================================

#[test]
fn inject_window_cap_ladder_picks_tier_or_keeps_flat() {
    let s = BTreeMap::from([(
        "inject.window_cap_ladder".into(),
        json!(["600000:9000", "250000:6000", "100000:4500", "0:3000"]),
    )]);
    assert_eq!(window_cap(&s, Some(1_000_000), 5500), 9000);
    assert_eq!(window_cap(&s, Some(400_000), 5500), 6000);
    assert_eq!(window_cap(&s, Some(180_000), 5500), 4500);
    assert_eq!(window_cap(&s, Some(66_000), 5500), 3000);
    assert_eq!(window_cap(&s, None, 5500), 5500, "unknown window keeps flat cap unchanged");
}

#[test]
fn inject_fill_share_gates_state_line_context_clause() {
    let dir = scratch("fill-share");
    fs::create_dir_all(dir.join(".state")).unwrap();
    fs::write(
        dir.join(".state/autofold-fill.json"),
        json!({"seat-x": {"window": 1_000_000, "trigger": 550_000}}).to_string(),
    )
    .unwrap();
    let transcript = dir.join("t.jsonl");
    let usage_row = json!({
        "type": "assistant",
        "message": {"usage": {"input_tokens": 500_000, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}
    });
    fs::write(&transcript, format!("{usage_row}\n")).unwrap();

    // 500k / 1M = 0.5 >= 0.4 -> emits fill clause into state line even without pulse.json.
    let mut s = BTreeMap::from([("inject.fill_share".into(), json!(0.4))]);
    let clause = fill_clause(&dir, &s, Some("seat-x"), Some(&transcript.to_string_lossy()));
    assert_eq!(clause.as_deref(), Some("context 500k of 1M, fold at 550k"));
    let lane = state_lane_with_fill(&dir, 400, false, 0, clause.as_deref(), None, None);
    assert_eq!(lane.line.as_deref(), Some("[fleet state] context 500k of 1M, fold at 550k"));

    // Raising inject.fill_share to 0.6 suppresses the 50% fill clause; 0 also disables it.
    s.insert("inject.fill_share".into(), json!(0.6));
    assert!(fill_clause(&dir, &s, Some("seat-x"), Some(&transcript.to_string_lossy())).is_none());
    s.insert("inject.fill_share".into(), json!(0.0));
    assert!(fill_clause(&dir, &s, Some("seat-x"), Some(&transcript.to_string_lossy())).is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inject_lean_keeps_filters_kinds_under_lean_profile() {
    let mut s = BTreeMap::from([("inject.lean_keeps".into(), json!(["store", "state"]))]);
    let non_lean = BTreeMap::new();
    assert!(lean_keeps(&s, &non_lean, None).is_none());

    let lean_env = BTreeMap::from([("FLEET_PROFILE".into(), "lean".into())]);
    let kept = lean_keeps(&s, &lean_env, None).unwrap();
    assert!(kept.contains("store") && kept.contains("state") && !kept.contains("reflex"));

    s.insert("inject.lean_keeps".into(), json!(["store", "reflex", "bogus_kind"]));
    let kept2 = lean_keeps(&s, &lean_env, None).unwrap();
    assert!(kept2.contains("store") && kept2.contains("reflex") && !kept2.contains("state") && !kept2.contains("bogus_kind"));
}

#[test]
fn inject_store_wall_ms_and_state_wall_ms_hold_wall_and_carry_late_result() {
    let future = Some(Instant::now() + Duration::from_secs(10));
    // 0 runs inline (None wall); >0 returns bounded Duration.
    let s_inline = BTreeMap::from([
        (STORE_WALL_KEY.into(), json!(0)),
        (STATE_WALL_KEY.into(), json!(0)),
    ]);
    assert!(step_wall(&s_inline, STORE_WALL_KEY, 500, future).is_none());
    assert!(step_wall(&s_inline, STATE_WALL_KEY, 250, future).is_none());

    let s_walled = BTreeMap::from([
        (STORE_WALL_KEY.into(), json!(25)),
        (STATE_WALL_KEY.into(), json!(25)),
    ]);
    let store_wall = step_wall(&s_walled, STORE_WALL_KEY, 500, future);
    let state_wall = step_wall(&s_walled, STATE_WALL_KEY, 250, future);
    assert!(store_wall.is_some_and(|d| d <= Duration::from_millis(25)));
    assert!(state_wall.is_some_and(|d| d <= Duration::from_millis(25)));

    // Deterministic channel proof: worker blocks past wall, caller returns early (answered=false),
    // then releasing the worker carries the late value for the session's next prompt.
    let runner: HeldStep<String> = HeldStep::new("test-carry");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (answered, val) = runner.run("sess-carry", Some(Duration::from_millis(10)), move || {
        let _ = release_rx.recv();
        "carried-answer".to_string()
    });
    assert!(!answered && val.is_none(), "blocked step must leave behind past wall");
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut got = None;
    while Instant::now() < deadline {
        if let Some(c) = runner.take_carried("sess-carry") {
            got = Some(c);
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(got.as_deref(), Some("carried-answer"));
}
