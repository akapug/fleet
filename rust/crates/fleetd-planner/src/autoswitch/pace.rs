
use super::{rule, Pass};
use crate::modes::{MainPace, PacedRest, Verdict};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The state key the pace's lane cuts are recorded under: `{seat: {lanes, until, at, burn, window, pool, why}}`. Its name
/// predates the codex arm; it is kept so a cut standing across an upgrade is still read, bound and lifted.
pub const TRIM_KEY: &str = "agy_pace_trim";

/// The state key the pace's rests are recorded under: `{seat: {until, at, burn, window, window_s, pool, rest,
/// asked}}`, `asked` the asks put to the seat in this rest (named as `TRIM_KEY` is, for the same reason). A row outlives its rest by the burn's window (`paced_rests`), `until` then the moment
/// the seat came back.
pub(super) const REST_KEY: &str = "agy_pace";

/// The most asks one typed line names; the rest it counts.
const ASKS_NAMED: usize = 6;

/// The codex family as its modes row names it.
const CODEX: &str = "codex";

/// What every pace rest's `because` starts with for a family's line word (`agy`, `codex`): how the pass knows a standing
/// rest is its own.
pub fn head(word: &str) -> String {
    format!("{word} pace: ")
}

pub fn codex(p: &mut Pass) -> Vec<String> {
    if !p.s.flag("autoswitch.codex_pace_enabled") {
        return vec!["codex pace: off (autoswitch.codex_pace_enabled)".into()];
    }
    let has_codex_state = p.root.join(".state").join(crate::codexbudget::BUDGET_NAME).exists()
        || p.root.join(".state/codex").exists();
    let modes = match p.pass_switch_modes() {
        Ok(m) => m,
        Err(e) => {
            let mut lines = vec![format!("codex pace UNKNOWN (the modes did not read: {e}): nothing rested or cut")];
            if has_codex_state {
                super::rehearse::note_codex(p, &[]);
                if super::rehearse::should_rehearse(p, "codex") {
                    let rlines = super::rehearse::codex(p, &[]);
                    super::rehearse::record_rehearsal(p, "codex", &rlines);
                    lines.extend(rlines);
                }
            }
            return lines;
        }
    };
    let mut lines = Vec::new();
    let shares = draw_shares(&p.root, p.bytes("autoswitch.state_max_bytes"), CODEX, p.now).unwrap_or_else(|e| {
        lines.push(format!("codex pace: the per-seat draw did not read ({e}): each pool's burn is split evenly over its seats"));
        BTreeMap::new()
    });
    let paces: Vec<MainPace> = modes.values().filter(|m| m.family == CODEX).flat_map(|m| m.paces.iter().cloned())
        .map(|mp| MainPace { shares: shares.clone(), ..mp }).collect();
    if has_codex_state || !paces.is_empty() {
        super::rehearse::note_codex(p, &paces);
    }
    if paces.is_empty() {
        lines.push("codex pace UNKNOWN: no codex pool was judged: nothing rested or cut".into());
    }
    for mp in &paces {
        let mut seats = mp.seats.clone();
        for key in [REST_KEY, TRIM_KEY, super::drain::KEY] {
            let held = p.get(key).as_object().into_iter().flatten().filter(|(_, row)| row["pool"].as_str() == Some(mp.pool.as_str()));
            seats.extend(held.map(|(name, _)| name.clone()));
        }
        seats.sort();
        seats.dedup();
        if seats.is_empty() {
            lines.push(format!("codex pace: no working seat is proven to draw {}", mp.pool));
        }
        for name in &seats {
            lines.extend(seat(p, CODEX, name, mp, None));
        }
    }
    if (!paces.is_empty() || has_codex_state) && super::rehearse::should_rehearse(p, "codex") {
        let rlines = super::rehearse::codex(p, &paces);
        super::rehearse::record_rehearsal(p, "codex", &rlines);
        lines.extend(rlines);
    }
    lines
}

