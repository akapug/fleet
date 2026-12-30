
use super::{carries_live, front_live_sha, git, guard_estate, is_sha, short, FollowState, Host, ReleaseFollowerSettings, TickClock, Urgency};
use std::collections::BTreeSet;
use std::path::PathBuf;

pub fn breakglass_ledger(s: &ReleaseFollowerSettings) -> PathBuf {
    s.estate_root.join(crate::follow::FollowSettings::DEFAULT_BREAK_GLASS_LEDGER_FILENAME)
}

pub fn record_break_glass(s: &ReleaseFollowerSettings, req: &crate::follow::BreakGlassRequest, now: u64) -> Result<crate::follow::BreakGlassLedgerEntry, String> {
    use crate::follow::{BreakGlassLedgerEntry, BreakGlassPhase, FollowSettings};
    guard_estate(&s.estate_root)?;
    if !is_sha(&req.sha) { return Err(format!("break glass names a full lowercase sha, not {:?}", req.sha)); }
    if req.actor.trim().is_empty() || req.reason.trim().is_empty() { return Err("break glass needs --actor and --reason".to_owned()); }
    let ttl = req.ttl_secs.unwrap_or(s.breakglass_ttl_s.max(FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS));
    if !(FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS..=FollowSettings::DEFAULT_BREAK_GLASS_MAX_TTL_SECS).contains(&ttl) {
        return Err(format!("break-glass ttl {ttl} s outside {}..={} s (the least is two ticks of the follower)", FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS, FollowSettings::DEFAULT_BREAK_GLASS_MAX_TTL_SECS));
    }
    let entry = BreakGlassLedgerEntry {
        ts: now, phase: BreakGlassPhase::Intent, sha: req.sha.clone(), actor: req.actor.clone(), reason: req.reason.clone(),
        ttl_secs: ttl, expires_at: now.saturating_add(ttl), succeeded: None, detail: Some("recorded for the release follow channel".to_owned()),
        extra: req.proof_extra(),
    };
    crate::append_jsonl_line(&breakglass_ledger(s), &entry).map_err(|e| format!("break-glass ledger: {e}"))?;
    Ok(entry)
}

/// The open break-glass intents, the newest first: each unexpired at `now`, with no outcome row for its sha written at or
/// after it. All of them: a repeat for a commit that went live meanwhile is open too, and must not hide what still waits.
pub fn open_intents(s: &ReleaseFollowerSettings, now: u64) -> Result<Vec<crate::follow::BreakGlassLedgerEntry>, String> {
    let mut open = unanswered_intents(s)?;
    open.retain(|i| i.expires_at > now);
    Ok(open)
}

/// Every intent no outcome row answers, run out or not, the newest first.
fn unanswered_intents(s: &ReleaseFollowerSettings) -> Result<Vec<crate::follow::BreakGlassLedgerEntry>, String> {
    use crate::follow::{BreakGlassLedgerEntry, BreakGlassPhase};
    let path = breakglass_ledger(s);
    let raw = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("break-glass ledger unread ({}: {e})", path.display())),
    };
    let mut open: Vec<BreakGlassLedgerEntry> = Vec::new();
    for line in raw.split(|b| *b == b'\n') {
        let Ok(row) = serde_json::from_slice::<BreakGlassLedgerEntry>(line) else { continue };
        match row.phase {
            BreakGlassPhase::Intent => open.push(row),
            BreakGlassPhase::Outcome => open.retain(|i| !(i.sha == row.sha && i.ts <= row.ts)),
        }
    }
    open.sort_by_key(|i| std::cmp::Reverse(i.ts));
    Ok(open)
}

/// Close an intent with the outcome row of the tick that deployed it (or failed to).
pub(super) fn close_intent(s: &ReleaseFollowerSettings, intent: &crate::follow::BreakGlassLedgerEntry, now: u64, said: &Result<String, String>) -> Result<(), String> {
    let row = crate::follow::BreakGlassLedgerEntry {
        ts: now, phase: crate::follow::BreakGlassPhase::Outcome, succeeded: Some(said.is_ok()),
        detail: Some(match said { Ok(l) | Err(l) => l.clone() }), ..intent.clone()
    };
    crate::append_jsonl_line(&breakglass_ledger(s), &row).map_err(|e| format!("; break-glass outcome not recorded: {e}"))
}

/// How the outcome of a request that nothing deployed in its time begins.
pub const RAN_OUT: &str = "ran out unread";

