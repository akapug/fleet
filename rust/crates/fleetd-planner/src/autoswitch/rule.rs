//! The account switch's rule, pure: the wall, a candidate's verdict, the reset order and the pick, the held reading's class, the owner-observed stand-in and the takeability proof's evidence, the refusal and limit-dialog words.

use crate::settings::Settings;
use std::collections::BTreeMap;

pub const MEASURED: &str = "measured";
pub const OBSERVED: &str = "owner-observed";
pub const UNMEASURED: &str = "unmeasured";
pub const PENDING: &str = "pending";
const WEEK_S: f64 = 7.0 * 86400.0;

/// One account's quota reading, as the switch ranks it: used percents (0..100), the weekly reset, a lock.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub percent: Option<f64>,
    pub resets_at: Option<f64>,
    pub locked: Option<String>,
    pub session_percent: Option<f64>,
    pub session_resets_at: Option<f64>,
    /// A reset-since reading's next reset, rolled forward from the one it held.
    pub next_reset_at: Option<f64>,
    /// The vendor's own remaining fraction (agy's remaining_fraction), compared as said, never round-tripped through percent.
    pub remaining: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub week_wall: f64,
    pub session_wall: f64,
    pub hard_wall: f64,
    pub week_room: f64,
    pub session_room: f64,
    pub stale_pct: f64,
    pub max_age_s: f64,
    pub reset_assumed: f64,
    pub notice_round_s: f64,
    pub live_only: bool,
    pub blind: bool,
    pub pool_plan: String,
    pub fallback: Vec<String>,
    pub excluded: Vec<String>,
    /// switchrule.last_resort_homes: accounts ranked after every other eligible one, taken only when none of those has room.
    pub last_resort: Vec<String>,
    pub models: Vec<String>,
    pub proof_fresh_s: f64,
}

impl Rule {
    pub fn of(s: &Settings) -> Rule {
        let n = |k: &str| s.number(k).unwrap_or_default();
        Rule {
            week_wall: n("switchrule.week_wall_pct"), session_wall: n("switchrule.session_wall_pct"),
            hard_wall: 100.0, week_room: n("switchrule.week_room_pct"),
            session_room: 70.0, stale_pct: n("switchrule.reading_stale_pct"),
            max_age_s: 86_400.0, reset_assumed: 0.0,
            notice_round_s: 3600.0,
            live_only: s.get("switchrule.require_live_reading").as_bool() != Some(false),
            blind: s.get("switchrule.blind_destination").as_bool() == Some(true),
            pool_plan: s.text("switchrule.pool_plan").to_lowercase(),
            fallback: s.words("switchrule.fallback_order"), excluded: s.words("switchrule.excluded_homes"),
            last_resort: s.words("switchrule.last_resort_homes"),
            models: s.words("switchrule.proof_models").into_iter().map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect(),
            proof_fresh_s: 1800.0,
        }
    }

    /// Why the ACTIVE account is at a wall the switch answers (`threshold` overrides switchrule.week_wall_pct), or None.
    pub fn wall(&self, r: &Reading, threshold: Option<f64>) -> Option<String> {
        let bar = threshold.unwrap_or(self.week_wall);
        if let Some(p) = r.percent.filter(|p| *p >= bar) { return Some(format!("weekly wall: weekly_all {}% >= {}%", g(p), g(bar))); }
        if let Some(why) = &r.locked { return Some(format!("weekly wall: window locked ({why})")); }
        r.session_percent.filter(|p| *p >= self.session_wall)
            .map(|p| format!("5-hour session wall: session {}% >= {}% (resets {})", g(p), g(self.session_wall), short(r.session_resets_at)))
    }

    pub fn hard(&self, r: &Reading) -> Option<String> {
        if let Some(p) = r.percent.filter(|p| *p >= self.hard_wall) { return Some(format!("weekly_all {}%", g(p))); }
        if let Some(why) = &r.locked { return Some(format!("weekly window locked ({why})")); }
        r.session_percent.filter(|p| *p >= self.hard_wall).map(|p| format!("session {}%", g(p)))
    }

    pub fn excluded(&self, email: &str) -> bool { self.excluded.iter().any(|e| e == email) }

    pub fn last_resort(&self, email: &str) -> bool { !email.is_empty() && self.last_resort.iter().any(|e| e.trim().eq_ignore_ascii_case(email)) }

    /// Rows (indices) in pick order: the reset order, every switchrule.last_resort_homes account after all the others.
    pub fn rank(&self, idx: &[usize], rows: &[Row], now: f64) -> Vec<usize> {
        let (first, last): (Vec<usize>, Vec<usize>) = reset_order(idx, rows, now, &self.fallback).into_iter().partition(|&i| !self.last_resort(&rows[i].email));
        first.into_iter().chain(last).collect()
    }

