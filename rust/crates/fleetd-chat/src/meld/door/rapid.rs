//! `fleet chat meld rapid` (gen3 parts/rapid.py): a rapid meld inside a meld room, one short line per call, and a wait on fleetd
//! (`chat.rapid_wait`) until the next line from another party arrives, the meld ends, or the hold passes. A rapid row is an
//! ordinary row in its room sealed by its `rapid` field, which rings no seat (deliverable.rs): the parties read it through the
//! wait. It ends when every speaking party's last row is an AGREED on the standing proposal (two parties at least), at any
//! party's SPLIT, when nobody joined inside the join window, when everyone went quiet past the idle bound, or at its time bound.
//!
//! Each rapid meld's one end record (`<global>/.state/rapid-melds.jsonl` and the ambient `rapid-end` fact row) is the meeting timer's
//! to write (stallwake.py `look` over rapid.py `close`); this resident runs no meeting timer yet, so no end record is written, and
//! the parties read the end from the rows (`fold`) as gen3's do before the timer has looked.

use super::*;
use crate::needs_act::Law;
use crate::wait::WakePlane;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

pub const FIELD: &str = "rapid";
const END_KIND: &str = "rapid-end";
/// The harness moves a foreground call to the background at 180 s: one hold never reaches it.
pub const HOLD_CEILING_S: f64 = 168.0;
const LINE_CHARS: &str = "meld.rapid_line_chars";
const BOUND_S: &str = "meld.rapid_bound_s";
const HOLD_S: &str = "meld.rapid_hold_s";
const WAITERS: &str = "meld.rapid_waiters";
const JOIN_S: &str = "meld.rapid_join_s";
const IDLE_S: &str = "meld.rapid_idle_s";
const PERSON: &str = "meld.rapid_person_interrupts";
const ROOMS: &str = "meld.rapid_rooms";
const OPENERS: &str = "meld.rapid_openers";
/// How many of a room's last rows a rapid wait scans for a row that would ring its seat.
const INTERRUPT_ROWS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Open, Join, Outcome, Line }

fn rapid_refused(text: impl std::fmt::Display) -> Refused { refused(format!("fleet chat meld rapid: {text}")) }
fn family_word(c: char) -> bool { c.is_alphanumeric() || matches!(c, '_' | '.' | '-') }
fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|p| p.into_inner()) }
fn hex8(s: &str) -> Option<&str> { s.get(..8).filter(|h| h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) }
fn party_name(seat: &str, label: Option<&str>) -> String { label.map_or_else(|| seat.to_string(), |l| format!("{seat}/{l}")) }

/// `_OPEN`: `OPEN until=(\d{9,11}) join=(\d{9,11}) idle=(\d{1,5}) family=([\w.-]{1,40})(?: \| (.*))?`, whole.
struct Open { until: i64, join: i64, idle: i64, family: String, question: String }

fn digits(s: &str, lo: usize, hi: usize) -> Option<(i64, &str)> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    ((lo..=hi).contains(&n)).then(|| (s[..n].parse().unwrap_or(0), &s[n..]))
}

fn family_run(s: &str) -> Option<(&str, &str)> {
    let n: usize = s.chars().take_while(|c| family_word(*c)).map(char::len_utf8).sum();
    ((1..=40).contains(&s[..n].chars().count())).then(|| (&s[..n], &s[n..]))
}

fn open_of(body: &str) -> Option<Open> {
    let (until, rest) = digits(body.strip_prefix("OPEN until=")?, 9, 11)?;
    let (join, rest) = digits(rest.strip_prefix(" join=")?, 9, 11)?;
    let (idle, rest) = digits(rest.strip_prefix(" idle=")?, 1, 5)?;
    let (family, rest) = family_run(rest.strip_prefix(" family=")?)?;
    let question = if rest.is_empty() { String::new() } else { rest.strip_prefix(" | ")?.to_string() };
    Some(Open { until, join, idle, family: family.to_string(), question })
}

fn join_of(body: &str) -> Option<String> {
    let (family, rest) = family_run(body.strip_prefix("JOIN family=")?)?;
    rest.is_empty().then(|| family.to_string())
}

/// `_OUTCOME`: (AGREED|SPLIT, what).
fn outcome_of(body: &str) -> Option<(&str, &str)> {
    for verb in ["AGREED", "SPLIT"] {
        if let Some(rest) = body.strip_prefix(verb) {
            if rest.is_empty() { return Some((verb, "")); }
            if let Some(what) = rest.strip_prefix(" | ") { return Some((verb, what)); }
        }
    }
    None
}

/// `parse(row)`: (rapid id, kind, body) of a row the door sealed (its `rapid` field names the id its text leads with).
pub fn parse(row: &Row) -> Option<(String, Kind, String)> {
    let id = row.get(FIELD)?.as_str()?;
    let rest = row.get("text").and_then(Value::as_str).unwrap_or("").strip_prefix("[RAPID r:")?;
    let lead = hex8(rest).filter(|h| *h == id)?;
    let after = rest[8..].strip_prefix(']')?;
    let body = after.strip_prefix(' ').unwrap_or(after);
    let kind = if open_of(body).is_some() { Kind::Open } else if join_of(body).is_some() { Kind::Join }
        else if outcome_of(body).is_some() { Kind::Outcome } else { Kind::Line };
    Some((lead.to_string(), kind, body.to_string()))
}

/// `party_of`: the seat, or its labelled child (`display_from`).
pub fn party_of(row: &Row) -> String {
    row.get("display_from").and_then(Value::as_str).filter(|s| !s.is_empty()).map_or_else(|| rows_text(row, "from"), str::to_string)
}

fn seat_of(party: &str) -> &str { party.split('/').next().unwrap_or(party) }

/// `row_at`: fleetd's commit stamp when the row holds one (ns), else its own second-grained `ts`.
pub fn row_at(row: &Row) -> f64 {
    if let Some(at) = row.get("ksig").and_then(|k| k.get("at")).and_then(Value::as_i64).filter(|a| *a > 0) {
        return at as f64 / 1e9;
    }
    row.get("ts").and_then(Value::as_str).and_then(crate::readop::parse_ts_epoch).map_or(0.0, |t| t as f64)
}

/// `%H:%M:%S` of an epoch, UTC.
fn clock(at: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_seconds()[11..19].to_string()).unwrap_or_default()
}

/// One party's count in a rapid meld.
#[derive(Clone, Debug)]
pub struct Party { pub family: String, pub lines: usize, pub last_at: Option<f64> }