/// Every request whose time is over and that no outcome answers gets its outcome row, so that a lost one is on record. Its
/// moment is the one it ran out at, so it answers no request made since; a commit with a request still open is that one's.
/// -> a note for the tick's line.
pub(super) fn answer_run_out(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64) -> String {
    let all = match unanswered_intents(s) { Ok(all) => all, Err(e) => return format!("; {e}") };
    let (open, out): (Vec<_>, Vec<_>) = all.into_iter().partition(|i| i.expires_at > now);
    if out.is_empty() { return String::new(); }
    let (live, mut said, mut seen) = (front_live_sha(s).unwrap_or_default(), String::new(), BTreeSet::new());
    for i in out.iter().filter(|i| !open.iter().any(|o| o.sha == i.sha)) {
        if !seen.insert(i.sha.as_str()) { continue; }
        // A repeat for a commit that went live by itself meanwhile lost nothing.
        let line = if matches!(carries_live(host, &s.repo, &i.sha, &live), Ok(true)) { Ok(format!("its commit is live; the request itself ran out after {} s", i.ttl_secs)) }
            else { Err(format!("{RAN_OUT}: no tick of the release follower deployed it within its {} s", i.ttl_secs)) };
        if line.is_err() { said.push_str(&format!("; the break-glass request for {} {RAN_OUT}", short(&i.sha))); }
        if let Err(e) = close_intent(s, i, i.expires_at, &line) { said.push_str(&e); }
    }
    said
}

/// Whether somebody asked for a commit by name and said it goes now, call or no call.
pub(super) fn asked_now(intents: &[crate::follow::BreakGlassLedgerEntry]) -> bool {
    intents.iter().any(|i| i.extra.get("now").is_some_and(|v| v == true))
}

/// What makes this tick's candidate a cure: an open break-glass intent on main's first-parent line ahead of live. Of several,
/// the one nearest main's tip, which carries the others. An intent for a commit live already carries is on no such line, so it
/// never takes live back. -> (the candidate, its urgency, the intents it deploys, its own first, a note). One git walk, and only
/// when an intent exists; unreadable evidence grants nothing and is said.
#[allow(clippy::type_complexity)]
pub(super) fn urgency(host: &mut dyn Host, s: &ReleaseFollowerSettings, state: &FollowState, live: &str, settled: &str, tip: &str, now: u64)
    -> Result<(String, Option<Urgency>, Vec<crate::follow::BreakGlassLedgerEntry>, String), String> {
    let (open, mut note) = match open_intents(s, now) { Ok(i) => (i, String::new()), Err(e) => (Vec::new(), format!("; {e}")) };
    if open.is_empty() { return Ok((settled.to_owned(), None, Vec::new(), note)); }
    let range = git(host, &s.repo, &["rev-list", "--first-parent", &format!("{live}..{tip}")])?;
    let range: Vec<&str> = range.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // One intent a commit, its newest.
    let asked: Vec<_> = range.iter().filter(|c| !state.tried.contains(**c)).filter_map(|c| open.iter().find(|i| i.sha == *c)).cloned().collect();
    let left: BTreeSet<&str> = open.iter().filter(|i| !asked.iter().any(|a| a.sha == i.sha)).map(|i| short(&i.sha)).collect();
    if !left.is_empty() {
        let left = left.into_iter().collect::<Vec<_>>().join(", ");
        note.push_str(&format!("; the break-glass intent for {left} is not on main's first-parent line ahead of live, or was tried: not deployed"));
    }
    let urgent = asked.first().map(|i| Urgency::BreakGlass { actor: i.actor.clone() });
    Ok((asked.first().map_or(settled, |i| i.sha.as_str()).to_owned(), urgent, asked, note))
}

pub(super) fn newer_intent(host: &mut dyn Host, s: &ReleaseFollowerSettings, sha: &str, clock: &TickClock) -> Result<Option<String>, String> {
    // An unreadable ledger holds nothing: no intent is known, so nothing yields here. Every one is asked, newest first:
    // a pick that carries one of them may still lack another, and that one is what makes it yield.
    for intent in open_intents(s, clock.now()).unwrap_or_default() {
        if intent.ts <= clock.start() || intent.sha == sha { continue; }
        // Only git's 1 means the pick does not carry it. carries_live keeps git's own words for any other nonzero
        // (128: no such commit, history not there), and `?` holds the release there rather than claiming absence.
        if !carries_live(host, &s.repo, &intent.sha, sha)? {
            return Ok(Some(format!("yield: break glass by {} for {} was recorded while this tick built {}, which does not carry it; nothing flipped, and the next tick deploys it", intent.actor, short(&intent.sha), short(sha))));
        }
    }
    Ok(None)
}