/// Each seat's share of `family`'s draw from the codex budget pass's per-seat record (codexbudget.rs `SEAT_BURN_NAME`:
/// tokens per hour by seat over the record's own window), or why it does not read. A record older than its own window speaks
/// of another window, so it does not read.
fn draw_shares(root: &Path, max: u64, family: &str, now: f64) -> Result<BTreeMap<String, f64>, String> {
    let path = root.join(".state").join(crate::codexbudget::SEAT_BURN_NAME);
    let doc = super::read_json(&path, max).map_err(|e| format!("{}: {e}", path.display()))?;
    let (Some(ts), Some(window)) = (doc["ts"].as_f64(), doc["window_s"].as_f64()) else {
        return Err(format!("{} names no ts or window_s", path.display()));
    };
    if now - ts > window {
        return Err(format!("{} was written {:.0}s ago, past its own {window:.0}s window", path.display(), now - ts));
    }
    let seats = doc["families"][family]["seats"].as_object().ok_or_else(|| format!("{} names no {family} seats", path.display()))?;
    Ok(seats.iter().filter_map(|(name, v)| Some((name.clone(), v.as_f64()?))).collect())
}

/// One main seat judged on `mp`: its pre-wall drain first (super::drain, on the room `own` names, else the pool's), then its
/// pace (`paced`).
pub fn seat(p: &mut Pass, word: &str, seat: &str, mp: &MainPace, own: Option<&super::drain::Own>) -> Vec<String> {
    let window_s = p.num(super::drain::WINDOW_KEY).max(0.0) * 60.0;
    let cause = super::drain::forecast(mp, own, window_s, p.now);
    let mut lines = super::drain::judge(p, word, seat, cause);
    lines.extend(paced(p, word, seat, mp));
    lines
}

/// Whether the standing rest `r` is the one the pace recorded as ending at `until`: its words open with the pace's `head`
/// and its end is that one. A person's rest or a wall's reads neither.
fn is_ours(r: &fleetd_seats::wake::rest::RestRecord, head: &str, until: Option<f64>) -> bool {
    r.because.starts_with(head) && r.until.is_some() && r.until == until
}

/// The seats sharing `mp`'s target through a pace rest (`MainPace::paced`), from the rows this pass and earlier ones
/// recorded, read afresh for each seat judged, so a seat lifted a moment ago counts as back for the next. A row counts while
/// its rest stands and, once the seat is back, until the burn's window shows what it draws. A seat resting by another hand,
/// parked at a wall or gone from the register takes no share; a record that does not read proves none of these and counts.
fn paced_rests(p: &Pass, seat: &str, head: &str, mp: &MainPace) -> BTreeMap<String, PacedRest> {
    if !p.s.flag("pace.main_multi_seat") {
        return BTreeMap::new();
    }
    let mut rows: BTreeMap<String, PacedRest> = p.get(REST_KEY).as_object().into_iter().flatten().filter_map(|(name, row)| {
        let (at, until, burn) = (row["at"].as_f64()?, row["until"].as_f64()?, row["burn"].as_f64()?);
        let counts = row["pool"].as_str() == Some(mp.pool.as_str()) && until + row["window_s"].as_f64()? > p.now;
        counts.then(|| (name.clone(), PacedRest { burn, at, until }))
    }).collect();
    if rows.keys().all(|name| name == seat) {
        return rows;
    }
    let register = p.pass_records().ok();
    let door = fleetd_seats::walldoor::Door::new(&p.root);
    let down = |name: &str| {
        register.as_ref().is_some_and(|recs| !recs.iter().any(|(x, _)| x == name))
            || door.walled_until(name, p.now) == Ok(true)
    };
    rows.retain(|name, row| {
        if name == seat {
            return true;
        }
        if down(name) {
            return false;
        }
        match fleetd_seats::lifecycle::read_rest(&p.root, name) {
            fleetd_seats::lifecycle::RestReading::Read(r) => match r.filter(|r| !fleetd_seats::wake::rest::over(r, p.now)) {
                Some(r) => is_ours(&r, head, Some(row.until)),
                None => {
                    row.until = row.until.min(p.now); // a hand ended it early: it is back
                    true
                }
            },
            fleetd_seats::lifecycle::RestReading::Unreadable(_) => true,
        }
    });
    rows
}