/// `fold`: the newest rapid meld in a room.
#[derive(Clone, Debug)]
pub struct Rapid {
    pub id: String, pub opener: String, pub question: String, pub opened_at: f64, pub until: i64, pub join: i64, pub idle: i64,
    pub open_i: usize, pub parties: Vec<(String, Party)>, pub rows: Vec<(usize, String, Kind, String)>,
    pub first_line_at: Option<f64>, pub last_at: f64, pub outcome: Option<String>, pub what: String,
    pub ended_at: Option<f64>, pub end_i: Option<usize>, pub recorded: Option<String>,
    pub gap: Option<(f64, String, String)>, pub proposal: Option<String>,
}

impl Rapid {
    fn party(&mut self, name: &str) -> Option<&mut Party> { self.parties.iter_mut().find(|(p, _)| p == name).map(|(_, v)| v) }

    fn finish(&mut self, word: impl Into<String>, what: Option<String>, at: f64, i: Option<usize>) {
        self.outcome = Some(word.into());
        if let Some(w) = what { self.what = w; }
        self.ended_at = Some(at);
        if i.is_some() { self.end_i = i; }
    }

    /// The outcome time alone gives at `at`: nobody joined inside the join window, everyone quiet past the idle bound, the bound.
    fn due(&self, at: f64) -> Option<(&'static str, f64)> {
        if self.parties.len() < 2 && at >= self.join as f64 { return Some(("nobody-joined", self.join as f64)); }
        if at >= self.last_at + self.idle as f64 { return Some(("went-quiet", self.last_at + self.idle as f64)); }
        (at >= self.until as f64).then_some(("timed-out", self.until as f64))
    }
}

