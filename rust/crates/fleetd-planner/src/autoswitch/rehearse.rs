//! Runs inside `fleet autoswitch`'s existing pass — no new watcher, no extra `orca` or `agy`
//! calls, nothing moved, no selection turned. Each switch rehearses once a day (and on every
//! `--dry-run`) and produces one line: `"would move AGENT from A to B"` after proving program
//! found, sign-in answers, record fits, and folder fits, or `"would not move ..."` naming why.
//! Any switch (Claude, Codex, Gemini) without a reading for one hour tells the switch's keeper
//! once per blind stretch through one shared alarm (`switch_blind`).

use super::agy::{
    account_of, binary_of, cached_reading, five_hour_spent, left, no_conversation, orca_reading,
    pct, roomy_login, seat_bucket, user_home, with_account, Account, Orca,
};
use super::rule::{self, Reading};
use super::{real, HostAccount, Pass, RETIRING};
use crate::agymeter::{identity_from_reading, same_login};
use crate::modes::MainPace;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Daily cadence for live switch rehearsal lines (24 h).
pub const REHEARSE_EVERY_S: f64 = 86_400.0;
/// Duration without a reading before the shared alarm tells the switch's keeper once (1 h).
pub const BLIND_ALARM_S: f64 = 3_600.0;
/// State key in `autoswitch.json` holding each switch's last daily rehearsal.
pub const REHEARSAL_KEY: &str = "switch_rehearsal";
/// State key in `autoswitch.json` holding each switch's active blind stretch.
pub const BLIND_KEY: &str = "switch_blind";

/// Record whether `switch` (`"claude"`, `"codex"`, or `"gemini"`) obtained a reading this pass.
/// A successful reading clears any standing blind stretch; a failure preserves the earliest `since`.
pub(crate) fn note_reading(p: &mut Pass, switch: &str, outcome: Result<(), &str>) {
    let mut doc = p.get(BLIND_KEY).as_object().cloned().unwrap_or_default();
    match outcome {
        Ok(()) => {
            if doc.remove(switch).is_none() {
                return;
            }
        }
        Err(why) => {
            // Nothing tried for as long as the alarm waits (the front was down, or no agent was on the account): a new stretch.
            let held = doc.get(switch).filter(|e| e["last"].as_f64().is_some_and(|at| p.now - at <= BLIND_ALARM_S));
            let since = held
                .and_then(|e| e["since"].as_f64())
                .filter(|t| t.is_finite())
                .unwrap_or(p.now);
            let told = held.and_then(|e| e["told"].as_bool()).unwrap_or(false);
            doc.insert(
                switch.to_owned(),
                json!({"since": since, "last": p.now, "told": told, "why": why}),
            );
        }
    }
    p.set(BLIND_KEY, Value::Object(doc));
}

/// Shared 1-hour blind-switch alarm across Claude, Codex, and Gemini.
/// Tells the switch's keeper once per blind stretch once `now - since >= BLIND_ALARM_S`, and only in a pass whose own read
/// failed: a switch nobody asked (its last agent rests or left) is not blind.
pub(crate) fn check_blind(p: &mut Pass) -> Vec<String> {
    let mut doc = p.get(BLIND_KEY).as_object().cloned().unwrap_or_default();
    let mut lines = Vec::new();
    let mut changed = false;
    for switch in ["claude", "codex", "gemini"] {
        let Some(entry) = doc.get_mut(switch) else {
            continue;
        };
        if entry["told"] == true || (!p.dry && entry["last"].as_f64() != Some(p.now)) {
            continue;
        }
        let Some(since) = entry["since"].as_f64().filter(|t| t.is_finite()) else {
            continue;
        };
        let blind_s = p.now - since;
        if blind_s < BLIND_ALARM_S {
            continue;
        }
        let why = entry["why"].as_str().unwrap_or("no reading").to_owned();
        let keeper = fleetd_seats::realms::keeper_of(&p.root, None, &["autoswitch", fleetd_seats::here!()])
            .or_else(|| Some(p.s.text("seats.integrator_seat")).filter(|l| !l.trim().is_empty()));
        if p.dry {
            let who = keeper.as_deref().unwrap_or("the keeper");
            lines.push(format!(
                "switch blind {switch}: WOULD tell {who} once — no reading for {}m since {} ({why})",
                (blind_s / 60.0).round() as i64,
                rule::short(Some(since))
            ));
            continue;
        }
        let body = format!(
            "fleet-autoswitch: {switch} switch has been blind (no reading) for {}m since {} ({why}).",
            (blind_s / 60.0).round() as i64,
            rule::short(Some(since))
        );
        let key = format!("autoswitch/switch-blind/{switch}/{}", since as i64);
        let told = p.page_to(Ok(keeper), &body, &key);
        entry["told"] = json!(!told.contains("failed"));
        changed = true;
        lines.push(format!(
            "switch blind {switch}: no reading for {}m since {} ({why}); {told}",
            (blind_s / 60.0).round() as i64,
            rule::short(Some(since))
        ));
    }
    if changed {
        p.set(BLIND_KEY, Value::Object(doc));
    }
    lines
}