    /// Stamps each eligible last-resort row with what the pick did with it: passed over, or taken because no other account
    /// had room. The words name no account: `why` is opaque evidence (the switch's candidate evidence and the pace record carry
    /// it), so the address passed over for lives only in the switch's own lines and notice.
    pub fn say_last_resort(&self, rows: &mut [Row], target: Option<usize>) {
        let taken = target.is_some_and(|t| self.last_resort(&rows[t].email));
        for (i, r) in rows.iter_mut().enumerate() {
            if !r.ok || !self.last_resort(&r.email) { continue; }
            let said = if Some(i) == target {
                "taken as a last resort (switchrule.last_resort_homes): no other account has room".to_owned()
            } else if taken {
                "a last resort (switchrule.last_resort_homes), passed over for another last resort".to_owned()
            } else {
                "a last resort (switchrule.last_resort_homes), passed over: another account has room".to_owned()
            };
            let kept: Vec<&str> = r.why.as_deref().unwrap_or_default().split("; ").filter(|p| !p.is_empty() && !p.contains("last_resort_homes")).collect();
            r.why = Some(kept.into_iter().chain([said.as_str()]).collect::<Vec<_>>().join("; "));
        }
    }

    pub fn verdict(&self, row: &Row, hard: bool) -> (bool, Option<String>) {
        let w = row.w.clone().unwrap_or_default();
        let stale = row.basis.as_deref() == Some("remembered");
        let no = |why: String| (false, Some(why));
        if !(row.pool && row.switchable) { return no("not a switchable pool account".into()); }
        if row.excluded || self.excluded(&row.email) { return no("project-homed team account (excluded by owner)".into()); }
        if w.locked.is_some() { return no("weekly window locked".into()); }
        if let Some(s) = w.session_percent.filter(|s| *s >= self.session_room) { return no(format!("no 5-hour headroom (session {}%)", g(s))); }
        match w.percent {
            None if hard => (true, None),
            None => no("unmeasured, skipped (weekly_all None)".into()),
            Some(p) if p >= self.week_room => no(format!("no headroom (weekly_all {}%)", g(p))),
            Some(p) if stale && p >= self.stale_pct => no(format!("no headroom: stale reading {}%", g(p))),
            Some(_) => (true, None),
        }
    }

    /// The once a page is kept under: (subject, account, wall kind, weekly window).
    pub fn notice_key(&self, seat: Option<&str>, email: &str, why: &str, reset: Option<f64>) -> String {
        let window = reset.map_or(0, |at| (at / self.notice_round_s.max(1.0)).floor() as i64);
        format!("{}|{}|{}|{window}", seat.unwrap_or("-"), if email.is_empty() { "-" } else { email }, why.split(':').next().unwrap_or_default())
    }
}

/// One candidate account, stamped by the pick.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: String,
    pub email: String,
    pub home: String,
    pub w: Option<Reading>,
    pub basis: Option<String>,
    pub ok: bool,
    pub why: Option<String>,
    pub pool: bool,
    pub switchable: bool,
    pub excluded: bool,
    pub unmeasured: bool,
    pub unlive: bool,
    /// Why this pass read it not live, when a held reading stands in for it.
    pub unread: Option<String>,
    /// A pool profile with evidenced headroom was ruled out before selection by its login.
    pub login_blocks_room: bool,
    pub switch_until: Option<f64>,
    pub reading_until: Option<f64>,
    /// Owner-observed sub-meters (`7d-<model>`: used %) and what the owner's reading says.
    pub subs: BTreeMap<String, f64>,
    pub observed: Option<String>,
    /// The takeability proof: Some(false) never a destination, `proven` live beside measured, `proof` its word.
    pub takeable: Option<bool>,
    pub proven: bool,
    pub proof: Option<String>,
    pub proof_why: Option<String>,
    /// The host's rate-limit `updatedAt` (epoch seconds) for this managed id, used to break ties between ok copies.
    pub reading_at: Option<f64>,
    /// True when the host lists this managed id as active, secondary tie-breaker between ok copies.
    pub host_active: bool,
}

/// The next weekly reset after `now` of a window that reset at `at`, rolled by whole weeks (every account resets on the
/// same weekday and hour).
pub fn next_reset(at: Option<f64>, now: f64) -> Option<f64> {
    at.map(|a| if a <= now { a + WEEK_S * (((now - a) / WEEK_S).floor() + 1.0) } else { a })
}