/// `_IS`: the rapid id and outcome an end row records.
fn end_row(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix(&format!(r#"<fact kind="{END_KIND}" about="rapid:"#))?;
    let id = hex8(rest)?;
    let rest = rest[8..].strip_prefix(r#"" is=""#)?;
    let word = ["agreed", "split", "timed-out", "nobody-joined", "went-quiet"].into_iter().find(|w| rest.starts_with(&format!("{w}\"")))?;
    Some((id, word))
}

/// `fold(rows, now, member)`: the newest rapid meld in `rows`, or None. A row counts only from a member of the room; rows after its end
/// are late and shown to nobody.
pub fn fold(rows: &[Row], now: f64, member: &dyn Fn(&str) -> bool) -> Option<Rapid> {
    let (open_i, rid) = rows.iter().enumerate()
        .filter_map(|(i, row)| parse(row).filter(|(_, k, _)| *k == Kind::Open && member(seat_of(&party_of(row)))).map(|(id, _, _)| (i, id)))
        .next_back()?;
    let head = open_of(&parse(&rows[open_i])?.2)?;
    let (opener, opened_at) = (party_of(&rows[open_i]), row_at(&rows[open_i]));
    let mut out = Rapid {
        id: rid.clone(), opener: opener.clone(), question: head.question.clone(), opened_at, until: head.until, join: head.join, idle: head.idle, open_i,
        parties: vec![(opener.clone(), Party { family: head.family.clone(), lines: 0, last_at: Some(opened_at) })],
        rows: Vec::new(), first_line_at: None, last_at: opened_at, outcome: None, what: String::new(),
        ended_at: None, end_i: None, recorded: None, gap: None, proposal: None,
    };
    let mut proposal: Option<(usize, String)> = None;
    let mut last: Vec<(String, (&str, usize))> = vec![(opener.clone(), ("OPEN", open_i))];
    let mut prev: (String, f64) = (opener, opened_at);
    for (i, row) in rows.iter().enumerate().skip(open_i + 1) {
        if rows_text(row, "from") == meeting::WAKE_SENDER {
            if let Some((_, word)) = end_row(row.get("text").and_then(Value::as_str).unwrap_or("")).filter(|(id, _)| *id == rid.as_str()) {
                out.recorded = Some(word.to_string());
                if out.outcome.is_none() { out.finish(word, None, row_at(row), Some(i)); }
                continue;
            }
        }
        let Some((id, kind, body)) = parse(row) else { continue };
        if id != rid || out.end_i.is_some() { continue; }
        let party = party_of(row);
        if !member(seat_of(&party)) { continue; }
        let at = row_at(row);
        if let Some((word, when)) = out.due(at) { out.finish(word, None, when, None); break; }
        if kind == Kind::Join {
            if out.party(&party).is_none() {
                out.parties.push((party.clone(), Party { family: join_of(&body).unwrap_or_default(), lines: 0, last_at: None }));
            }
        } else if out.party(&party).is_none() { continue; }
        out.rows.push((i, party.clone(), kind, body.clone()));
        out.last_at = at;
        let spoken = matches!(kind, Kind::Line | Kind::Outcome);
        if let Some(p) = out.party(&party) {
            p.last_at = Some(at);
            if spoken { p.lines += 1; }
        }
        if spoken {
            out.first_line_at = out.first_line_at.or(Some(at));
            if prev.0 != party && out.gap.as_ref().is_none_or(|g| at - prev.1 > g.0) {
                out.gap = Some((((at - prev.1) * 10.0).round_ties_even() / 10.0, prev.0.clone(), party.clone()));
            }
            prev = (party.clone(), at);
        }
        let mut mark = |party: &str, word: &'static str| match last.iter_mut().find(|(p, _)| p == party) {
            Some(slot) => slot.1 = (word, i),
            None => last.push((party.to_string(), (word, i))),
        };
        match kind {
            Kind::Line => mark(&party, "LINE"),
            Kind::Outcome => {
                let (verb, what) = outcome_of(&body).unwrap_or(("AGREED", ""));
                if verb == "SPLIT" { out.finish("split", Some(what.to_string()), at, Some(i)); continue; }
                if !what.is_empty() { proposal = Some((i, what.to_string())); }
                mark(&party, "AGREED");
                if let Some((p_i, p_what)) = &proposal {
                    if last.len() >= 2 && last.iter().all(|(_, (k, j))| *k == "AGREED" && j >= p_i) {
                        out.finish("agreed", Some(p_what.clone()), at, Some(i));
                    }
                }
            }
            _ => {}
        }
    }
    out.proposal = proposal.map(|(_, w)| w);
    if out.outcome.is_none() {
        if let Some((word, when)) = out.due(now) { out.finish(word, None, when, None); }
    }
    Some(out)
}

/// `_over_line`: the line that says a rapid meld is over, and how the room's normal meld carries on.
pub fn over_line(room: &str, st: &Rapid) -> String {
    let words = match st.outcome.as_deref().unwrap_or("") {
        "agreed" => format!("AGREED | {}", st.what),
        "split" => format!("SPLIT | {}", st.what),
        "timed-out" => "its time bound passed, no outcome".to_string(),
        "nobody-joined" => format!("NOBODY JOINED inside {}s", (st.join as f64 - st.opened_at).trunc() as i64),
        _ => format!("WENT QUIET: no row for {}s", st.idle),
    };
    format!("rapid r:{} over: {words}. The meld in {room} carries on: fleet chat meld say {room} --marker YIELD <text> (a chunk for what this did not settle)", st.id)
}

fn show(row: &Row, party: &str, kind: Kind, body: &str) -> String {
    let stamp = clock(row_at(row));
    match kind {
        Kind::Open => format!("{stamp} {} opened r:{}: {}", safe(party), rows_text(row, FIELD), open_of(body).map(|o| o.question).unwrap_or_default()),
        Kind::Join => format!("{stamp} {} joined", safe(party)),
        _ => format!("{stamp} {}: {body}", safe(party)),
    }
}

/// `members(room, rows)`: who may take part: a standing room's members and guests, a meeting room's convener, its newest seed's
/// invitees and every seat that joined an epoch. Read from the room's own rows, as the meld door reads them.
/// Whether a seat may take part in a room's rapid meld.
type Member = Box<dyn Fn(&str) -> bool>;

/// The per-(room, party) locks `take` holds while it reads and moves one party's cursor.
type Locks = Mutex<BTreeMap<(String, String), Arc<Mutex<()>>>>;

/// Parties waiting per room.
static WAITING: OnceLock<Mutex<BTreeMap<String, usize>>> = OnceLock::new();

/// The rapid meld's locks and waiters.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let mut out = Vec::new();
    if let Some(locks) = RAPID_LOCKS.get() {
        out.push(Reading::new("chat.rapid.locks", "meld/door/rapid.rs:RAPID_LOCKS", "RAPID_LOCKS_MAX").bound(RAPID_LOCKS_MAX).read(locks, |r, l| r.of(l.len(), l)));
    }
    if let Some(waiting) = WAITING.get() {
        out.push(Reading::new("chat.rapid.waiting", "meld/door/rapid.rs:WAITING", "rooms with a waiter").read(waiting, |r, w| r.of(w.len(), w)));
    }
    out
}

fn members(store: &ChatStore, room: &str, rows: &[Row]) -> R<Member> {
    if standing::is_standing_room(room) {
        let carry = read_json_value(&store.chat_dir.join(format!("{}{}", slug(room), standing::CARRY_SUFFIX)));
        let parsed = pair::standing_rows(rows);
        let head = parsed.first().map(|r| standing::tkey(r.id.as_deref(), r.ts.as_deref(), &r.from, &r.text));
        let got = standing::fold(&parsed, carry.as_ref().and_then(Value::as_array).map(Vec::as_slice), head.as_deref());
        let people: Vec<String> = got.members.into_iter().chain(got.guests).collect();
        return Ok(Box::new(move |seat| has(&people, seat)));
    }
    if is_minted(room) || is_pair(room) {
        let held = Room::of(rows.to_vec());
        let (_, convener, seed) = held.seed(None, false);
        let invited: Vec<String> = invited(seed.as_deref().unwrap_or("")).into_iter().chain(convener).collect();
        return Ok(Box::new(move |seat| has(&invited, seat) || held.seat_epoch(seat).is_some()));
    }
    Err(rapid_refused(format!("{room} is not a meld room: a rapid meld runs in a standing room or a meeting room its parties are in")))
}

fn rows_or_refuse(store: &ChatStore, room: &str) -> R<Vec<Row>> {
    let got = read_checked(store, room);
    if got.fault.as_deref() == Some("unreadable") { return Err(rapid_refused(format!("{room} could not be read"))); }
    Ok(got.rows.clone())
}

/// `commit_check(row, room)`: why a commit carrying the `rapid` field may not stand (post.py `_check_row`), or None: the field names the
/// lead's id, a line is as short as the door makes it, and an OPEN carries the policy and the bounds the door would have given it,
/// on the server's clock.
pub fn commit_check(settings: &crate::settings::Settings, owners: &[String], row: &Row, room: &str) -> Option<String> {
    let Some((_, kind, body)) = parse(row) else { return Some("chat.post: a rapid field is the id its row's text leads with".into()) };
    let chars = settings.int(LINE_CHARS);
    if kind == Kind::Line && body.chars().count() as i64 > chars {
        return Some(format!("chat.post: a rapid line is at most {chars} characters"));
    }
    if kind == Kind::Open {
        let Some(head) = open_of(&body) else { return Some("chat.post: a rapid OPEN names its bound, join window, idle end and family".into()) };
        if let Err(why) = room_allowed(settings, room).and_then(|_| may_open(settings, owners, &rows_text(row, "from"))) {
            return Some(why.text);
        }
        let now = crate::readop::now_epoch();
        for (stamp, key, name) in [(head.until, BOUND_S, "time bound"), (head.join, JOIN_S, "join window")] {
            let lim = settings.int(key);
            if stamp > now + lim + 1 { return Some(format!("chat.post: a rapid OPEN's {name} is at most {key} ({lim} s)")); }
        }
        let idle = settings.int(IDLE_S);
        if head.idle > idle { return Some(format!("chat.post: a rapid OPEN's idle end is at most {IDLE_S} ({idle} s)")); }
    }
    None
}

/// `_room_allowed`: does `meld.rapid_rooms` allow a rapid meld here (both, standing or meeting)?
fn room_allowed(settings: &crate::settings::Settings, room: &str) -> R<()> {
    let raw = settings.value(ROOMS);
    let where_ = raw.as_str().filter(|s| !s.is_empty()).unwrap_or("both").trim().to_lowercase();
    if !matches!(where_.as_str(), "both" | "standing" | "meeting") {
        return Err(rapid_refused(format!("meld.rapid_rooms is {}: standing, meeting or both", crate::render::py_repr(&json!(where_)))));
    }
    if where_ == "standing" && !standing::is_standing_room(room) {
        return Err(rapid_refused(format!("{room} is a meeting room, and meld.rapid_rooms is standing: a rapid meld runs in a standing room here")));
    }
    if where_ == "meeting" && standing::is_standing_room(room) {
        return Err(rapid_refused(format!("{room} is a standing room, and meld.rapid_rooms is meeting: a rapid meld runs in a meeting room here")));
    }
    Ok(())
}

/// `_may_open`: may this seat open one? `meld.rapid_openers`: any (the default), owner (a person only) or a list of seats.
fn may_open(settings: &crate::settings::Settings, owners: &[String], seat: &str) -> R<()> {
    let names: Vec<String> = match settings.value(OPENERS) {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().map(crate::render::py_str).collect(),
        _ => Vec::new(),
    }.into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
    if names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case("any")) { return Ok(()); }
    if names.iter().any(|n| n.eq_ignore_ascii_case("owner")) {
        return if owners.iter().any(|o| o.to_lowercase() == seat.to_lowercase()) { Ok(()) }
            else { Err(rapid_refused("meld.rapid_openers is owner: only a person opens a rapid meld here")) };
    }
    if !names.iter().any(|n| seat == n || seat.starts_with(&format!("{n}/"))) {
        return Err(rapid_refused(format!("meld.rapid_openers names {}: {seat} does not open a rapid meld here", names.join(", "))));
    }
    Ok(())
}

