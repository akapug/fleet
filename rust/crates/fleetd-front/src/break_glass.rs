
use fleetd_release::follow::{BreakGlassLedgerEntry, BreakGlassPhase, BreakGlassRequest};
use fleetd_release::release_follower::{self as follower, Host, RealHost, ReleaseFollowerSettings};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

/// How many commits the page offers, the newest first.
const SHOWN: usize = 12;

/// `read`: what is live, what may be pressed and how the last press ended. `press`: record `sha` and `reason` as `owner`.
pub(crate) fn op(global: PathBuf, owner: String) -> fleetd_console::LocalOp {
    Arc::new(move |op: &str, request: Map<String, Value>| {
        let now = fleetd_release::now_epoch_secs().ok_or("the clock did not read")?;
        let s = crate::tick::follower_settings(&global, now);
        let mut host = RealHost { timeout_s: 10, lag_page: &|_, _, _| Err("a press pages nobody".to_owned()) };
        let (live, newer) = newer(&s, &mut host)?;
        let open = follower::open_intent(&s, now)?;
        if op == "read" {
            return Ok(json!({"live": live, "commits": newer.iter().take(SHOWN).collect::<Vec<_>>(), "last": last(&s, open)?, "off": !s.enabled, "check_min": s.canary_s.div_ceil(60)}));
        }
        let word = |k: &str| request.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let (sha, reason) = (word("sha"), word("reason"));
        if op != "press" || reason.is_empty() { return Err("say in one line why".to_owned()); }
        if !s.enabled { return Err("automatic releases are switched off (release.follow.enabled), so nothing would pick it up".to_owned()); }
        if !newer.iter().any(|c| c["sha"] == sha.as_str()) { return Err("that commit is live already, was tried and taken back, or is not on main".to_owned()); }
        if open.is_some_and(|i| i.sha == sha) { return Ok(json!({"said": format!("{} was asked for already and is on its way. Nothing was added.", &sha[..12])})); }
        let row = follower::record_break_glass(&s, &BreakGlassRequest { sha, actor: owner.clone(), reason, ttl_secs: None }, now)?;
        // The follower's own unit, started now; where it does not start, or runs already, its timer has it within a tick.
        let tick = follower::TICK_S / 60;
        let start = ["systemctl", "--user", "start", "--no-block", &format!("{}.service", follower::UNIT_BASE)].map(str::to_owned);
        let when = if host.run(&start, &s.estate_root).0 == 0 { "now".to_owned() } else { format!("within {tick} minutes") };
        Ok(json!({"said": format!("{} goes next. Fleet starts on it {when}, or within {tick} minutes of the end of a release it is already making. It is built, put live and checked for {} minutes, and taken back if the check fails. How it ended will stand here.", &row.sha[..12], s.canary_s.div_ceil(60))}))
    })
}

/// The live release, and main's commits ahead of it that the follower would deploy, newest first: on main's first-parent
/// line, carrying the live one, and never tried and taken back (release_follower's `urgency` and `carries_live`).
fn newer(s: &ReleaseFollowerSettings, host: &mut dyn Host) -> Result<(String, Vec<Value>), String> {
    let live = follower::front_live_sha(s)?;
    let (repo, range) = (s.repo.display().to_string(), format!("{live}..origin/main"));
    let mut git = |words: &[&str]| {
        let argv: Vec<String> = ["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &repo].iter().chain(words).map(|w| (*w).to_owned()).collect();
        match host.run(&argv, &s.repo) { (0, said) => Ok(said), (_, said) => Err(format!("main did not read: {}", said.lines().next().unwrap_or("git gave no answer"))) }
    };
    let carries = git(&["rev-list", "--ancestry-path", &range])?;
    let carries: std::collections::BTreeSet<&str> = carries.lines().collect();
    let state = match fleetd_infra::fs::read_regular(&s.estate_root.join("follow-state.json")) {
        Ok(raw) => serde_json::from_slice::<Value>(&raw).map_err(|e| format!("what was tried before did not read: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(format!("what was tried before did not read: {e}")),
    };
    let tried = |sha: &str| state["tried"].as_array().is_some_and(|t| t.iter().any(|v| v == sha));
    let log = git(&["log", "--first-parent", "--format=%H%x09%ct%x09%s", &range])?;
    let rows = log.lines().filter_map(|l| {
        let mut parts = l.splitn(3, '\t');
        let (sha, at, what) = (parts.next()?, parts.next()?.parse::<u64>().ok()?, parts.next()?);
        (carries.contains(sha) && !tried(sha)).then(|| json!({"sha": sha, "at": at, "what": what}))
    }).collect();
    Ok((live, rows))
}

/// The newest press, or null: `waiting` while the follower owes it, else how its row ended.
fn last(s: &ReleaseFollowerSettings, open: Option<BreakGlassLedgerEntry>) -> Result<Value, String> {
    let (row, state) = if let Some(row) = open { (row, "waiting") } else {
        let raw = match fleetd_infra::fs::read_regular(&follower::breakglass_ledger(s)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
            Err(e) => return Err(format!("the last press did not read: {e}")),
        };
        let Some(row) = raw.split(|b| *b == b'\n').rev().find_map(|l| serde_json::from_slice::<BreakGlassLedgerEntry>(l).ok()) else { return Ok(Value::Null) };
        let state = match (&row.phase, row.succeeded) { (BreakGlassPhase::Outcome, Some(true)) => "live", (BreakGlassPhase::Outcome, _) => "failed", _ => "ran out" };
        (row, state)
    };
    Ok(json!({"sha": row.sha, "by": row.actor, "reason": row.reason, "at": row.ts, "state": state, "detail": row.detail}))
}