/// Whether `switch` should emit a rehearsal line on this pass (always on `--dry-run`, once per 24 h live).
pub(crate) fn should_rehearse(p: &Pass, switch: &str) -> bool {
    if p.dry {
        return true;
    }
    p.get(REHEARSAL_KEY)[switch]["at"]
        .as_f64()
        .filter(|t| t.is_finite())
        .is_none_or(|at| p.now - at >= REHEARSE_EVERY_S)
}

/// Record the daily rehearsal timestamp and lines in `autoswitch.json` (no-op on `--dry-run`).
pub(crate) fn record_rehearsal(p: &mut Pass, switch: &str, lines: &[String]) {
    if p.dry || lines.is_empty() {
        return;
    }
    let mut doc = p.get(REHEARSAL_KEY).as_object().cloned().unwrap_or_default();
    doc.insert(switch.to_owned(), json!({"at": p.now, "lines": lines}));
    p.set(REHEARSAL_KEY, Value::Object(doc));
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Verify that `binary` resolves to an existing executable file (direct path or via `PATH`).
pub(crate) fn find_program(binary: &str) -> Result<PathBuf, String> {
    let bin = binary.trim();
    if bin.is_empty() {
        return Err("program not named in agent_cmd".into());
    }
    if bin.contains('/') {
        let p = PathBuf::from(bin);
        return if is_executable_file(&p) {
            Ok(p)
        } else {
            Err(format!("program {bin} not found or not executable"))
        };
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(bin);
            if is_executable_file(&cand) {
                return Ok(cand);
            }
        }
    }
    Err(format!("program {bin} not found on PATH"))
}

/// Verify target home folder (and seat worktree folder, if named) exist as directories.
fn check_folders(target_home: &Account, rec: &Value) -> Result<(), String> {
    let home_dir = target_home.home().map(PathBuf::from).unwrap_or_else(user_home);
    if !home_dir.is_dir() {
        return Err(format!("folder {} missing", home_dir.display()));
    }
    if let Some(wt) = rec["worktree"].as_str().filter(|s| !s.trim().is_empty()) {
        if !Path::new(wt).is_dir() {
            return Err(format!("worktree folder {wt} missing"));
        }
    }
    Ok(())
}

/// Verify the seat record can be rewritten onto `target_home` and its conversation store fits.
fn check_record(
    p: &Pass,
    homes: &[Account],
    from_home: &Account,
    target_home: &Account,
    rec: &Value,
    session: &str,
) -> Result<(), String> {
    if let Some(err) = rec.get("error") {
        return Err(format!("record does not read ({err})"));
    }
    let stays = from_home == target_home;
    let cmd = rec["agent_cmd"].as_str().unwrap_or_default();
    if !stays {
        with_account(cmd, homes, target_home).map_err(|e| format!("record does not fit ({e})"))?;
        if !session.is_empty() {
            let ambient = homes.iter().find(|a| a.home().is_none());
            let has_conv = p.holds(target_home, session)
                || ambient.is_some_and(|amb| p.holds(amb, session));
            if !has_conv {
                return Err(format!("record does not fit ({})", no_conversation(session)));
            }
        }
    }
    Ok(())
}

fn format_five_h(r: &Reading) -> String {
    r.session_percent
        .map_or_else(|| "UNKNOWN".into(), |used| format!("{:.0}%", (100.0 - used).max(0.0)))
}

/// Per-seat snapshot collected during `agy::orca_pass` so rehearsal reuses the pass's own readings.
pub(super) struct OrcaRehearsalSeat {
    pub seat: String,
    pub from_name: String,
    pub from_id: String,
    pub home: Account,
    pub reading: Result<Reading, String>,
}