/// `_AT` searched: an @ that names something (`(?<![\w.@/-])@[A-Za-z0-9._/-]+`).
fn names_someone(text: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    (0..t.len()).any(|i| {
        t[i] == '@'
            && (i == 0 || !(t[i - 1].is_alphanumeric() || "_.@/-".contains(t[i - 1])))
            && t.get(i + 1).is_some_and(|c| c.is_ascii_alphanumeric() || "._/-".contains(*c))
    })
}

impl Door<'_> {
    /// `say`: `rapid ROOM [LINE...] [--open] [--agree] [--split] [--hold S]`: the rows this call posts, and the wait the client makes once
    /// they are in. No line just listens.
    pub(super) fn rapid(&self, mut args: Vec<String>, body: Option<&str>) -> R<Answer> {
        let (open, agree, split, hold) = (switch(&mut args, "--open"), switch(&mut args, "--agree"), switch(&mut args, "--split"), flag(&mut args, "--hold"));
        if args.is_empty() {
            return Err(rapid_refused(format!("name the room: fleet chat {} rapid ROOM [LINE] [--open|--agree|--split] [--hold S]", self.via)));
        }
        let room = args[0].clone();
        let joined = args[1..].join(" ");
        let text = if joined.trim().is_empty() { body.unwrap_or("") } else { &joined }.trim().to_string();
        if [open, agree, split].into_iter().filter(|f| *f).count() > 1 { return Err(rapid_refused("one of --open, --agree, --split per call")); }
        let settings = self.poster.settings;
        let hold_s = match hold {
            None => settings.int(HOLD_S),
            Some(h) => h.trim().parse::<i64>().map_err(|_| rapid_refused("--hold is whole seconds"))?,
        };
        if !(0..=HOLD_CEILING_S as i64).contains(&hold_s) {
            return Err(rapid_refused(format!("--hold is 0..{} seconds (a harness moves a call to the background at 180)", HOLD_CEILING_S as i64)));
        }
        if text.contains('\n') {
            return Err(rapid_refused(format!("a rapid line is one line; post several lines as a normal meld chunk: fleet chat {} say {room} --marker YIELD", self.via)));
        }
        let (limit, length) = (settings.int(LINE_CHARS), text.chars().count() as i64);
        if length > limit {
            return Err(rapid_refused(format!(
                "a rapid line is at most {limit} characters (this one is {length}); post it as a normal meld chunk: fleet chat {} say {room} --marker YIELD <text>",
                self.via
            )));
        }
        if names_someone(&text) {
            return Err(rapid_refused("a rapid line rings nobody, so it @-names nobody; ask a seat outside it in a normal meld chunk"));
        }
        let rows = rows_or_refuse(self.store, &room)?;
        let member = members(self.store, &room, &rows)?;
        if !member(&self.seat) {
            return Err(rapid_refused(format!("{} is not in {room}; join the meld first (fleet chat {} join {room}, or be added to the standing room)", self.seat, self.via)));
        }
        let party = party_name(&self.seat, self.client.get("label").and_then(Value::as_str).filter(|l| !l.is_empty()));
        let family_raw = self.client.get("family").filter(|f| crate::render::truthy(Some(f))).map_or_else(|| "unknown".to_string(), crate::render::py_str);
        let family: String = family_raw.chars().map(|c| if family_word(c) { c } else { '-' }).take(40).collect();
        let family = if family.is_empty() { "unknown".to_string() } else { family };
        let now = crate::readop::now_epoch() as f64;
        let st = fold(&rows, now, &*member);
        let wait = json!({"room": room, "hold_ms": hold_s * 1000});
        if open {
            if let Some(st) = st.as_ref().filter(|s| s.outcome.is_none()) {
                return Err(rapid_refused(format!("r:{} is open in {room} until {}Z; join it: fleet chat {} rapid {room} [LINE]", st.id, clock(st.until as f64), self.via)));
            }
            if text.is_empty() { return Err(rapid_refused("--open takes the question the rapid meld is to settle")); }
            room_allowed(settings, &room)?;
            may_open(settings, &crate::needs_act::owner_names(settings), &self.seat)?;
            let rid = crypto_hex4().map_err(rapid_refused)?;
            let at = now as i64;
            let line = format!("OPEN until={} join={} idle={} family={family} | {text}", at + settings.int(BOUND_S), at + settings.int(JOIN_S), settings.int(IDLE_S));
            return Ok(Answer { posts: vec![self.rapid_row(&room, &rid, &line)?], rapid_wait: Some(wait), ..Answer::default() });
        }
        let Some(st) = st else { return Err(rapid_refused(format!("no rapid meld in {room}; open one: fleet chat {} rapid {room} --open QUESTION", self.via))) };
        if st.outcome.is_some() {
            let notes = if text.is_empty() { Vec::new() } else { vec![format!("fleet chat meld rapid: r:{} is over, so this line was not posted", st.id)] };
            return Ok(Answer { notes, rapid_wait: Some(wait), ..Answer::default() });
        }
        let mut posts = Vec::new();
        if !st.parties.iter().any(|(p, _)| *p == party) {
            posts.push(self.rapid_row(&room, &st.id, &format!("JOIN family={family}"))?);
        }
        let line = if split {
            if text.is_empty() { return Err(rapid_refused("--split names what the parties split on")); }
            Some(format!("SPLIT | {text}"))
        } else if agree {
            if text.is_empty() && st.proposal.is_none() { return Err(rapid_refused("nothing proposed yet: --agree WHAT names what you agree on")); }
            Some(if text.is_empty() { "AGREED".to_string() } else { format!("AGREED | {text}") })
        } else if !text.is_empty() {
            if outcome_of(&text).is_some() || join_of(&text).is_some() || open_of(&text).is_some() {
                return Err(rapid_refused("a line that reads as a control word goes with its flag (--agree, --split)"));
            }
            Some(text)
        } else { None };
        if let Some(body) = line { posts.push(self.rapid_row(&room, &st.id, &body)?); }
        Ok(Answer { posts, rapid_wait: Some(wait), ..Answer::default() })
    }

    /// `_row`: one sealed rapid row, its `rapid` field naming the id its text leads with, signed over that field too.
    fn rapid_row(&self, room: &str, rid: &str, body: &str) -> R<Map<String, Value>> {
        let mut sealed = self.seal(room, &format!("[RAPID r:{rid}] {body}"), None)?;
        let mut row = sealed.get("row").and_then(Value::as_object).cloned().unwrap_or_default();
        row.insert(FIELD.into(), json!(rid));
        let sign = crate::store::canonical_row_bytes(&Value::Object(row.clone())).map_err(|e| refused(format!("chat.post: {e}")))?;
        sealed.insert("row".into(), Value::Object(row));
        sealed.insert("sign_hex".into(), json!(fleetd_infra::crypto::hex_encode(&sign)));
        Ok(sealed)
    }
}