fn rank_key(row: &Row, now: f64, order: &[String]) -> (u8, f64, usize, f64) {
    let w = row.w.clone().unwrap_or_default();
    let at = [w.resets_at, w.next_reset_at].into_iter().find_map(|v| next_reset(v, now));
    let rank = order.iter().position(|e| *e == row.email).unwrap_or(order.len());
    (u8::from(at.is_none()), at.unwrap_or(0.0), rank, w.percent.unwrap_or(100.0))
}

fn cmp_key(a: &(u8, f64, usize, f64), b: &(u8, f64, usize, f64)) -> std::cmp::Ordering {
    a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)).then(a.3.total_cmp(&b.3))
}

/// Rows (indices) in pick order: known resets soonest first and unknown resets in fallback order, each its own group, the
/// two frontiers merged by fallback rank (known wins a tie). A missing date never mints eligibility nor sinks a fallback.
pub fn reset_order(idx: &[usize], rows: &[Row], now: f64, order: &[String]) -> Vec<usize> {
    let mut ranked: Vec<(usize, (u8, f64, usize, f64))> = idx.iter().map(|&i| (i, rank_key(&rows[i], now, order))).collect();
    ranked.sort_by(|a, b| {
        cmp_key(&a.1, &b.1)
            .then(rows[a.0].email.cmp(&rows[b.0].email))
            .then_with(|| rows[b.0].reading_at.unwrap_or(f64::NEG_INFINITY).total_cmp(&rows[a.0].reading_at.unwrap_or(f64::NEG_INFINITY)))
            .then(rows[b.0].host_active.cmp(&rows[a.0].host_active))
    });
    let (known, unknown): (Vec<_>, Vec<_>) = ranked.into_iter().partition(|r| r.1 .0 == 0);
    let (mut i, mut j, mut out) = (0, 0, Vec::with_capacity(known.len() + unknown.len()));
    while i < known.len() && j < unknown.len() {
        if known[i].1 .2 <= unknown[j].1 .2 { out.push(known[i].0); i += 1; } else { out.push(unknown[j].0); j += 1; }
    }
    out.extend(known[i..].iter().chain(&unknown[j..]).map(|r| r.0));
    out
}

pub fn choose(rule: &Rule, rows: &mut [Row], hard: bool, now: f64) -> Option<usize> {
    for row in rows.iter_mut() {
        let (ok, why) = if row.w.is_none() { (false, row.why.clone()) } else { rule.verdict(row, hard) };
        row.ok = ok && row.takeable != Some(false);
        row.why = if row.takeable == Some(false) && (ok || row.w.is_none()) {
            Some(row.proof_why.clone().unwrap_or_else(|| "cannot take the seats' model".into()))
        } else { why };
    }
    let ok: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].ok).collect();
    let mut eligible = rule.rank(&ok, rows, now);
    let live: Vec<usize> = eligible.iter().copied().filter(|&i| {
        let r = &rows[i];
        r.basis.as_deref() == Some(MEASURED) || r.proven || r.proof.as_deref() == Some(PENDING)
    }).collect();
    if rule.live_only && (!live.is_empty() || !hard) {
        for &i in eligible.iter().filter(|i| !live.contains(i)) {
            let r = &mut rows[i];
            r.ok = false; r.unlive = true;
            r.why = Some(format!("no live reading this pass (basis {}{}), switchrule.require_live_reading", r.basis.as_deref().unwrap_or("none"),
                                 r.unread.as_deref().map(|w| format!(": {w}")).unwrap_or_default()));
        }
        eligible = live;
    }
    if eligible.is_empty() && hard {
        let blind: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].unmeasured && rows[i].takeable != Some(false) && rule.verdict(&rows[i], true).0).collect();
        if let Some(&i) = rule.rank(&blind, rows, now).first() {
            let r = &mut rows[i];
            r.ok = true; r.w = Some(Reading::default());
            r.why = Some("picked UNMEASURED: the active account is at a hard wall, so any untried account beats staying".into());
            eligible = vec![i];
        }
    }
    let target = eligible.first().copied();
    rule.say_last_resort(rows, target);
    target
}