/// Build the daily Gemini rehearsal lines in Orca mode without selecting, writing, or moving anything.
pub(super) fn gemini_orca(
    p: &Pass,
    o: &Orca<'_>,
    seats: &[OrcaRehearsalSeat],
    records: &[(String, Value)],
) -> Vec<String> {
    let floor = p.num("autoswitch.agy_weekly_floor");
    let reset_s = p.s.number("autoswitch.agy_same_account_reset_s").unwrap_or(60.0);
    let frac = crate::agymeter::AGY_SAME_ACCOUNT_FRACTION;
    let mut lines = Vec::new();
    for item in seats {
        let Some((_, rec)) = records.iter().find(|(s, _)| s == &item.seat) else {
            continue;
        };
        let line = rehearse_one_orca(p, o, item, rec, records, floor, reset_s, frac);
        lines.push(line);
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn rehearse_one_orca(
    p: &Pass,
    o: &Orca<'_>,
    item: &OrcaRehearsalSeat,
    rec: &Value,
    records: &[(String, Value)],
    floor: f64,
    reset_s: f64,
    frac: f64,
) -> String {
    let fail = |why: String| {
        format!(
            "rehearsal gemini: would not move {} from {}: {why} (no move)",
            item.seat, item.from_name
        )
    };
    let cmd = rec["agent_cmd"].as_str().unwrap_or_default();
    let Some(binary) = binary_of(cmd) else {
        return fail("record agent_cmd runs no agy".into());
    };
    if let Err(why) = find_program(&binary) {
        return fail(why);
    }
    let own_reading = match &item.reading {
        Ok(r) => r,
        Err(why) => return fail(format!("current account sign-in did not answer ({why})")),
    };
    let bucket = seat_bucket(&p.s, rec);
    let active_ident = identity_from_reading(own_reading, Some(item.from_id.clone()));

    let (chosen, _, _, blocked) = roomy_login(p, o, records, &item.seat, &item.from_id, own_reading, &bucket);
    let mut reasons: Vec<String> = blocked
        .into_iter()
        .map(|(name, why)| format!("{name} not taken, because {why}"))
        .collect();
    for a in &o.listing.accounts {
        if a.id == item.from_id {
            continue;
        }
        let got = orca_reading(p, o, a, &bucket);
        match got {
            Err(why) => {
                if let Some(refusal) = fleetd_seats::agy_signin::agy_login_refusal_text(&why) {
                    reasons.push(format!("{} sign-in refused ({refusal})", a.name));
                } else {
                    reasons.push(format!("{} sign-in did not answer ({why})", a.name));
                }
            }
            Ok(r) => {
                let is_same = active_ident
                    .as_ref()
                    .zip(identity_from_reading(&r, Some(a.id.clone())))
                    .is_some_and(|(l, rr)| same_login(l, &rr, reset_s, frac));
                if is_same {
                    reasons.push(format!("{} holds the same login as {}", a.name, item.from_name));
                    continue;
                }
                if left(&r) <= floor {
                    reasons.push(format!(
                        "{} is at its weekly floor ({} left, resets {})",
                        a.name,
                        pct(&r),
                        rule::short(r.resets_at)
                    ));
                    continue;
                }
                if five_hour_spent(&r) == Some(true) {
                    reasons.push(format!("{} is at its 5-hour wall", a.name));
                    continue;
                }
                if let Some(waits) = o.waits(p, &a.id) {
                    reasons.push(format!("{} held ({waits})", a.name));
                    continue;
                }
                if five_hour_spent(&r).is_none() {
                    reasons.push(format!("{} has {} weekly left and its 5-hour bucket UNKNOWN", a.name, pct(&r)));
                }
            }
        }
    }
    let Some((target, target_r, target_why, resting_note)) = chosen else {
        let why = if reasons.is_empty() {
            "no other antigravity account configured".into()
        } else {
            reasons.join("; ")
        };
        return fail(why);
    };
    let session = rec["session"].as_str().unwrap_or_default();
    if let Err(why) = check_record(p, &o.homes, &item.home, &o.default_home, rec, session) {
        return fail(why);
    }
    if let Err(why) = check_folders(&o.default_home, rec) {
        return fail(why);
    }
    let rest_suffix = resting_note.map_or_else(String::new, |n| format!("; {n}"));
    let Some(target_r) = target_r else {
        return format!("rehearsal gemini: would move {} from {} to {} (program {binary} found, its sign-in not read yet: {target_why}; record and folder fit{rest_suffix}; no move)",
            item.seat, item.from_name, target.name);
    };
    format!(
        "rehearsal gemini: would move {} from {} to {} (program {} found, sign-in {} answered {} weekly left / 5h {}, record and folder fit{rest_suffix}; no move)",
        item.seat,
        item.from_name,
        target.name,
        binary,
        target.name,
        pct(&target_r),
        format_five_h(&target_r)
    )
}

/// Build the daily Gemini rehearsal lines in legacy `autoswitch.agy_accounts` mode (nothing moved).
pub(super) fn gemini_legacy(
    p: &Pass,
    seats: &[String],
    accts: &[Account],
    records: &[(String, Value)],
) -> Vec<String> {
    let floor = p.num("autoswitch.agy_weekly_floor");
    let reset_s = p.s.number("autoswitch.agy_same_account_reset_s").unwrap_or(60.0);
    let frac = crate::agymeter::AGY_SAME_ACCOUNT_FRACTION;
    let mut lines = Vec::new();
    for seat in seats {
        let Some((_, rec)) = records.iter().find(|(s, _)| s == seat) else {
            continue;
        };
        let cmd = rec["agent_cmd"].as_str().unwrap_or_default();
        let (Some(active), Some(binary)) = (account_of(accts, cmd), binary_of(cmd)) else {
            lines.push(format!(
                "rehearsal gemini: would not move {seat} from ?: agent_cmd names no agy account or binary (no move)"
            ));
            continue;
        };
        let fail = |why: String| {
            format!(
                "rehearsal gemini: would not move {seat} from {}: {why} (no move)",
                active.name
            )
        };
        if let Err(why) = find_program(&binary) {
            lines.push(fail(why));
            continue;
        }
        // Recorded readings only: agy is never started here on a login another agent may be running on.
        let bucket = seat_bucket(&p.s, rec);
        let recorded = |name: &str| cached_reading(p, name, &bucket).map(|(r, _)| r).ok_or_else(|| "no fresh reading on record".to_owned());
        let own = recorded(&active.name);
        let own_r = match own {
            Ok(r) => r,
            Err(why) => {
                lines.push(fail(format!("current account sign-in did not answer ({why})")));
                continue;
            }
        };
        let active_ident = identity_from_reading(&own_r, None);
        let mut chosen: Option<(&Account, Reading)> = None;
        let mut fallback: Option<(&Account, Reading)> = None;
        let mut reasons: Vec<String> = Vec::new();
        for a in accts.iter().filter(|a| a.name != active.name) {
            match recorded(&a.name) {
                Err(why) => reasons.push(format!("{} sign-in did not answer ({why})", a.name)),
                Ok(r) => {
                    let is_same = active_ident
                        .as_ref()
                        .zip(identity_from_reading(&r, None))
                        .is_some_and(|(l, rr)| same_login(l, &rr, reset_s, frac));
                    if is_same {
                        reasons.push(format!("{} holds the same login as {}", a.name, active.name));
                        continue;
                    }
                    if left(&r) <= floor {
                        reasons.push(format!("{} is at its weekly floor ({} left)", a.name, pct(&r)));
                        continue;
                    }
                    if five_hour_spent(&r) == Some(true) {
                        reasons.push(format!("{} is at its 5-hour wall", a.name));
                        continue;
                    }
                    if five_hour_spent(&own_r) != Some(true) && left(&r) <= left(&own_r) {
                        reasons.push(format!("{} has no more room than {} ({} left)", a.name, active.name, pct(&r)));
                        continue;
                    }
                    if five_hour_spent(&r) == Some(false) {
                        if chosen.is_none() {
                            chosen = Some((a, r));
                        }
                    } else if fallback.is_none() {
                        fallback = Some((a, r));
                    }
                }
            }
        }
        let Some((target, target_r)) = chosen.or(fallback) else {
            let why = if reasons.is_empty() {
                "no other agy account configured".into()
            } else {
                reasons.join("; ")
            };
            lines.push(fail(why));
            continue;
        };
        let session = rec["session"].as_str().unwrap_or_default();
        if let Err(why) = check_record(p, accts, active, target, rec, session) {
            lines.push(fail(why));
            continue;
        }
        if let Err(why) = check_folders(target, rec) {
            lines.push(fail(why));
            continue;
        }
        lines.push(format!(
            "rehearsal gemini: would move {seat} from {} to {} (program {} found, sign-in {} answered {} weekly left / 5h {}, record and folder fit; no move)",
            active.name,
            target.name,
            binary,
            target.name,
            pct(&target_r),
            format_five_h(&target_r)
        ));
    }
    lines
}

/// Apply `fleetd_seats::harnessver::newest_release` when `seat.update_on_idle` is enabled (matching `start_release`).
fn resolve_release(p: &Pass, program: String) -> String {
    if p.s.get("seat.update_on_idle").as_bool().unwrap_or(true) {
        if let Some(rel) = fleetd_seats::harnessver::newest_release(&program) {
            return rel.path;
        }
    }
    program
}

/// Resolve the program a start of `rec` would exec: `claude_exe` -> `agent_cmd` -> `seats.claude_exe` (for Claude harnesses)
/// -> `default_bin`, with launch-time `newest_release` resolution when `seat.update_on_idle` is on.
fn program_of_record(p: &Pass, rec: &Value, default_bin: &str) -> String {
    let raw = if let Some(exe) = rec["claude_exe"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        exe.to_owned()
    } else {
        let cmd = rec["agent_cmd"].as_str().unwrap_or_default().trim();
        if !cmd.is_empty() {
            let mut toks = cmd.split_whitespace().peekable();
            if toks.peek().is_some_and(|t| *t == "env" || t.ends_with("/env")) {
                toks.next();
            }
            toks.find(|tok| !(tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('.')))
                .map_or_else(|| default_bin.to_owned(), str::to_owned)
        } else {
            let is_claude_harness = matches!(
                rec["harness"].as_str(),
                Some("claude" | "claude-native" | "claude-proxy")
            );
            if is_claude_harness {
                let cfg = p.s.text("seats.claude_exe");
                if !cfg.trim().is_empty() {
                    cfg
                } else {
                    default_bin.to_owned()
                }
            } else {
                default_bin.to_owned()
            }
        }
    };
    resolve_release(p, raw)
}

fn format_pct_used(v: Option<f64>) -> String {
    v.map_or_else(|| "UNKNOWN".into(), |p| format!("{p:.0}%"))
}

fn running_seats(p: &Pass) -> BTreeSet<String> {
    p.pass_census()
        .unwrap_or_default()
        .into_iter()
        .filter(|pr| !pr.child && !pr.headless)
        .filter_map(|pr| pr.seat.map(|s| s.to_lowercase()))
        .collect()
}

fn is_desired_down(rec: &Value) -> bool {
    rec.get("desired_down").is_some_and(|d| d.as_bool().unwrap_or(!d.is_null()))
}

fn worktree_ok(rec: &Value) -> bool {
    rec["worktree"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none_or(|wt| Path::new(wt).is_dir())
}

/// Pick one representative Claude seat from the pass's register, preferring a running seat on the fleet alias/home.
fn pick_claude_seat(records: &[(String, Value)], alias: &Path, now_on: &Path, running: &BTreeSet<String>) -> (String, Value) {
    let alias_real = real(alias);
    let now_real = real(now_on);
    let mut cands = Vec::new();
    for (seat, rec) in records {
        let is_claude = rec["family"].as_str() == Some("claude")
            || rec["harness"].as_str() == Some("claude-native");
        if !is_claude {
            continue;
        }
        let cfg = rec["config_home"].as_str().unwrap_or_default();
        let matches_home = !cfg.is_empty() && {
            let p = Path::new(cfg);
            p == alias || p == now_on || {
                let r = real(p);
                r.is_some() && (r == alias_real || r == now_real)
            }
        };
        let is_running = running.contains(&seat.to_lowercase());
        let is_down = is_desired_down(rec);
        // Never hide a missing worktree on a running seat; among asleep seats, prefer intact worktrees over removed ones.
        let dead_wt = !is_running && !worktree_ok(rec);
        cands.push(((is_down, !matches_home, !is_running, dead_wt, seat.as_str()), rec));
    }
    cands.sort_by_key(|(k, _)| *k);
    cands
        .into_iter()
        .next()
        .map_or_else(|| ("fleet-claude-home".to_owned(), Value::Null), |((_, _, _, _, s), r)| (s.to_owned(), r.clone()))
}

/// Build the daily Claude rehearsal line reusing the pass's own readings (zero extra calls, nothing moved).
pub(super) fn claude(
    p: &mut Pass,
    alias: &Path,
    now_on: &Path,
    account: &str,
    reading: Option<&Reading>,
    err: Option<&str>,
    accounts: Result<&[HostAccount], &String>,
) -> Vec<String> {
    let running = running_seats(p);
    let (seat, rec) = match p.pass_records() {
        Ok(recs) => pick_claude_seat(&recs, alias, now_on, &running),
        Err(why) => {
            return vec![format!(
                "rehearsal claude: would not move fleet-claude-home from {account}: record does not read ({why}) (no move)"
            )];
        }
    };
    let fail = |why: String| {
        format!("rehearsal claude: would not move {seat} from {account}: {why} (no move)")
    };
    let binary = program_of_record(p, &rec, "claude");
    if let Err(why) = find_program(&binary) {
        return vec![fail(why)];
    }
    if reading.is_none() {
        return vec![fail(format!(
            "current account sign-in did not answer ({})",
            err.unwrap_or("no reading")
        ))];
    }
    let accounts = match accounts {
        Ok(a) => a,
        Err(e) => return vec![fail(format!("pane host did not answer ({e})"))],
    };
    // The switch's own judging, in a dry pass's terms: it remembers nothing and asks no model for a proof.
    let was = std::mem::replace(&mut p.dry, true);
    let found = p.candidates(accounts, account, None);
    let blind = p.rule.blind;
    let (target_idx, rows, _) = p.pick_plan(found, false, blind);
    p.dry = was;
    let Some(idx) = target_idx else {
        let mut reasons = Vec::new();
        for r in &rows {
            if r.why.as_deref() == Some(RETIRING) {
                continue;
            }
            if let Some(w) = r.why.as_deref().filter(|s| !s.is_empty()) {
                reasons.push(format!("{} ({w})", r.email));
            } else if r.unlive {
                reasons.push(format!("{} (no live reading)", r.email));
            } else {
                let (ok, why) = p.rule.verdict(r, false);
                if !ok {
                    reasons.push(format!("{} ({})", r.email, why.as_deref().unwrap_or("ineligible")));
                }
            }
        }
        let why = if reasons.is_empty() {
            "no other Claude account configured".into()
        } else {
            reasons.join("; ")
        };
        return vec![fail(why)];
    };
    let target = &rows[idx];
    if let Some(err) = rec.get("error") {
        return vec![fail(format!("record does not read ({err})"))];
    }
    if alias.parent().is_none_or(|d| !d.is_dir()) {
        return vec![fail(format!("alias folder {} missing", alias.display()))];
    }
    if !Path::new(&target.home).is_dir() {
        return vec![fail(format!("folder {} missing", target.home))];
    }
    if let Some(wt) = rec["worktree"].as_str().filter(|s| !s.trim().is_empty()) {
        if !Path::new(wt).is_dir() {
            return vec![fail(format!("worktree folder {wt} missing"))];
        }
    }
    let wk = format_pct_used(target.w.as_ref().and_then(|r| r.percent));
    let five = format_pct_used(target.w.as_ref().and_then(|r| r.session_percent));
    let signin = if target.basis.as_deref() == Some(rule::MEASURED) {
        format!("sign-in {} answered {wk} weekly / {five} 5h", target.email)
    } else {
        let basis = target.basis.as_deref().unwrap_or("remembered");
        format!("sign-in {} {basis} ({wk} weekly / {five} 5h)", target.email)
    };
    vec![format!(
        "rehearsal claude: would move {seat} from {account} to {} (program {binary} found, {signin}, record and folder fit; no move)",
        target.email
    )]
}

struct CodexRow {
    label: String,
    file: String,
    state: String,
    status: String,
    allowed: bool,
    pct: Option<f64>,
    win_label: String,
    reset_at: Option<f64>,
    reached_type: String,
    excluded: bool,
}

fn pick_codex_seat(records: &[(String, Value)], paces: &[MainPace], running: &BTreeSet<String>) -> (String, Value) {
    let mut pace_seats: Vec<&str> = paces.iter().flat_map(|mp| mp.seats.iter().map(String::as_str)).collect();
    pace_seats.sort_unstable();
    pace_seats.dedup();
    for s in &pace_seats {
        if let Some((name, rec)) = records.iter().find(|(n, r)| n == s && !is_desired_down(r)) {
            return (name.clone(), rec.clone());
        }
    }
    let mut codex_recs: Vec<_> = records
        .iter()
        .filter(|(_, r)| r["family"].as_str() == Some("codex") || r["harness"].as_str() == Some("codex"))
        .map(|(s, r)| {
            let is_running = running.contains(&s.to_lowercase());
            let is_down = is_desired_down(r);
            let dead_wt = !is_running && !worktree_ok(r);
            ((is_down, !is_running, dead_wt, s.as_str()), r)
        })
        .collect();
    codex_recs.sort_by_key(|(k, _)| *k);
    if let Some(((_, _, _, s), r)) = codex_recs.into_iter().next() {
        return (s.to_owned(), r.clone());
    }
    if let Some(s) = pace_seats.into_iter().next() {
        return (s.to_owned(), Value::Null);
    }
    ("codex-pool".to_owned(), Value::Null)
}

/// The codex pool's budget record while it is a reading: measured, and no older than the codex gate takes.
fn codex_budget(p: &Pass) -> Result<Value, String> {
    let path = p.root.join(".state").join(crate::codexbudget::BUDGET_NAME);
    let doc = super::read_json(&path, p.bytes("autoswitch.state_max_bytes")).map_err(|why| format!("codex pool budget did not read ({why})"))?;
    let census = doc["census"].as_str().unwrap_or("unknown");
    if census != "measured" {
        return Err(format!("codex pool budget census is {census}"));
    }
    let ts = doc["ts"].as_f64().filter(|t| t.is_finite()).ok_or("codex pool budget names no ts")?;
    let max_age = crate::codexbudget::CODEX_GATE_MAX_AGE_S;
    if p.now - ts > max_age {
        return Err(format!("codex pool budget is stale ({:.0}s old, max {max_age:.0}s)", p.now - ts));
    }
    Ok(doc)
}

/// Note whether the codex pool reads this pass. A judged pool is no reading: `modes` judges one it could not read as well.
/// Without a working codex seat there is nothing to be blind for.
pub(super) fn note_codex(p: &mut Pass, paces: &[MainPace]) {
    let seated = if paces.is_empty() {
        p.pass_records().is_ok_and(|recs| recs.iter().any(|(s, r)| {
            (r["family"] == "codex" || r["harness"] == "codex")
                && !is_desired_down(r)
                && !super::resting(&p.root, s, p.now)
        }))
    } else {
        paces.iter().any(|mp| !mp.seats.is_empty() || !mp.unknown.is_empty())
    };
    match codex_budget(p) {
        Ok(_) => note_reading(p, "codex", Ok(())),
        Err(why) if seated => note_reading(p, "codex", Err(&why)),
        Err(_) => {}
    }
}

/// Build the daily Codex rehearsal line from `.state/codex-pool-budget.json` and the pass's register (zero extra calls, nothing moved).
pub(super) fn codex(p: &Pass, paces: &[MainPace]) -> Vec<String> {
    let running = running_seats(p);
    let (seat, rec) = match p.pass_records() {
        Ok(recs) => pick_codex_seat(&recs, paces, &running),
        Err(why) => {
            return vec![format!(
                "rehearsal codex: would not move codex-pool from ?: record does not read ({why}) (no move)"
            )];
        }
    };
    let doc = match codex_budget(p) {
        Ok(d) => d,
        Err(why) => return vec![format!("rehearsal codex: would not move {seat} from ?: {why} (no move)")],
    };
    let rows: Vec<CodexRow> = doc["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let file = r["file"].as_str().unwrap_or_default().to_owned();
            let label = r["email"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| (!file.is_empty()).then_some(file.as_str()))
                .or_else(|| r["account_id"].as_str().filter(|s| !s.is_empty()))
                .unwrap_or("?")
                .to_owned();
            let excluded = p.rule.excluded(&label) || (!file.is_empty() && p.rule.excluded(&file));
            let binding = &r["binding"];
            CodexRow {
                label,
                file,
                state: r["state"].as_str().unwrap_or("unknown").to_owned(),
                status: r["status"].as_str().unwrap_or("unknown").to_owned(),
                allowed: r["allowed"].as_bool().unwrap_or(false),
                pct: r["longest_pct"].as_f64().or_else(|| binding["used_percent"].as_f64()),
                win_label: binding["label"].as_str().unwrap_or("7d").to_owned(),
                reset_at: binding["reset_at"].as_f64(),
                reached_type: r["reached_type"].as_str().unwrap_or_default().to_owned(),
                excluded,
            }
        })
        .collect();
    if rows.is_empty() {
        return vec![format!(
            "rehearsal codex: would not move {seat} from ?: no codex account readings in {} (no move)",
            crate::codexbudget::BUDGET_NAME
        )];
    }

    // Current active account A: highest-used non-excluded allowed account, else the first measured row.
    let active_idx = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.excluded && r.state == "ok" && r.status == "allowed" && r.allowed)
        .max_by(|(_, a), (_, b)| {
            a.pct
                .unwrap_or(-1.0)
                .total_cmp(&b.pct.unwrap_or(-1.0))
                .then_with(|| b.label.cmp(&a.label))
        })
        .map(|(i, _)| i)
        .unwrap_or(0);
    let active = &rows[active_idx];
    let fail = |why: String| {
        format!(
            "rehearsal codex: would not move {seat} from {}: {why} (no move)",
            active.label
        )
    };

    let default_bin = if rec["harness"].as_str() == Some("claude-proxy") { "claude" } else { "codex" };
    let binary = program_of_record(p, &rec, default_bin);
    if let Err(why) = find_program(&binary) {
        return vec![fail(why)];
    }

    let mut eligible: Vec<&CodexRow> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if i == active_idx || r.label.eq_ignore_ascii_case(&active.label) {
            continue;
        }
        if !r.file.is_empty() && r.file == active.file {
            continue;
        }
        if r.excluded {
            reasons.push(format!("{} excluded (switchrule.excluded_homes)", r.label));
            continue;
        }
        if r.state != "ok" || r.status != "allowed" || !r.allowed {
            let detail = if !r.reached_type.is_empty() {
                format!("{}/{}, {}", r.state, r.status, r.reached_type)
            } else {
                format!("{}/{}", r.state, r.status)
            };
            reasons.push(format!("{} ({detail})", r.label));
            continue;
        }
        let Some(pct) = r.pct else {
            reasons.push(format!("{} sign-in reading missing usage percent", r.label));
            continue;
        };
        if pct >= p.rule.week_wall {
            reasons.push(format!("{} at wall ({pct:.0}%)", r.label));
            continue;
        }
        eligible.push(r);
    }
    eligible.sort_by(|a, b| {
        let ra = a.reset_at.unwrap_or(f64::INFINITY);
        let rb = b.reset_at.unwrap_or(f64::INFINITY);
        ra.total_cmp(&rb)
            .then_with(|| a.pct.unwrap_or(100.0).total_cmp(&b.pct.unwrap_or(100.0)))
            .then_with(|| a.label.cmp(&b.label))
    });
    let Some(target) = eligible.first().copied() else {
        let why = if reasons.is_empty() {
            "no other codex account configured".into()
        } else {
            format!("no other codex account has room ({})", reasons.join("; "))
        };
        return vec![fail(why)];
    };

    if let Some(err) = rec.get("error") {
        return vec![fail(format!("record does not read ({err})"))];
    }
    if let Some(wt) = rec["worktree"].as_str().filter(|s| !s.trim().is_empty()) {
        if !Path::new(wt).is_dir() {
            return vec![fail(format!("worktree folder {wt} missing"))];
        }
    }
    if let Some(cfg) = rec["config_home"].as_str().filter(|s| !s.trim().is_empty()) {
        if !Path::new(cfg).is_dir() {
            return vec![fail(format!("config folder {cfg} missing"))];
        }
    }
    let auth_dir = p.s.path(&p.root, "planner.seats_dir").join("codex/auth");
    if !auth_dir.is_dir() {
        return vec![fail(format!("codex auth folder {} missing", auth_dir.display()))];
    }
    if !target.file.is_empty() && !auth_dir.join(&target.file).is_file() {
        return vec![fail(format!("auth file {} missing", auth_dir.join(&target.file).display()))];
    }
    vec![format!(
        "rehearsal codex: would move {seat} from {} to {} (program {binary} found, sign-in {} answered {:.0}% {}, record and folder fit; no move)",
        active.label,
        target.label,
        target.label,
        target.pct.unwrap_or_default(),
        target.win_label
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type SaidRow = (Option<String>, String, Option<String>);

    #[derive(Default)]
    struct SaySeams {
        said: Mutex<Vec<SaidRow>>,
        ran: Mutex<Vec<String>>,
    }

    impl super::super::Seams for SaySeams {
        fn say(&self, _: &str, text: &str, dm: Option<&str>, key: Option<&str>) -> Result<(), String> {
            self.said.lock().unwrap().push((dm.map(str::to_owned), text.to_owned(), key.map(str::to_owned)));
            Ok(())
        }
        fn exec(&self, argv: &[String], _: &[(String, String)], _: &Path, _: f64) -> Result<String, String> {
            self.ran.lock().unwrap().push(argv.join(" "));
            Err("no answer".into())
        }
    }

    // danger: login: agy started on a home another agent runs in is a second refresher of its login
    #[test]
    fn a_legacy_gemini_rehearsal_starts_no_agy_on_any_login() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("g5-rehearse-legacy-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let bin = dir.join("agy");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let seams = SaySeams::default();
        let p = Pass::new(&dir, crate::settings::Settings::empty(), &seams, 1_800_000_000.0, true);
        let accts = super::super::agy::accounts(&["one=HOME=/tmp/one".to_owned(), "two=HOME=/tmp/two".to_owned()]);
        let rec = json!({"agent_cmd": format!("HOME=/tmp/one {}", bin.display())});
        let lines = gemini_legacy(&p, &["neon".to_owned()], &accts, &[("neon".to_owned(), rec)]);
        assert!(lines.len() == 1 && lines[0].contains("no fresh reading on record"), "{lines:?}");
        assert!(seams.ran.lock().unwrap().is_empty(), "{:?}", seams.ran.lock().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: stuck: the one shared 1h blind alarm must cover claude, codex, and gemini uniformly and re-arm after recovery
    #[test]
    fn shared_blind_alarm_covers_all_three_switches_once_per_stretch_and_rearms() {
        let dir = std::env::temp_dir().join(format!("g5-blind-all3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let seams = SaySeams::default();
        let s = crate::settings::Settings::from_doc(json!({"seats.integrator_seat": "lead"}).as_object().unwrap().clone());
        let t0 = 1_800_000_000.0;

        let mut p = Pass::new(&dir, s.clone(), &seams, t0, false);
        for sw in ["claude", "codex", "gemini"] {
            note_reading(&mut p, sw, Err("meter unreachable"));
        }
        assert!(check_blind(&mut p).is_empty(), "t=0 must not alarm");
        p.flush(&mut Vec::new());

        // A switch no pass asked again (its agent left) is not blind.
        let mut idle = Pass::new(&dir, s.clone(), &seams, t0 + 3600.0, false);
        assert!(check_blind(&mut idle).is_empty(), "no read failed this pass, so nothing is blind");
        // Nor is one whose first read after a long stop of the front fails.
        let mut back = Pass::new(&dir, s.clone(), &seams, t0 + 9000.0, false);
        note_reading(&mut back, "claude", Err("just started"));
        assert!(check_blind(&mut back).is_empty(), "a start is not an hour blind");

        let mut p2 = Pass::new(&dir, s.clone(), &seams, t0 + 3600.0, false);
        for sw in ["claude", "codex", "gemini"] {
            note_reading(&mut p2, sw, Err("meter unreachable"));
        }
        let fired = check_blind(&mut p2);
        assert_eq!(fired.len(), 3, "all 3 switches must alarm once at 1h: {fired:?}");
        p2.flush(&mut Vec::new());
        {
            let said = seams.said.lock().unwrap();
            assert_eq!(said.len(), 3);
            for sw in ["claude", "codex", "gemini"] {
                assert!(
                    said.iter().any(|(dm, txt, _)| dm.as_deref() == Some("lead") && txt.contains(sw)),
                    "missing blind DM for {sw}: {said:?}"
                );
            }
        }

        // Repeat pass while still blind does not re-alarm.
        let mut p3 = Pass::new(&dir, s.clone(), &seams, t0 + 4200.0, false);
        note_reading(&mut p3, "codex", Err("meter unreachable"));
        assert!(check_blind(&mut p3).is_empty());
        assert_eq!(seams.said.lock().unwrap().len(), 3);

        // Recovery clears the latch so a subsequent 1h blind stretch alarms again once.
        note_reading(&mut p3, "claude", Ok(()));
        p3.flush(&mut Vec::new());
        let mut p4 = Pass::new(&dir, s.clone(), &seams, t0 + 5000.0, false);
        note_reading(&mut p4, "claude", Err("second outage"));
        assert!(check_blind(&mut p4).is_empty());
        p4.flush(&mut Vec::new());
        let mut p5 = Pass::new(&dir, s, &seams, t0 + 8600.0, false);
        note_reading(&mut p5, "claude", Err("second outage"));
        let again = check_blind(&mut p5);
        assert_eq!(again.len(), 1, "recovered switch must re-arm and alarm once on next 1h blind: {again:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