fn crypto_hex4() -> Result<String, String> {
    fleetd_infra::crypto::random_bytes::<4>().map(|b| fleetd_infra::crypto::hex_encode(&b)).map_err(|e| format!("no rapid id: {e}"))
}

/// What one `take` read: the lines to show, whether the meld is over, when to look again, and its exit code.
pub struct Took { pub lines: Vec<String>, pub notes: Vec<String>, pub over: bool, pub until: f64, pub rc: i64 }

fn cursor_path(store: &ChatStore, room: &str, party: &str) -> std::path::PathBuf {
    store.chat_dir.join(format!("{}.rapid.{}.json", slug(room), seat_key(&party.replace('/', "~"))))
}

/// `_start`: the first index past this party's cursor: past the row it last read, found by id; when rotation cut that row, every
/// row left newer than its stamp; a cursor of an older rapid meld starts at this one's OPEN.
fn start(rows: &[Row], cur: Option<&Map<String, Value>>, st: &Rapid) -> usize {
    let Some(cur) = cur.filter(|c| c.get(FIELD).and_then(Value::as_str) == Some(st.id.as_str())) else { return st.open_i };
    let after = cur.get("after");
    if let Some(i) = rows.iter().rposition(|r| r.get("id") == after) { return i + 1; }
    let at = cur.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    rows.iter().position(|r| row_at(r) > at).unwrap_or(rows.len())
}

/// Cap on idle per-(room, party) rapid-take locks retained in `RAPID_LOCKS`.
const RAPID_LOCKS_MAX: usize = 512;

static RAPID_LOCKS: OnceLock<Locks> = OnceLock::new();