/// What the pace rest `until` leaves `seat` open for, in the words its line ends with: each open ask not put to it in this rest
/// yet goes into its pane now, all in one line, and the row records them. A line that did not go in is tried by the next pass.
fn answers(p: &mut Pass, word: &str, seat: &str, mp: &MainPace, until: Option<f64>) -> String {
    use fleetd_seats::{lifecycle::read_rest, wake::rest::answers_only};
    let ours = |p: &Pass| read_rest(&p.root, seat).standing(p.now).filter(|r| is_ours(r, &head(word), until)).cloned();
    let Some(mut rest) = ours(p) else { return String::new() };
    // The record itself says whether the seat answers: chat routes nothing away from one that does, and keeps its watch armed.
    let whole = crate::modes::LOUD.contains(&mp.mode.as_str());
    if answers_only(&rest) == whole && !p.dry {
        if let Err(e) = p.seams.park(seat, until.unwrap_or(p.now), &rest.because, !whole) {
            return format!("; whether it answers asks was NOT written on its rest ({e})");
        }
        p.invalidate_pass_reads();
        rest = ours(p).unwrap_or(rest);
    }
    if whole {
        return format!("; a whole rest, no ask is put to it while {} reads {}", mp.pool, mp.mode);
    }
    let asks = match p.seams.open_asks(seat) {
        Ok(asks) if asks.is_empty() => return "; it answers asks only, and nobody asks".into(),
        Ok(asks) => asks,
        Err(e) => return format!("; it answers asks only, and whether one waits for it is UNKNOWN ({e})"),
    };
    let mut row = p.get(REST_KEY)[seat].clone();
    let told: Vec<&str> = row["asked"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    // An ask it has read already is said again only to a seat that is not at work: its own watch rang for it.
    let idle = !matches!(p.seams.working(seat), Ok(Some(_)));
    let new: Vec<&super::OpenAsk> = asks.iter().filter(|a| !told.contains(&a.id.as_str()) && (idle || !a.seen)).collect();
    let spent = answers_spend(mp, seat, p.now);
    let said = format!("; it answers asks only, {} open{spent}", asks.len());
    if new.is_empty() {
        return format!("{said}, each read or put to it already");
    }
    let mut named = new.iter().take(ASKS_NAMED).map(|a| format!("{} from {} in #{}", a.id, a.from, a.room)).collect::<Vec<_>>().join("; ");
    if new.len() > ASKS_NAMED {
        named.push_str(&format!("; and {} more", new.len() - ASKS_NAMED));
    }
    if p.dry {
        return format!("{said}: WOULD put to it {named}");
    }
    let line = format!("You are past the pace of {} until {}: ANSWERS ONLY. No builds, no helpers, no work of your own. A last read (READ FIRST) of a small exact change and a plan meeting ARE answers: give them; for a large one name the one part you will read. {} for you: {named}. Read them \
(`fleet chat read --dm`), take them in the order their asker gives, else the most valuable first, answer each briefly, tell its asker at once \
which ones you will not answer today, then end your turn.", mp.pool, rule::short(until), if new.len() == 1 { "1 ask waits".to_owned() } else { format!("{} asks wait", new.len()) });
    match p.seams.put_ask(seat, rest.at, &line) {
        Ok(_) => {
            row["asked"] = json!(asks.iter().filter(|a| idle || !a.seen || told.contains(&a.id.as_str())).map(|a| &a.id).collect::<Vec<_>>());
            p.set_pace(seat, row);
            format!("{said}: put to it {named}")
        }
        Err(why) => format!("{said}: NOT put to it ({why}), tried again next pass: {named}"),
    }
}

/// What a seat that answers only draws of `mp`'s pool, by the per-seat record, and whether the pool runs past its pace all the
/// same: the reading the pace is judged on (the burn over `crate::modes::MAIN_PACE_WINDOW_S`), never a second meter.
fn answers_spend(mp: &MainPace, seat: &str, now: f64) -> String {
    let (Some((window, burn, _)), Some(target)) = (&mp.burn, mp.target(now)) else { return String::new() };
    let whole: f64 = mp.shares.values().sum();
    let own = mp.shares.get(seat).filter(|_| whole > 0.0).map_or_else(String::new, |v| format!(", {:.2}%/h of it this seat's", burn * v / whole));
    let past = if *burn > target { format!(", past the {target:.2}%/h that reaches the refill even so") } else { String::new() };
    format!(" (the pool burns {burn:.2}%/h over {window}{own}{past})")
}

/// One main seat's pace on `mp`, its lines starting `{word} {seat} pace`: a rest this pass wrote is lifted when `lift` says
/// so, a standing cut when `released` does; otherwise the verdict is written (a cut, a rest) or said.
fn paced(p: &mut Pass, word: &str, seat: &str, mp: &MainPace) -> Vec<String> {
    let head = head(word);
    let mp = &MainPace { paced: paced_rests(p, seat, &head, mp), ..mp.clone() };
    let held = p.get(REST_KEY)[seat].clone();
    let standing = match fleetd_seats::lifecycle::read_rest(&p.root, seat) {
        fleetd_seats::lifecycle::RestReading::Read(r) => r.filter(|r| !fleetd_seats::wake::rest::over(r, p.now)),
        fleetd_seats::lifecycle::RestReading::Unreadable(why) => return vec![format!("{word} {seat} pace: its rest record does not read ({why}): nothing rested or lifted")],
    };
    let ours = standing.as_ref().is_some_and(|r| is_ours(r, &head, held["until"].as_f64()));
    if ours {
        let (at, b, w) = (held["at"].as_f64().unwrap_or(p.now), held["burn"].as_f64().unwrap_or_default(), held["window_s"].as_f64().unwrap_or_default());
        let Some(why) = mp.lift(seat, at, b, w, &p.s, p.now) else {
            let said = answers(p, word, seat, mp, held["until"].as_f64());
            return vec![format!("{word} {seat} pace: resting until {}{said} (recorded: {})", rule::short(held["until"].as_f64()), held["rest"].as_str().unwrap_or_default())];
        };
        if p.dry {
            return vec![format!("{word} {seat} pace: {why}: WOULD end its rest")];
        }
        return match p.seams.unrest(seat, &format!("{head}{why}")) {
            Ok(detail) => {
                p.invalidate_pass_reads();
                let mut back = held.clone();
                back["until"] = json!(p.now);
                p.set_pace(seat, back);
                let text = format!("fleet-autoswitch: {seat}'s pace rest ended early: {why} ({detail}).");
                let told = p.notify(word, seat, &text, "lifted");
                vec![format!("{word} {seat} pace: {why}: rest ended ({detail}; {told})")]
            }
            Err(e) => vec![format!("{word} {seat} pace: {why}, but its rest did NOT end ({e}); it ends by itself at {}", rule::short(held["until"].as_f64()))],
        };
    }
    if standing.is_some() {
        return vec![format!("{word} {seat} pace: it rests by another hand; the pace never writes over that rest")];
    }
    if !held.is_null() && held["until"].as_f64().unwrap_or_default() + held["window_s"].as_f64().unwrap_or_default() <= p.now {
        p.set_pace(seat, Value::Null); // back for a whole burn window: its own draw speaks for it
    }
    // The seat's lanes as authorized with no pace cut applied (its own word or share): the burn is judged against that width,
    // never against the cut this pass wrote last, so one burn judged twice cuts to the same count. A seat with no cap is
    // judged at the lanes it runs.
    let authorized = match p.pass_inputs().cap_before_ceilings(seat) {
        Ok(crate::capacity::Limit::Lanes(n)) => i64::try_from(n).ok(),
        Ok(crate::capacity::Limit::Uncapped) => mp.running.get(seat).copied(),
        _ => None,
    };
    let trim = p.get(TRIM_KEY)[seat].clone();
    if trim["until"].as_f64().is_some_and(|u| u > p.now) {
        let (lanes, until) = (trim["lanes"].as_i64().unwrap_or_default(), rule::short(trim["until"].as_f64()));
        // A cut written before the long window was asked ends on the first pass that judges the seat within or trimmed.
        let old = || match (trim["day_judged"] != true).then(|| mp.verdict(seat, &p.s, p.now, authorized)) {
            Some(Verdict::Within(why) | Verdict::Trim { why, .. }) => Some(why),
            _ => None,
        };
        let Some(why) = mp.released(seat, &p.s, p.now).or_else(old) else {
            return vec![format!("{word} {seat} pace: its lanes stand cut to {lanes} until {until} (recorded: {})", trim["why"].as_str().unwrap_or_default())];
        };
        if p.dry {
            return vec![format!("{word} {seat} pace: {why}: WOULD end its lane cut")];
        }
        p.set_trim(seat, Value::Null);
        let told = p.notify(word, seat, &format!("fleet-autoswitch: {seat}'s pace lane cut ended early: {why}."), "trim-lifted");
        return vec![format!("{word} {seat} pace: {why}: lane cut ended ({told})")];
    }
    if !trim.is_null() && !p.dry {
        p.set_trim(seat, Value::Null);
    }
    match mp.verdict(seat, &p.s, p.now, authorized) {
        Verdict::Trim { lanes, why } => {
            let (window, _, w) = mp.burn.clone().unwrap_or_default();
            let b = mp.seat_burn(seat, p.now).unwrap_or_default();
            let (until, n) = (p.now + w, format!("{lanes} lane{}", if lanes == 1 { "" } else { "s" }));
            if p.dry {
                return vec![format!("{word} {seat} pace: {why}: WOULD trim it to {n} until {}", rule::short(Some(until)))];
            }
            p.set_trim(seat, json!({"lanes": lanes, "until": until, "at": p.now, "burn": b, "window": window, "pool": mp.pool, "why": why, "day_judged": true}));
            let told = p.notify(word, seat, &format!("fleet-autoswitch: {why}; it keeps working, trimmed to {n} until {}.", rule::short(Some(until))), "trim");
            vec![format!("{word} {seat} pace: {why}: trimmed to {n} until {} ({told})", rule::short(Some(until)))]
        }
        Verdict::Within(why) => vec![format!("{word} {seat} pace: {why}")],
        Verdict::Unknown(why) => vec![format!("{word} {seat} pace UNKNOWN: {why}: nothing rested")],
        Verdict::Rest { until, why } if p.dry => vec![format!("{word} {seat} pace: {why}: WOULD rest it until {}", rule::short(Some(until)))],
        Verdict::Rest { until, why } => match p.seams.park(seat, until, &format!("{head}{why}"), !crate::modes::LOUD.contains(&mp.mode.as_str())) {
            Ok(detail) => {
                p.invalidate_pass_reads();
                let (window, _, w) = mp.burn.clone().unwrap_or_default();
                let b = mp.seat_burn(seat, p.now).unwrap_or_default();
                p.set_pace(seat, json!({"until": until, "at": p.now, "burn": b, "window": window, "window_s": w, "pool": mp.pool, "rest": detail}));
                let told = p.notify(word, seat, &format!("fleet-autoswitch: {why}."), "rest");
                let said = answers(p, word, seat, mp, Some(until));
                vec![format!("{word} {seat} pace: {why}: rest {detail} ({told}){said}")]
            }
            Err(e) => vec![format!("{word} {seat} pace: {why}: rest REFUSED ({e}); nothing recorded")],
        },
    }
}

impl Pass<'_> {
    fn set_trim(&mut self, seat: &str, entry: Value) {
        self.set_entry(TRIM_KEY, seat, entry);
    }

    fn set_pace(&mut self, seat: &str, entry: Value) {
        self.set_entry(REST_KEY, seat, entry);
    }

    pub(super) fn set_entry(&mut self, key: &str, seat: &str, entry: Value) {
        let mut doc = self.get(key).as_object().cloned().unwrap_or_default();
        if entry.is_null() {
            doc.remove(seat);
        } else {
            doc.insert(seat.into(), entry);
        }
        self.set(key, Value::Object(doc));
    }

    /// One keyed row to the seat and one to the lead its project's team names (without a team, each lead by the
    /// register's `role`), as the mode edges tell (crate::modetell): what was told, or why not.
    pub(super) fn notify(&self, word: &str, seat: &str, text: &str, kind: &str) -> String {
        let room = self.s.text("autoswitch.chat_room");
        let project = |r: &Value| r["project"].as_str().filter(|x| !x.is_empty()).map(str::to_owned);
        let led = self.pass_records().and_then(|recs| {
            let Some(mine) = recs.iter().find(|(s, _)| s == seat).and_then(|(_, r)| r.as_object()) else { return Ok(Vec::new()) };
            let mut leads: Vec<String> = match fleetd_seats::duty::team_of_record(&self.root, mine)? {
                Some(team) => team.lead().into_iter().collect(),
                None => {
                    let mine = project(&Value::Object(mine.clone()));
                    recs.iter().filter(|(_, r)| r["role"] == "lead" && mine.is_some() && project(r) == mine).map(|(s, _)| s.clone()).collect()
                }
            };
            leads.retain(|lead| lead != seat);
            Ok(leads)
        });
        let (leads, why) = match led {
            Ok(leads) => (leads, None),
            Err(e) => (Vec::new(), Some(format!("its lead UNKNOWN ({e})"))),
        };
        let key = format!("{word}-pace/{seat}/{kind}@{}", self.now as i64);
        let said: Vec<String> = std::iter::once(seat.to_owned()).chain(leads).map(|to| match self.seams.say(&room, text, Some(&to), Some(&key)) {
            Ok(()) => format!("told {to}"),
            Err(e) => format!("{to} NOT told ({e})"),
        }).collect();
        said.into_iter().chain(why).collect::<Vec<_>>().join(", ")
    }
}