/// Where an ending login goes: among the rows the pick left eligible, in pick order, the first whose own login outlasts
/// `bar`, else the one whose login lasts longest.
pub fn lasting(rule: &Rule, rows: &[Row], now: f64, bar: f64) -> Option<usize> {
    let ok: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].ok).collect();
    let life = |i: usize| rows[i].switch_until.unwrap_or_default();
    let ranked = rule.rank(&ok, rows, now);
    ranked.iter().copied().find(|&i| life(i) > bar).or_else(|| ranked.into_iter().reduce(|best, i| if life(i) > life(best) { i } else { best }))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Held {
    /// Inside its week: the held level, good until reading_max_age_s past it (a spent one at any age).
    Window { percent: f64, resets_at: Option<f64>, at: f64 },
    /// Its week reset since: a fresh week at switchrule.reset_assumed_pct.
    Reset { resets_at: f64 },
    /// The owner's own reading of the account's page (capacity.observed_readings).
    Observed(Observed),
}

/// The newest held reading (percent, resets_at, at) classified, or None when nothing may stand in.
pub fn classify(rule: &Rule, held: Option<(f64, Option<f64>, f64)>, seen: Option<Observed>, now: f64) -> Option<Held> {
    if let Some(o) = seen { return Some(Held::Observed(o)); }
    let (percent, resets_at, at) = held?;
    match resets_at {
        Some(r) if r <= now => Some(Held::Reset { resets_at: r }),
        None if percent < rule.week_room => None,
        Some(_) if now - at > rule.max_age_s && percent < rule.week_room => None,
        _ => Some(Held::Window { percent, resets_at, at }),
    }
}

pub fn held_reading(rule: &Rule, held: &Held, row: &mut Row, now: f64) -> Reading {
    match held {
        Held::Observed(o) => {
            row.basis = Some(OBSERVED.into()); row.observed = Some(o.says.clone()); row.subs = o.subs.clone();
            Reading { percent: Some(o.week_pct), resets_at: Some(o.reset_at), ..Reading::default() }
        }
        Held::Reset { resets_at } => {
            row.basis = Some("reset-since".into());
            Reading { percent: Some(rule.reset_assumed), next_reset_at: next_reset(Some(*resets_at), now), ..Reading::default() }
        }
        Held::Window { percent, resets_at, at } => {
            row.basis = Some("remembered".into()); row.reading_until = Some(at + rule.max_age_s);
            Reading { percent: Some(*percent), resets_at: *resets_at, ..Reading::default() }
        }
    }
}

/// The owner-observed reading that stands in for a blind sensor.
#[derive(Clone, Debug, PartialEq)]
pub struct Observed {
    pub week_pct: f64,
    pub subs: BTreeMap<String, f64>,
    pub at: f64,
    pub reset_at: f64,
    pub says: String,
}

pub use fleetd_seats::rehome::measured_key;

/// The meter list of one observed word: `week=P[,model=P]`, each name non-empty and each percent finite and inside 0..=100.
/// A part that does not read is the word's own failure: the caller's `?` skips that word.
pub(crate) fn meter_pcts(meters: &str) -> Option<BTreeMap<String, f64>> {
    let mut pcts = BTreeMap::new();
    for part in meters.split(',') {
        let (name, value) = part.split_once('=')?;
        let pct: f64 = value.trim().parse().ok().filter(|p: &f64| p.is_finite() && (0.0..=100.0).contains(p))?;
        (!name.trim().is_empty()).then_some(())?;
        pcts.insert(name.trim().to_lowercase(), pct);
    }
    Some(pcts)
}

pub fn observed(words: &[String], email: &str, last_good: Option<f64>, recorded_reset: Option<f64>, now: f64) -> Option<Observed> {
    let key = measured_key(email);
    let want = crate::stated::family_word("claude");
    let mut mine: Vec<(f64, f64, BTreeMap<String, f64>, &String)> = words.iter().filter_map(|word| {
        let (head, stamp) = word.trim().rsplit_once('@')?;
        if stamp.len() != 20 || !stamp.ends_with('Z') {
            return None;
        }
        let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp)?.as_unix_f64();
        let (fam, rest) = head.split_once(':')?;
        let (acct, meters) = rest.rsplit_once(':')?;
        if crate::stated::family_word(fam) != want || acct.trim().is_empty() || (measured_key(acct) != key && acct.trim() != key) {
            return None;
        }
        let mut pcts = meter_pcts(meters)?;
        let week = pcts.remove("week")?;
        Some((at, week, pcts.into_iter().map(|(k, v)| (format!("7d-{k}"), v)).collect(), word))
    }).collect();
    mine.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (at, week_pct, subs, _) = mine.pop()?;
    let reset = next_reset(recorded_reset, at)?;
    if at > now || last_good.is_some_and(|g| g >= at) || reset <= now { return None; }
    let says = format!("{OBSERVED}: read by the owner on the account's own page at {} (capacity.observed_readings)", crate::clock::utc_stamp(at));
    Some(Observed { week_pct, subs, at, reset_at: reset, says })
}