fn rapid_lock_for(room: &str, party: &str) -> Arc<Mutex<()>> {
    let key = (slug(room), party.to_string());
    let mut map = lock_or_recover(RAPID_LOCKS.get_or_init(Default::default));
    if !map.contains_key(&key) && map.len() >= RAPID_LOCKS_MAX {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    map.entry(key).or_default().clone()
}

/// `take(room, party, now)`: what this party has not read in the room's newest rapid meld, and its cursor moved past it. A read route:
/// it writes nothing but the caller's own read position.
pub fn take(store: &ChatStore, room: &str, party: &str, now: f64) -> R<Took> {
    let lock = rapid_lock_for(room, party);
    let _held = lock_or_recover(&lock);
    let rows = rows_or_refuse(store, room)?;
    let member = members(store, room, &rows)?;
    let fail = |note: String| Took { lines: Vec::new(), notes: vec![note], over: false, until: 0.0, rc: 2 };
    if !member(seat_of(party)) { return Ok(fail(format!("fleet chat meld rapid: {} is not in {room}", seat_of(party)))); }
    let Some(st) = fold(&rows, now, &*member) else { return Ok(fail(format!("fleet chat meld rapid: no rapid meld in {room}"))) };
    let path = cursor_path(store, room, party);
    let from = start(&rows, read_json(&path).as_ref(), &st);
    let opening = parse(&rows[st.open_i]).map(|(_, _, b)| b).unwrap_or_default();
    let mut lines: Vec<String> = std::iter::once((st.open_i, st.opener.clone(), Kind::Open, opening))
        .chain(st.rows.iter().cloned())
        .filter(|(i, p, _, _)| *i >= from && p != party)
        .map(|(i, p, kind, body)| show(&rows[i], &p, kind, &body))
        .collect();
    if let Some(last) = rows.last() {
        let cur = json!({"room": room, "party": party, "rapid": st.id, "after": last.get("id"), "at": row_at(last)});
        let _ = crate::store::atomic_write(&path, cur.to_string().as_bytes());
    }
    let over = st.outcome.is_some();
    let mut wake_at = (st.until as f64).min(st.last_at + st.idle as f64);
    if st.parties.len() < 2 { wake_at = wake_at.min(st.join as f64); }
    if over { lines.push(over_line(room, &st)); }
    Ok(Took { lines, notes: Vec::new(), over, until: wake_at, rc: 0 })
}

/// `interrupts(seat, label, rooms, since)`: ONE WAIT, TWO SOURCES. The rows in `rooms` written after `since` that would ring this caller
/// outside the rapid meld: what its beacon rings (deliverable on the beacon tier and an ask by needs_act), and a person's row
/// that reaches it at all while `meld.rapid_person_interrupts` holds. A labelled child has no beacon: only rows naming its exact
/// address, and a person's. Each room is read by its tail. Read only.
pub fn interrupts(store: &ChatStore, law: &Law<'_>, seat: &str, label: Option<&str>, rooms: &BTreeSet<String>, since: f64) -> Vec<String> {
    let sc = crate::deliverable::seat_scope(store, seat, crate::readop::now_epoch());
    let names = crate::deliverable::seat_names(seat, &sc);
    let person_rings = law.settings.flag(PERSON);
    let mut out = Vec::new();
    for room in rooms {
        let got = read_checked(store, room);
        if got.fault.as_deref() == Some("unreadable") { continue; }
        for row in &got.rows[got.rows.len().saturating_sub(INTERRUPT_ROWS)..] {
            let from = rows_text(row, "from");
            if row_at(row) <= since || from.to_lowercase() == seat.to_lowercase() || parse(row).is_some() { continue; }
            let person = law.owner_rail(row) || law.owners.contains(&from.to_lowercase());
            let reaches = |ambient: bool, beacon: bool| crate::deliverable::deliverable(law.settings, row, seat, room, &sc, ambient, beacon);
            let hit = (person && person_rings && reaches(true, false))
                || match label {
                    Some(l) => crate::deliverable::addressed(row, &format!("{seat}/{l}")),
                    None => reaches(false, true) && law.needs_act(row, &names),
                };
            if hit {
                let text: String = row.get("text").and_then(Value::as_str).unwrap_or("").chars().take(300).collect();
                out.push(format!("interrupt, outside the rapid meld: [{room}] {}: {text}", safe(&from)));
            }
        }
    }
    out
}

/// `chat.rapid_wait`: hold until a line from another party, the rapid meld's end, an interrupt, or the hold. -> (lines, notes, rc).
#[allow(clippy::too_many_arguments)]
pub fn wait(store: &ChatStore, settings: &crate::settings::Settings, plane: &WakePlane, seat: &str, label: Option<&str>, room: &str, held_ms: Option<u64>, call_deadline: Instant) -> (Vec<String>, Vec<String>, i64) {
    let waiting = WAITING.get_or_init(Default::default);
    let party = party_name(seat, label);
    let hold_s = held_ms.map_or_else(|| settings.int(HOLD_S) as f64, |ms| ms as f64 / 1000.0).min(HOLD_CEILING_S);
    let key = slug(room);
    {
        let mut held = lock_or_recover(waiting);
        let n = held.get(&key).copied().unwrap_or(0);
        if n as i64 >= settings.int(WAITERS) {
            return (Vec::new(), vec![format!("fleet chat meld rapid: {n} parties already wait in {room} (meld.rapid_waiters); post a normal meld chunk")], 2);
        }
        held.insert(key.clone(), n + 1);
    }
    let (law, started) = (Law::of(settings), crate::readop::now_epoch_f64());
    let deadline = (Instant::now() + fleetd_infra::time::safe_duration_secs(hold_s.max(0.0))).min(call_deadline);
    let answer = (|| loop {
        let mut token = plane.token();
        let got = match take(store, room, &party, crate::readop::now_epoch_f64()) {
            Ok(got) => got,
            Err(r) => return (Vec::new(), vec![r.text], r.rc),
        };
        if !got.lines.is_empty() || got.rc != 0 || got.over { return (got.lines, got.notes, got.rc); }
        let mut left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
        if left <= 0.0 {
            return (vec![format!("quiet: no line from another party in {}s; call again to keep waiting", hold_s.round_ties_even() as i64)], Vec::new(), 0);
        }
        left = left.min((got.until - crate::readop::now_epoch_f64()).max(0.05));
        while left > 0.0 {
            plane.changed(token, fleetd_infra::time::safe_duration_secs(left));
            let (after, written) = (plane.token(), plane.since(token));
            if let Some(rooms) = written.as_ref().filter(|w| !w.is_empty()) {
                let mut rang = interrupts(store, &law, seat, label, rooms, started);
                if !rang.is_empty() {
                    rang.push(format!("(the rapid meld in {room} goes on: call again to carry on, or leave it)"));
                    return (rang, Vec::new(), 0);
                }
            }
            if written.as_ref().is_none_or(|w| w.iter().any(|r| slug(r) == key)) { break; }
            token = after;
            left = deadline.saturating_duration_since(Instant::now()).as_secs_f64().min(got.until - crate::readop::now_epoch_f64());
        }
    })();
    let mut held = lock_or_recover(waiting);
    if let Some(n) = held.get_mut(&key) {
        *n -= 1;
        if *n == 0 { held.remove(&key); }
    }
    answer
}

// ------------------------------------------------------------------------------------------------- the end record (stallwake's)

const RECORDS: &str = "rapid-melds.jsonl";

fn records_path(store: &ChatStore) -> std::path::PathBuf {
    store.fleet_global().join(".state").join(RECORDS)
}

/// `record_of`: the one end record of an ended rapid meld.
pub fn record_of(room: &str, st: &Rapid) -> Value {
    let mut sorted: Vec<&(String, Party)> = st.parties.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let parties: Vec<Value> = sorted
        .iter()
        .map(|(p, v)| json!({"party": p, "family": v.family, "lines": v.lines}))
        .collect();
    let lines: usize = st.parties.iter().map(|(_, v)| v.lines).sum();
    let seconds = match (st.first_line_at, st.ended_at) {
        (Some(first), Some(end)) => Some(((end - first) * 10.0).round_ties_even() / 10.0),
        _ => None,
    };
    json!({
        "v": 1, "id": st.id, "room": room, "opener": st.opener, "question": st.question,
        "opened_at": st.opened_at, "until": st.until, "parties": parties, "lines": lines,
        "outcome": st.outcome, "what": st.what, "first_line_at": st.first_line_at, "ended_at": st.ended_at,
        "seconds": seconds,
        "longest_gap": st.gap.as_ref().map(|(s, a, r)| json!({"seconds": s, "after": a, "reply": r})),
        "silent": sorted.iter().filter(|(_, v)| v.lines == 0).map(|(p, _)| p.clone()).collect::<Vec<_>>(),
    })
}

/// `close`: write the one end record of an ended rapid meld, once: the line in the records file and the ambient end
/// row in the room, each keyed by the meld's id so a second observer or a retry writes nothing.
pub fn close(store: &ChatStore, room: &str, st: &Rapid, plane: &WakePlane) -> Result<Value, String> {
    let rec = record_of(room, st);
    let path = records_path(store);
    let _lock = store.named_lock("rapid-records.lock").map_err(|e| e.to_string())?;
    let mut held = false;
    // gen3 rapid.close catches (OSError, ValueError) and treats the records file as not held; read_regular is the
    // no-follow regular-file door, so a swapped link or non-regular file reads as absent here too, never a hang.
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&path) {
        held = String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|l| l.trim_start().starts_with('{'))
            .any(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_string)) == Some(st.id.clone()));
    }
    if !held {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        let mut fh = fleetd_infra::fs::open_no_follow(&path, &mut opts, false).map_err(|e| e.to_string())?;
        writeln!(fh, "{}", serde_json::to_string(&rec).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    }
    drop(_lock);
    if st.recorded.is_none() {
        let mut sorted: Vec<&(String, Party)> = st.parties.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let who = sorted.iter().map(|(p, v)| format!("{p} ({}, {})", v.family, v.lines)).collect::<Vec<_>>().join(", ");
        let head = over_line(room, st);
        let head = head.split(". The meld").next().unwrap_or(&head);
        let secs = rec.get("seconds").and_then(Value::as_f64).map_or_else(|| "no line".to_string(), |s| format!("{s}"));
        let body = format!(
            "{}; parties (family, lines): {}; {} s first line to end",
            crate::tags::escape(head),
            crate::tags::escape(&who),
            secs
        );
        let text = format!(
            "{} {}",
            crate::tags::render("fact", &[("kind", END_KIND.to_string()), ("about", format!("rapid:{}", st.id)), ("is", st.outcome.clone().unwrap_or_default()), ("by", meeting::WAKE_SENDER.to_string())], None),
            crate::tags::render("say", &[], Some(&body))
        );
        let seed = agreement::load_machine_seed(store).ok().flatten();
        if crate::post::machine_row_sealed(
            store,
            room,
            meeting::WAKE_SENDER,
            &text,
            seed.as_ref(),
            Some(&format!("rapid-end:{}:{}", slug(room), st.id)),
            crate::tags::sealed_of(&text),
            true,
        )
        .is_ok()
        {
            plane.notify_room(room);
        }
    }
    Ok(rec)
}

/// `look`: the meeting timer's call for a room written or due (stallwake.Watch): close a rapid meld past its end that
/// nobody closed. -> when to look again (its time bound) or None. A room that does not read is None, as gen3's
/// `post.Refused` catch; a record write that fails is the caller's error, as gen3's raise.
pub fn look(store: &ChatStore, room: &str, now: f64, plane: &WakePlane) -> Result<Option<f64>, String> {
    let Ok(rows) = rows_or_refuse(store, room) else { return Ok(None) };
    let Ok(member) = members(store, room, &rows) else { return Ok(None) };
    let Some(st) = fold(&rows, now, &*member) else { return Ok(None) };
    if st.outcome.is_some() {
        if st.recorded.is_none() {
            close(store, room, &st, plane)?;
        }
        return Ok(None);
    }
    Ok(Some(st.until as f64))
}

/// `is_room`: a room a rapid meld can run in, by its name alone.
pub fn is_room(room: &str) -> bool {
    standing::is_standing_room(room) || is_minted(room) || is_pair(room)
}

// ------------------------------------------------------------------------------------------------- `fleet q rapid-melds`

/// Did a party post a normal meld row in the room after the rapid meld ended? (`who +Ns`, `"unreadable"`, or `None`).
fn followed(store: &ChatStore, rec: &Map<String, Value>) -> Option<String> {
    let room = rec.get("room").and_then(Value::as_str).unwrap_or("");
    let Ok(rows) = rows_or_refuse(store, room) else {
        return Some("unreadable".to_string());
    };
    let ended_at = rec.get("ended_at").and_then(Value::as_f64)?;
    let names: std::collections::HashSet<String> = rec
        .get("parties")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("party").and_then(Value::as_str))
        .map(|p| seat_of(p).to_lowercase())
        .collect();
    for row in &rows {
        let at = row_at(row);
        if at <= ended_at || parse(row).is_some() || rows_text(row, "from") == meeting::WAKE_SENDER {
            continue;
        }
        let from = rows_text(row, "from");
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if names.contains(&from.to_lowercase()) && (super::parse(row).is_some() || text.contains("[STANDING]")) {
            let delta = (at - ended_at).round_ties_even() as i64;
            return Some(format!("{from} +{delta}s"));
        }
    }
    None
}