const FAMILIES: [&str; 5] = ["fable", "opus", "sonnet", "haiku", "mythos"];

/// A model id's family (`claude-opus-4-1`, `claude-3-5-sonnet-2024`), or None.
fn family(id: &str) -> Option<&'static str> {
    let low = id.to_lowercase();
    let parts: Vec<&str> = low.strip_prefix("claude-")?.split('-').collect();
    let at = parts.iter().position(|p| FAMILIES.contains(p))?;
    let digits = |s: &[&str]| s.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let shape = (at == 0 && parts.len() > 1) || ((1..=2).contains(&at) && parts.len() <= at + 2);
    (shape && digits(&parts[..at]) && digits(&parts[at + 1..])).then(|| FAMILIES[FAMILIES.iter().position(|f| *f == parts[at]).unwrap_or(0)])
}

pub fn model_evidence(model: &str, served: &[String]) -> Option<bool> {
    let word = model.trim().to_lowercase();
    let want = FAMILIES.iter().find(|f| **f == word).copied().or_else(|| family(&word))?;
    (!served.is_empty()).then(|| served.iter().map(|s| family(s)).collect::<Option<Vec<_>>>().map(|f| f.iter().all(|x| *x == want)))?
}

/// Whether an API error is the account's limit refusal: a 429 (or the harness's rate_limit) naming a refusal word.
pub fn is_refusal(words: &[String], text: &str, error: Option<&str>, status: Option<i64>) -> bool {
    if status != Some(429) && !matches!(error, Some("rate_limit" | "rate_limit_error")) { return false; }
    let low = text.to_lowercase();
    !words.is_empty() && words.iter().any(|w| low.contains(&w.to_lowercase()))
}

/// The harness's limit dialog, by its option 1.
pub const DIALOG_STOP: &str = "Stop and wait for limit to reset";

/// "none" | "on-stop" (the dialog is the screen's last block and its cursor is on option 1) | "elsewhere".
pub fn dialog_state(screen: &str, last_rows: usize) -> &'static str {
    let rows: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    match rows.iter().rposition(|r| r.contains(DIALOG_STOP)) {
        Some(at) if at + last_rows >= rows.len() => {
            let head = rows[at].split("1.").next().unwrap_or_default().trim_end();
            if rows[at].contains(&format!("1. {DIALOG_STOP}")) && (head.ends_with('\u{276f}') || head.ends_with('>')) { "on-stop" } else { "elsewhere" }
        }
        _ => "none",
    }
}

/// The option (1, 2 or 3) the limit dialog's cursor is on, where the dialog is the screen's last block and reads whole.
pub fn dialog_cursor(screen: &str, last_rows: usize) -> Option<usize> {
    let rows: Vec<&str> = screen.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let first = rows.iter().rposition(|r| r.contains(&format!("1. {DIALOG_STOP}"))).filter(|at| at + last_rows >= rows.len())?;
    let mut on = None;
    for (i, row) in rows[first..].iter().enumerate() {
        let Some(text) = row.strip_prefix(['\u{276f}', '>']) else { continue };
        // A second cursor, or one on a row that is no numbered option, proves no option.
        if on.is_some() || !text.trim_start().starts_with(&format!("{}. ", i + 1)) { return None; }
        on = Some(i + 1);
    }
    on
}

/// The one line typed after the dialog: continue, and RESUME (never re-run) each subagent that died on the limit.
pub fn resume_line(agents: &[(String, Option<String>)], account: Option<&str>) -> String {
    let head = format!("[fleet] your account hit its weekly limit and fleet switched the fleet home{}, so requests work again: \
continue your work. ", account.map(|a| format!(" to {a}")).unwrap_or_default());
    if agents.is_empty() {
        return head + "If a subagent died on the limit, RESUME it with SendMessage to its agent id (\"continue: the account \
was switched\"); never start it again.";
    }
    let named: Vec<String> = agents.iter().map(|(a, n)| n.as_ref().map_or(a.clone(), |n| format!("{a} (\"{n}\")"))).collect();
    head + &format!("RESUME each subagent that died on the limit with SendMessage to its agent id (\"continue: the account was \
switched\"), never start it again, so its context and files carry on: {}.", named.join(", "))
}

/// Python's %g for the numbers the lines print.
pub fn g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") }
}

pub fn short(at: Option<f64>) -> String {
    at.map_or("?".into(), |t| {
        let s = crate::clock::utc_stamp(t);
        format!("{} {}Z", &s[..10.min(s.len())], s.get(11..16).unwrap_or_default())
    })
}