fn format_seconds(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "-".to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// `fleet q rapid-melds [--last N] [--json]` (gen3 `fleetd/chatread/parts/rapid.py` `lines`):
/// each rapid meld's end record from `<global>/.state/rapid-melds.jsonl`, newest first,
/// annotated with whether a normal meld chunk followed in its room.
pub fn lines(store: &ChatStore, args: &[String]) -> Vec<String> {
    let want_json = args.iter().any(|a| a == "--json");
    let mut last: usize = 20;
    if let Some(i) = args.iter().position(|a| a == "--last") {
        let parsed = args.get(i + 1).and_then(|s| s.parse::<i64>().ok());
        let Some(n) = parsed else {
            return vec!["usage: fleet q rapid-melds [--last N] [--json]".to_string()];
        };
        last = n.max(1) as usize;
    }
    let path = records_path(store);
    // fail-open-allow: gen3 rapid.lines catches (OSError, ValueError) and returns the empty notice.
    let mut recs: Vec<Map<String, Value>> = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            text.lines()
                .filter(|l| l.trim_start().starts_with('{'))
                .map(|l| {
                    serde_json::from_str::<Value>(l)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .ok_or(())
                })
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_default()
        }
        Err(_) => Vec::new(),
    };
    let start = recs.len().saturating_sub(last);
    recs.drain(..start);
    recs.reverse();
    if recs.is_empty() {
        return vec![
            "rapid melds: none recorded yet (`fleet chat meld rapid ROOM --open QUESTION` opens one; its end writes the record)"
                .to_string(),
        ];
    }
    for rec in &mut recs {
        let chunk = followed(store, rec);
        rec.insert("followed_by_chunk".to_string(), json!(chunk));
    }
    if want_json {
        return recs
            .into_iter()
            .filter_map(|r| serde_json::to_string(&Value::Object(r)).ok())
            .collect();
    }
    let mut out = Vec::with_capacity(recs.len() + 1);
    out.push(format!(
        "rapid melds, newest first ({} shown): outcome, seconds first line to end, lines, parties (family/lines), chunk after",
        recs.len()
    ));
    for r in &recs {
        let id = r.get("id").and_then(Value::as_str).unwrap_or("");
        let room = r.get("room").and_then(Value::as_str).unwrap_or("");
        let outcome = r.get("outcome").and_then(Value::as_str).unwrap_or("");
        let secs = format_seconds(r.get("seconds"));
        let line_count = r.get("lines").and_then(Value::as_i64).unwrap_or(0);
        let parties = r
            .get("parties")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|p| {
                        let party = p.get("party").and_then(Value::as_str).unwrap_or("");
                        let family = p.get("family").and_then(Value::as_str).unwrap_or("");
                        let plines = p.get("lines").and_then(Value::as_i64).unwrap_or(0);
                        format!("{party}({family}/{plines})")
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let chunk = r
            .get("followed_by_chunk")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("none");
        let what = r.get("what").and_then(Value::as_str).unwrap_or("");
        let question = r.get("question").and_then(Value::as_str).unwrap_or("");
        let summary: String = (if !what.is_empty() { what } else { question })
            .chars()
            .take(80)
            .collect();
        out.push(format!(
            "  r:{id} {room} {outcome:<9} {secs:>6} s {line_count:>3} lines  {parties}  chunk after: {chunk}  | {summary}"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, from: &str, rid: &str, body: &str, at: i64) -> Row {
        json!({"id": id, "from": from, "rapid": rid, "text": format!("[RAPID r:{rid}] {body}"), "ksig": {"at": at * 1_000_000_000}}).as_object().unwrap().clone()
    }

    #[test]
    fn a_rapid_meld_folds_to_its_outcome() {
        let rid = "0123abcd";
        let open = format!("OPEN until={} join={} idle=60 family=claude | which cache?", 1_000_000_600i64, 1_000_000_120i64);
        let anyone = |_: &str| true;
        let mut rows = vec![row("a", "seat-a", rid, &open, 1_000_000_000)];
        let st = fold(&rows, 1_000_000_010.0, &anyone).unwrap();
        assert_eq!((st.opener.as_str(), st.outcome.clone()), ("seat-a", None));
        assert_eq!(open_of(&open).map(|o| o.question), Some("which cache?".to_string()));
        assert!(open_of("OPEN until=1 join=1000000000 idle=6 family=x").is_none(), "a bound is nine to eleven digits");
        assert_eq!(fold(&rows, 1_000_000_121.0, &anyone).unwrap().outcome.as_deref(), Some("nobody-joined"));
        rows.push(row("b", "seat-b", rid, "JOIN family=codex", 1_000_000_005));
        rows.push(row("c", "seat-b", rid, "AGREED | the LRU", 1_000_000_010));
        let st = fold(&rows, 1_000_000_011.0, &anyone).unwrap();
        assert_eq!(st.outcome, None, "one party's AGREED is a proposal");
        rows.push(row("d", "seat-a", rid, "AGREED", 1_000_000_012));
        let st = fold(&rows, 1_000_000_013.0, &anyone).unwrap();
        assert_eq!((st.outcome.as_deref(), st.what.as_str()), (Some("agreed"), "the LRU"));
        assert!(over_line("r", &st).starts_with("rapid r:0123abcd over: AGREED | the LRU. The meld in r carries on"));
        let quoted = json!({"id": "q", "from": "x", "text": "[RAPID r:0123abcd] AGREED"}).as_object().unwrap().clone();
        assert!(parse(&quoted).is_none(), "a row that only quotes the lead is speech");
        assert!(names_someone("ask @seat-c") && !names_someone("mail a@b"));
    }

    #[test]
    fn rapid_locks_prunes_idle_entries_at_cap_while_preserving_active_lock() {
        let held = rapid_lock_for("active-room", "seat-active");
        let _guard = held.lock().unwrap();
        for i in 0..(RAPID_LOCKS_MAX + 128) {
            let l = rapid_lock_for(&format!("room-{i}"), "seat-a");
            let _g = l.lock().unwrap();
        }
        let map = RAPID_LOCKS.get().unwrap().lock().unwrap();
        assert!(map.len() <= RAPID_LOCKS_MAX, "RAPID_LOCKS grew to {}", map.len());
        let active = map
            .get(&(slug("active-room"), "seat-active".to_string()))
            .expect("actively held lock must never be evicted");
        assert!(Arc::ptr_eq(active, &held));
    }

    #[test]
    fn rapid_melds_lines_formats_records_follows_chunks_and_honours_flags() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("rapid-lines-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let state = global.join("fleetd-front");
        let chat = state.join("chat");
        std::fs::create_dir_all(chat.join("rooms")).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let store = ChatStore::new(&chat, &state).with_settings_root(&global);

        // Empty records file -> exact empty notice.
        let empty = lines(&store, &[]);
        assert_eq!(
            empty,
            vec!["rapid melds: none recorded yet (`fleet chat meld rapid ROOM --open QUESTION` opens one; its end writes the record)"]
        );

        // Bad --last -> exact usage line.
        assert_eq!(
            lines(&store, &["--last".to_string(), "nope".to_string()]),
            vec!["usage: fleet q rapid-melds [--last N] [--json]"]
        );
        assert_eq!(
            lines(&store, &["--last".to_string()]),
            vec!["usage: fleet q rapid-melds [--last N] [--json]"]
        );

        // Seed two end records and a room file with a follow-up normal meld chunk after the first rapid meld.
        let room_a = "meld-1000000001";
        let room_b = "pair-seat-a-seat-b";
        let rec1 = json!({
            "v": 1, "id": "1111aaaa", "room": room_a, "opener": "seat-a", "question": "which cache?",
            "opened_at": 1_000_000_000.0, "until": 1_000_000_600,
            "parties": [
                {"party": "seat-a", "family": "claude", "lines": 2},
                {"party": "seat-b/sub", "family": "codex", "lines": 3}
            ],
            "lines": 5, "outcome": "agreed", "what": "use LRU",
            "first_line_at": 1_000_000_005.0, "ended_at": 1_000_000_020.0, "seconds": 15.0,
            "longest_gap": null, "silent": []
        });
        let rec2 = json!({
            "v": 1, "id": "2222bbbb", "room": room_b, "opener": "seat-a", "question": "q".repeat(95),
            "opened_at": 1_000_000_100.0, "until": 1_000_000_700,
            "parties": [{"party": "seat-a", "family": "claude", "lines": 0}],
            "lines": 0, "outcome": "nobody-joined", "what": "",
            "first_line_at": null, "ended_at": 1_000_000_220.0, "seconds": null,
            "longest_gap": null, "silent": ["seat-a"]
        });
        std::fs::write(
            global.join(".state/rapid-melds.jsonl"),
            format!("{rec1}\n{rec2}\n"),
        )
        .unwrap();

        // Room A: rapid row + meetings row after ended_at must be ignored; seat-b normal chunk at +42s must be caught.
        let room_a_rows = [
            json!({"id": "r1", "from": "seat-a", "rapid": "1111aaaa", "text": "[RAPID r:1111aaaa] late", "ksig": {"at": 1_000_000_025i64 * 1_000_000_000}}),
            json!({"id": "r2", "from": meeting::WAKE_SENDER, "text": "<fact kind=\"rapid-end\"/>", "ksig": {"at": 1_000_000_030i64 * 1_000_000_000}}),
            json!({"id": "r3", "from": "outsider", "text": "[MELD e:1] hi", "ksig": {"at": 1_000_000_035i64 * 1_000_000_000}}),
            json!({"id": "r4", "from": "seat-b", "text": "[MELD e:1] follow up chunk", "ksig": {"at": 1_000_000_062i64 * 1_000_000_000}}),
        ];
        std::fs::write(
            store.room_path(room_a),
            room_a_rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();

        // Plain output: newest first (2222bbbb then 1111aaaa), 80-char question cap, null seconds -> "-", chunk after matched.
        let plain = lines(&store, &[]);
        assert_eq!(plain.len(), 3, "{plain:?}");
        assert_eq!(
            plain[0],
            "rapid melds, newest first (2 shown): outcome, seconds first line to end, lines, parties (family/lines), chunk after"
        );
        assert!(plain[1].contains("r:2222bbbb pair-seat-a-seat-b nobody-joined      - s   0 lines  seat-a(claude/0)  chunk after: none  | "), "{}", plain[1]);
        assert_eq!(plain[1].split(" | ").nth(1).unwrap().chars().count(), 80);
        assert_eq!(
            plain[2],
            "  r:1111aaaa meld-1000000001 agreed      15.0 s   5 lines  seat-a(claude/2), seat-b/sub(codex/3)  chunk after: seat-b +42s  | use LRU"
        );

        // --last 1 --json returns only newest with followed_by_chunk field.
        let json_out = lines(&store, &["--last".to_string(), "1".to_string(), "--json".to_string()]);
        assert_eq!(json_out.len(), 1);
        let parsed: Value = serde_json::from_str(&json_out[0]).unwrap();
        assert_eq!(parsed["id"], "2222bbbb");
        assert!(parsed["followed_by_chunk"].is_null());

        let _ = std::fs::remove_dir_all(&root);
    }
}
