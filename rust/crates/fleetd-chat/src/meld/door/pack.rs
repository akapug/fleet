//! A converge meld's ROUND PACK: one bounded, verbatim seed file every participant's fresh context reads whole.

use super::*;
use crate::citations::cites;
use crate::gitread::git;
use fleetd_infra::regex::Regex;

const SETTING_ON: &str = "meld.round_pack";
const SETTING_MAX: &str = "meld.round_pack_max_tokens";
const SETTING_ORDER: &str = "meld.round_pack_order";
const SETTING_DISSENT: &str = "meld.round_pack_dissent";
const SETTING_OWNER: &str = "meld.round_pack_owner_markers";
const SETTING_CONTEXT: &str = "meld.round_pack_span_context";
const SETTING_SPAN_MAX: &str = "meld.round_pack_span_max_lines";
const SETTING_REPO: &str = "meld.round_pack_repo";
const SETTING_BASE: &str = "meld.round_pack_base_ref";
const SECTIONS: [&str; 6] = ["problem", "owner", "winner", "dissent", "tip", "receipts"];
const DIR: &str = "meld-packs";
/// ownerqueue.OWNER: the owner's own sender name.
const OWNER: &str = "owner";
/// context_recall.CALIBRATED_TOKENS_PER_CHAR.
const TOKENS_PER_CHAR: f64 = 0.4004;
const DOOR_LEADS: [&str; 3] = ["round ", "missing for ", "over budget for "];
const CLOSE_MARKERS: [&str; 4] = ["[YIELD]", "[HOLD]", "[DONE]", "[ABORT]"];

fn short_ref(s: &str) -> &str { match s.char_indices().nth(12) { Some((i, _)) => &s[..i], None => s } }
fn vstr<'a>(v: &'a Value, key: &str) -> Option<&'a str> { v.get(key).and_then(Value::as_str) }
fn mstr<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> { m.get(key).and_then(Value::as_str) }
fn rstr<'a>(row: &'a Row, key: &str) -> Option<&'a str> { row.get(key).and_then(Value::as_str) }
fn is_name_char(c: char) -> bool { c.is_alphanumeric() || matches!(c, '_' | '.' | '-') }
fn name_byte_len(s: &str) -> usize { s.chars().take_while(|c| is_name_char(*c)).map(char::len_utf8).sum() }
fn push_unique<T: PartialEq>(dst: &mut Vec<T>, item: T) { if !dst.contains(&item) { dst.push(item); } }

fn split_epoch_digits(s: &str) -> Option<(&str, &str)> {
    let d = s.bytes().take_while(u8::is_ascii_digit).count();
    (d > 0 && s[d..].starts_with(']')).then(|| (&s[..d], &s[d + 1..]))
}

/// `Unbuildable`: why no pack could be built for this round.
pub(super) struct Unbuildable(pub String);

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| fleetd_infra::regex::python(pattern).expect("a fixed round pack pattern compiles"))
}

/// `_TIPLINE`: a SHA:/TIP: line naming 40 hex.
fn tipline() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(&CELL, r"(?m)^[ \t*-]*(?:SHA|TIP)\s*:\s*`?([0-9a-f]{40})\b")
}

/// `_RECEIPT`: a fab job or receipt id.
fn receipt() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(&CELL, r"\b(?:job|rcpt)_[0-9a-f]{12,40}\b")
}

/// `_SHA.search`: the first run of exactly 40 lowercase hex.
fn first_sha(text: &str) -> Option<&str> {
    let b = text.as_bytes();
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    let mut i = 0;
    while i < b.len() {
        if !hex(b[i]) { i += 1; continue; }
        let j = (i..b.len()).find(|&k| !hex(b[k])).unwrap_or(b.len());
        if j - i == 40 { return Some(&text[i..j]); }
        i = j;
    }
    None
}

/// `_EPOCH.search`: the first `[MELD e:N]` or `[MELD-INVITE e:N]` stamp's epoch.
fn any_epoch(text: &str) -> Option<i64> {
    let mut rest = text;
    while let Some(i) = rest.find("[MELD") {
        let tail = rest[i + 5..].strip_prefix("-INVITE").unwrap_or(&rest[i + 5..]);
        if let Some((digits, _)) = tail.strip_prefix(" e:").and_then(split_epoch_digits) {
            return digits.parse().ok();
        }
        rest = &rest[i + 5..];
    }
    None
}

/// `_PREFIX.sub("", text, count=1)`: the door's @mentions and epoch stamp off the front of a row.
fn strip_prefix(text: &str) -> &str {
    let mut rest = text;
    while let Some(after) = rest.strip_prefix('@') {
        let n = name_byte_len(after);
        let ws: usize = after[n..].chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
        if n == 0 || ws == 0 { break; }
        rest = &after[n + ws..];
    }
    rest.strip_prefix("[MELD e:").and_then(split_epoch_digits)
        .map_or(text, |(_, after)| after.trim_start_matches(char::is_whitespace))
}

/// `strip_door`: the door's own ROUND PACK line off a take it quotes.
pub(super) fn strip_door(text: &str) -> String {
    let tail_ok = |s: &str| {
        let s = s.trim_start_matches(char::is_whitespace);
        s.is_empty() || CLOSE_MARKERS.iter().any(|m| s.strip_prefix(m).is_some_and(|r| r.trim_start_matches(char::is_whitespace).is_empty()))
    };
    let (mut out, mut at) = (String::new(), 0);
    while let Some(i) = text[at..].find("\n\nROUND PACK ").map(|i| at + i) {
        let lead = i + "\n\nROUND PACK ".len();
        let cut = DOOR_LEADS.into_iter().find(|&l| text[lead..].starts_with(l)).and_then(|m| {
            let start = lead + m.len();
            let eol = text[start..].find('\n').map_or(text.len(), |n| start + n);
            (start..=eol).filter(|&p| text.is_char_boundary(p)).find(|&p| tail_ok(&text[p..]))
        });
        match cut {
            Some(p) => { out.push_str(&text[at..i]); at = p; }
            None => { out.push_str(&text[at..lead]); at = lead; }
        }
    }
    out.push_str(&text[at..]);
    out
}

/// `context_recall.estimate_tokens`.
fn estimate(text: &str) -> i64 {
    let n = text.chars().count();
    if n == 0 { 1 } else { ((n as f64 * TOKENS_PER_CHAR).ceil() as i64).max(1) }
}

/// `posts_tip`: the 40-hex tip a chunk posts as a new round's: a typed CONTEST built line in any chunk, or a SHA:/TIP:
/// line in a YIELD.
pub(super) fn posts_tip(text: &str, marker: Option<&str>) -> Option<String> {
    if let Some(tip) = converge::contest_lines(text).unwrap_or_default().iter()
        .filter(|f| mstr(f, "kind") == Some("built")).find_map(|f| mstr(f, "tip"))
    {
        return Some(tip.to_string());
    }
    if marker != Some("YIELD") { return None; }
    let stripped = strip_door(text);
    tipline().captures(strip_prefix(&stripped)).map(|c| c[1].to_string())
}

/// `_marker_of`: the row's door marker, else the one its text ends with.
fn marker_of(row: &Row) -> Option<String> {
    if let Some(m) = rstr(row, "meld_marker").filter(|m| !m.is_empty()) { return Some(m.to_string()); }
    let text = rows_text(row, "text");
    let t = text.trim_end_matches(char::is_whitespace);
    CLOSE_MARKERS.iter().find(|m| t.ends_with(*m)).map(|m| m[1..m.len() - 1].to_string())
}

#[derive(Clone)]
struct Take { i: i64, row_id: Option<String>, seat: String, text: String, hold: bool, ts: Option<String>, kind: &'static str }
struct Owner { i: i64, row_id: Option<String>, seat: String, text: String, ts: Option<String>, daemon_origin: bool, mark: String }
struct Bound { i: i64, tip: Option<String> }
struct Gathered {
    seed: String, seed_i: i64, parties: Vec<String>, blind: bool, revealed: bool,
    owner: Vec<Owner>, takes: Vec<Take>, bounds: Vec<Bound>,
}

/// One built pack (`build`'s answer).
pub(super) struct Built {
    path: String, room: String, round: i64, tokens: i64, max: i64, over: bool,
    dropped: usize, takes: usize, holds: usize, owner: usize, pub(super) text: String,
}

/// `_ranges`: the line ranges one citation's spec names, each widened by `context` when it is one line.
fn ranges(spec: &str, context: i64) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for item in spec.split(',').map(str::trim) {
        let d = item.bytes().take_while(u8::is_ascii_digit).count();
        let Ok(a) = item[..d].parse::<i64>() else { continue };
        let b = match &item[d..] {
            "" => None,
            "ff" => Some(a + 2 * context),
            rest => {
                let Some(r) = rest.trim_start().strip_prefix('-').or_else(|| rest.trim_start().strip_prefix('–')).map(str::trim_start) else { continue };
                if r.is_empty() || !r.bytes().all(|c| c.is_ascii_digit()) { continue; }
                r.parse::<i64>().ok()
            }
        };
        out.push(match b { None => ((a - context).max(1), a + context), Some(b) => (a, a.max(b)) });
    }
    out
}

fn git_text(root: &str, args: &[&str]) -> (Option<i32>, String) {
    match git(root, args) { (Some(rc), out) => (Some(rc), String::from_utf8_lossy(&out).into_owned()), (None, _) => (None, String::new()) }
}

/// `_order_dissent`.
fn order_dissent(mut takes: Vec<Take>, rule: &str) -> Vec<Take> {
    if rule == "chronological" { return takes; }
    takes.sort_by_key(|t| std::cmp::Reverse((t.i, t.ts.clone().unwrap_or_default())));
    if rule == "newest-first" { return takes; }
    let (holds, rest): (Vec<Take>, Vec<Take>) = takes.into_iter().partition(|t| t.hold);
    holds.into_iter().chain(rest).collect()
}

/// `_winner`: (seat, why) from the typed CONTEST best lines of the newest round any judge typed, each judge's last word,
/// a strict plurality.
fn winner(takes: &[Take], parties: &[String]) -> (Option<String>, String) {
    let mut best: BTreeMap<i64, Vec<(String, String)>> = BTreeMap::new();
    for t in takes {
        for fact in converge::contest_lines(&t.text).unwrap_or_default() {
            if mstr(&fact, "kind") != Some("best") { continue; }
            let (Some(r), Some(seat)) = (fact.get("round").and_then(Value::as_i64), mstr(&fact, "seat")) else { continue };
            let (judges, judge) = (best.entry(r).or_default(), cf(&t.seat));
            match judges.iter_mut().find(|(j, _)| *j == judge) {
                Some(slot) => slot.1 = seat.to_string(),
                None => judges.push((judge, seat.to_string())),
            }
        }
    }
    let Some((r, judges)) = best.iter().next_back() else {
        return (None, "no judge has typed a CONTEST best line yet; every take is below, in the dissent order".into());
    };
    let mut tally: Vec<(String, usize)> = Vec::new();
    for (_, chosen) in judges {
        let k = cf(chosen);
        match tally.iter_mut().find(|(s, _)| *s == k) { Some(slot) => slot.1 += 1, None => tally.push((k, 1)) }
    }
    tally.sort_by_key(|t| std::cmp::Reverse(t.1));
    if tally.len() > 1 && tally[0].1 == tally[1].1 {
        let shown: Vec<String> = tally.iter().map(|(s, n)| format!("{s} {n}")).collect();
        return (None, format!("CONTEST round {r} is tied ({}); every take is below", shown.join(", ")));
    }
    let seat = parties.iter().find(|p| cf(p) == tally[0].0).cloned().unwrap_or_else(|| tally[0].0.clone());
    let why = format!("CONTEST round {r}: {} of {} judges typed best={seat}", tally[0].1, judges.len());
    (Some(seat), why)
}

fn collect_receipts(takes: &[Take]) -> Vec<String> {
    let mut receipts = Vec::new();
    for t in takes {
        let mut mine = Vec::new();
        for m in receipt().find_iter(&t.text) { push_unique(&mut mine, m.as_str()); }
        for rid in mine {
            push_unique(&mut receipts, format!("{rid}  cited by {} ({})", t.seat, t.ts.as_deref().unwrap_or("pending")));
        }
    }
    receipts
}

fn fmt_take(t: &Take) -> String {
    format!("### {} {}{} ({})\n{}", t.seat, t.kind, if t.hold { " [HOLD]" } else { "" }, t.ts.as_deref().unwrap_or("this say"), t.text)
}

impl Door<'_> {
    fn pack_setting(&self, key: &str) -> Value { self.poster.settings.value(key) }
    /// `enabled`: the round pack setting.
    fn pack_enabled(&self) -> bool { crate::render::truthy(Some(&self.pack_setting(SETTING_ON))) }

    /// `_is_owner_row`: a row the owner wrote, or one a seat marked as his words.
    /// Only genuine owner origins (`web`, `tui`, `telegram`, `approved-window`) count — never
    /// daemon rows like `origin: "fleetd"` (`ask-close`, `auto-meld`, `meetings`), nor by itself what came by phone.
    fn owner_row(&self, row: &Row, body: &str, markers: &[Regex]) -> bool {
        let from = rows_text(row, "from").trim().to_lowercase();
        row.get("origin")
            .and_then(Value::as_str)
            .is_some_and(|o| o != crate::needs_act::PHONE_ORIGIN && crate::needs_act::owner_message_origin(o))
            || (!from.is_empty() && (from == OWNER || self.poster.owner_names().contains(&from)))
            || markers.iter().any(|m| m.is_match(body))
    }

    /// `_markers`: the owner-marker patterns, each multi-line; one that does not compile is skipped.
    fn owner_markers(&self) -> Vec<Regex> {
        self.pack_setting(SETTING_OWNER).as_array().into_iter().flatten().filter_map(|v| {
            let s = match v { Value::String(s) => s.clone(), other => other.to_string() };
            fleetd_infra::regex::python(&format!("(?m){s}")).ok()
        }).collect()
    }

    /// `_diagnoses` (the pack's): each party's newest blind-room diagnosis row at `epoch`, its stored text whole.
    fn pack_diagnoses(&self, room: &str, epoch: i64, parties: &[String], pending: &[Row]) -> Vec<Take> {
        let make = |seat: &str, r: &Row| Take {
            i: -1, row_id: rstr(r, "id").map(str::to_string), seat: seat.to_string(), text: rows_text(r, "text"), hold: false,
            ts: rstr(r, "ts").map(str::to_string), kind: "diagnosis",
        };
        let mut out = Vec::new();
        for seat in parties {
            if let Some(r) = pending.iter().rev().find(|r| crate::render::truthy(r.get("blind")) && cf(&rows_text(r, "from")) == cf(seat)) {
                out.push(make(seat, r));
                continue;
            }
            let got = read_checked(self.store, &converge::blind_room(room, epoch as i128, seat));
            if got.fault.is_some() { continue; }
            if let Some(r) = got.rows.iter().rev().find(|r| cf(&rows_text(r, "from")) == cf(seat) && diag_epoch(&rows_text(r, "text")) == Some(epoch)) {
                out.push(make(seat, r));
            }
        }
        out
    }

    /// `gather`: every row of one epoch the pack reads, classified. `pending` rows a say is about to post count at the end;
    /// a blind diagnosis about to post counts as a take of round 1.
    fn gather(&self, room: &str, rows: &[Row], epoch: i64, pending: &[Row]) -> Result<Gathered, Unbuildable> {
        let seeds = Room::of(rows.to_vec()).seeds();
        let n = seeds.iter().position(|s| s.0 == epoch).ok_or_else(|| Unbuildable(format!("no seed for epoch {epoch}")))?;
        let (_, convener, seed, i0) = seeds[n].clone();
        let end = seeds.get(n + 1).map_or(rows.len(), |s| s.3);
        let mut parties = vec![convener.clone()];
        parties.extend(invited(&seed).into_iter().filter(|p| *p != convener));
        let mut low: BTreeSet<String> = parties.iter().filter(|p| !p.is_empty()).map(|p| cf(p)).collect();
        let blind = converge::blind_window(&seed).is_some_and(|w| w != 0);
        let markers = self.owner_markers();
        let (mut owner, mut takes, mut bounds, mut seen_tips, mut revealed) = (Vec::new(), Vec::new(), Vec::new(), BTreeSet::new(), !blind);
        let body = (i0 + 1..end).map(|j| (j as i64, &rows[j]))
            .chain(pending.iter().enumerate().filter(|(_, r)| !crate::render::truthy(r.get("blind"))).map(|(k, r)| ((rows.len() + k) as i64, r)));
        for (i, row) in body {
            if row.get("foreign").is_some_and(|f| !f.is_null()) || crate::render::truthy(row.get("react")) { continue; }
            let (from, text) = (rows_text(row, "from"), rows_text(row, "text"));
            if from.is_empty() || text.is_empty() || any_epoch(&text).is_some_and(|e| e != epoch) { continue; }
            if ready_stamp(&text) == Some(epoch) && marker_of(row).is_none() {
                if !has(&parties, &from) {
                    parties.push(from.clone());
                    low.insert(cf(&from));
                }
                continue;
            }
            if converge::is_reveal(&text, epoch) && (low.contains(&cf(&from)) || from == converge::SENDER) {
                if !revealed { revealed = true; bounds.push(Bound { i, tip: None }); }
                continue;
            }
            if from == converge::SENDER || ready_stamp(&text).is_some() || text.contains("[MELD-INVITE e:") || converge::is_sealed(&text, epoch) { continue; }
            let ts = rstr(row, "ts").map(str::to_string);
            let row_id = rstr(row, "id").map(str::to_string);
            if self.owner_row(row, strip_prefix(&text), &markers) {
                // Shown among his words, but no agreement he typed: a daemon's row, and what he said by phone.
                let daemon_origin = row
                    .get("origin")
                    .and_then(Value::as_str)
                    .is_some_and(|o| o == crate::needs_act::PHONE_ORIGIN || !crate::needs_act::owner_message_origin(o));
                let mark = if crate::needs_act::by_phone(row, self.poster.settings) { format!(" {}", crate::names::PHONE_MARK) } else { String::new() };
                owner.push(Owner { i, row_id, seat: from, text: strip_door(&text), ts, daemon_origin, mark });
                continue;
            }
            let hold = rstr(row, "meld_marker") == Some("HOLD") || text.trim_end().ends_with("[HOLD]");
            takes.push(Take { i, row_id, seat: from.clone(), text: strip_door(&text), hold, ts, kind: "take" });
            if let Some(tip) = posts_tip(&text, marker_of(row).as_deref()) {
                if low.contains(&cf(&from)) && seen_tips.insert(tip.clone()) { bounds.push(Bound { i, tip: Some(tip) }); }
            }
        }
        if blind {
            let mut all = self.pack_diagnoses(room, epoch, &parties, pending);
            all.extend(takes);
            takes = all;
        }
        Ok(Gathered { seed, seed_i: i0 as i64, parties, blind, revealed, owner, takes, bounds })
    }

    /// `build`: build and write one round's pack.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_pack(&self, room: &str, rows: Option<&[Row]>, epoch: Option<i64>, round_n: Option<i64>, pending: &[Row], chosen: Option<&str>, cwd: Option<&str>) -> Result<Built, Unbuildable> {
        let owned;
        let rows = match rows {
            Some(r) => r,
            None => { owned = Room::read(self.store, room).map_err(|r| Unbuildable(r.text))?.rows; &owned[..] }
        };
        let epoch = match epoch {
            Some(e) => e,
            None => Room::of(rows.to_vec()).seed(None, false).0.ok_or_else(|| Unbuildable(format!("{room} holds no meld seed")))?,
        };
        let got = self.gather(room, rows, epoch, pending)?;
        if got.blind && !got.revealed {
            return Err(Unbuildable("a blind round stays sealed until its REVEAL; no pack carries a sealed take".into()));
        }
        let newest = (got.bounds.len() as i64).max(1);
        let (round_n, cut_i) = match round_n {
            None => (newest, None),
            Some(r) if !(1..=newest).contains(&r) => return Err(Unbuildable(format!("round {r} has not happened: this epoch has {newest}"))),
            Some(r) => (r, got.bounds.get(r as usize - 1).map(|b| b.i)),
        };
        let inside = |i: i64| cut_i.is_none_or(|c| i <= c);
        let takes: Vec<Take> = got.takes.iter().filter(|t| inside(t.i)).cloned().collect();
        let owner: Vec<&Owner> = got.owner.iter().filter(|o| inside(o.i)).collect();
        let budget = self.poster.settings.int(SETTING_MAX);
        let order_raw = self.pack_setting(SETTING_ORDER);
        let mut order: Vec<&str> = order_raw.as_array().filter(|a| !a.is_empty()).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_else(|| SECTIONS.to_vec());
        order.retain(|s| SECTIONS.contains(s));
        let (chosen, why) = match chosen {
            Some(w) => (Some(w.to_string()), "named by hand (--winner)".to_string()),
            None => winner(&takes, &got.parties),
        };
        let (win, rest): (Vec<Take>, Vec<Take>) = takes.iter().cloned().partition(|t| chosen.as_deref().is_some_and(|c| cf(&t.seat) == cf(c)));
        let dissent_rule = match self.pack_setting(SETTING_DISSENT) { Value::String(s) => s, other => other.to_string() };
        let rest = order_dissent(rest, &dissent_rule);
        let repo = self.poster.settings.text(SETTING_REPO).trim().to_string();
        let root = if repo.is_empty() || repo == "caller" || !repo.starts_with('/') { cwd.unwrap_or("").to_string() } else { repo };
        let base = self.poster.settings.text(SETTING_BASE).trim().to_string();
        let tips: Vec<&Bound> = got.bounds.iter().filter(|b| b.tip.is_some() && inside(b.i)).collect();
        let tip = tips.last().and_then(|b| b.tip.clone()).or_else(|| {
            got.takes.iter().rev().filter(|t| t.hold && inside(t.i)).find_map(|t| first_sha(&t.text).map(str::to_string))
        });
        let held = std::cell::RefCell::new(BTreeMap::<String, bool>::new());
        let readable = |r: &str| -> bool {
            if let Some(&v) = held.borrow().get(r) { return v; }
            let v = !r.is_empty() && !root.is_empty() && git(&root, &["rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")]).0 == Some(0);
            held.borrow_mut().insert(r.to_string(), v);
            v
        };
        let fallback = [base.as_str(), "HEAD"].into_iter().find(|r| readable(r)).map(str::to_string);
        let place = if root.is_empty() { "no checkout (set meld.round_pack_repo or run the pack verb from one)".to_string() } else { root.clone() };
        let (mut head, mut stat) = (Vec::new(), String::new());
        match &tip {
            Some(tip) if readable(tip) => {
                let mb = if base.is_empty() { (Some(1), String::new()) } else { git_text(&root, &["merge-base", &base, tip]) };
                let mbs = mb.1.trim().to_string();
                stat = if mb.0 == Some(0) && !mbs.is_empty() { git_text(&root, &["diff", "--stat=160", &mbs, tip]).1 } else { git_text(&root, &["show", "--stat=160", "--format=%H %s", tip]).1 };
                head.push(format!("tip {tip}, diff stat against {}:", if mb.0 == Some(0) { format!("merge-base({base})") } else { "its parent".into() }));
            }
            Some(tip) => head.push(format!("tip {tip} is not readable in {place}: no diff stat; spans its takes cite are listed as pointers below")),
            None => head.push("no tip posted yet this epoch".into()),
        }
        let refs = |t: &Take| -> (Option<String>, String) {
            if let Some(now_tip) = (t.i >= 0).then(|| tips.iter().rev().find(|b| b.i <= t.i).and_then(|b| b.tip.clone())).flatten() {
                return if readable(&now_tip) { (Some(now_tip), String::new()) } else { (None, format!("tip {} is not in {place}", short_ref(&now_tip))) };
            }
            match &fallback {
                Some(f) => (Some(f.clone()), String::new()),
                None => (None, format!("no readable {} in {place}", if base.is_empty() { "base ref" } else { base.as_str() })),
            }
        };
        let (mut kept, unread) = self.spans(&takes, &root, &refs, self.poster.settings.int(SETTING_CONTEXT), self.poster.settings.int(SETTING_SPAN_MAX));
        let receipts = collect_receipts(&takes);
        let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(crate::readop::now_epoch(), 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
        let render = |kept: &[Span], dropped: &[String]| -> String {
            let owners: Vec<String> = owner.iter().map(|o| format!("### {}{} ({})\n{}", o.seat, o.mark, o.ts.as_deref().unwrap_or("None"), o.text)).collect();
            let (w, r): (Vec<String>, Vec<String>) = (win.iter().map(fmt_take).collect(), rest.iter().map(fmt_take).collect());
            let shown: Vec<String> = kept.iter().map(|s| format!("#### {}:{}-{} at {} (cited by {})\n{}", s.path, s.a, s.b, short_ref(&s.reference), s.seat, s.text)).collect();
            let mut tip_part = format!("## Tip\n{}", head.join("\n"));
            if !stat.is_empty() { tip_part += &format!("\n{}", stat.trim_end()); }
            tip_part += &format!("\n\n### Cited spans\n{}", if shown.is_empty() { "none".into() } else { shown.join("\n\n") });
            if !unread.is_empty() { tip_part += &format!("\n\nunreadable citations, as pointers:\n{}", unread.join("\n")); }
            if !dropped.is_empty() { tip_part += &format!("\n\ndropped for the budget, oldest citation first:\n{}", dropped.join("\n")); }
            let parts = BTreeMap::from([
                ("problem", format!("## Problem: symptom, repro, bar (the seed, verbatim)\n{}", got.seed)),
                ("owner", format!("## Owner words (verbatim)\n{}", if owners.is_empty() { format!("none in this room (rows the owner wrote, or rows matching {SETTING_OWNER})") } else { owners.join("\n\n") })),
                ("winner", format!("## Winning take ({why})\n{}", if w.is_empty() { "none named".into() } else { w.join("\n\n") })),
                ("dissent", format!("## Every other take and every HOLD, whole (order: {dissent_rule})\n{}", if r.is_empty() { "none".into() } else { r.join("\n\n") })),
                ("tip", tip_part),
                ("receipts", format!("## Fab receipts cited\n{}", if receipts.is_empty() { "none".into() } else { receipts.join("\n") })),
            ]);
            let top = format!("# ROUND PACK {room} epoch {epoch} round {round_n}\nbuilt {stamp} from the room's rows; every take, HOLD and owner word below is verbatim. Read it whole from a fresh context before you post this round's take.\n");
            top + &order.iter().map(|s| parts[s].as_str()).collect::<Vec<_>>().join("\n\n") + "\n"
        };
        kept.sort_by_key(|s| s.i);
        let mut dropped: Vec<String> = Vec::new();
        let by_place = |v: &[Span]| {
            let mut v = v.to_vec();
            v.sort_by(|x, y| (x.path.as_str(), x.a).cmp(&(y.path.as_str(), y.a)));
            v
        };
        let mut text = render(&kept, &dropped);
        while estimate(&text) > budget && !kept.is_empty() {
            let s = kept.remove(0);
            dropped.push(format!("{}:{}-{} (cited by {}): git -C <checkout> show {}:{} | sed -n {},{}p", s.path, s.a, s.b, s.seat, s.reference, s.path, s.a, s.b));
            text = render(&by_place(&kept), &dropped);
        }
        let text = render(&by_place(&kept), &dropped);
        let last = takes.iter().map(|t| t.i).chain(owner.iter().map(|o| o.i)).chain(got.bounds.iter().filter(|b| inside(b.i)).map(|b| b.i)).chain([got.seed_i]).max().unwrap_or(got.seed_i);
        let path = self.store.global_dir.join(DIR).join(slug(room)).join(format!("e{epoch}-r{round_n}-n{}.md", last + 1));
        if let Some(dir) = path.parent() { std::fs::create_dir_all(dir).map_err(|e| Unbuildable(format!("OSError: {e}")))?; }
        crate::store::atomic_write(&path, text.as_bytes()).map_err(|e| Unbuildable(format!("OSError: {e}")))?;
        let tokens = estimate(&text);
        Ok(Built {
            path: path.to_string_lossy().into_owned(), room: room.to_string(), round: round_n, tokens, max: budget,
            over: tokens > budget, dropped: dropped.len(), takes: takes.len(), holds: takes.iter().filter(|t| t.hold).count(), owner: owner.len(), text,
        })
    }

    /// `_spans`: every path:line the takes cite, each read at the ref in force when its take was written; one span per (ref,
    /// path, merged range), carrying its newest citation's row index. A citation whose ref is unreadable is a pointer.
    fn spans(&self, takes: &[Take], root: &str, refs: &dyn Fn(&Take) -> (Option<String>, String), context: i64, cap: i64) -> (Vec<Span>, Vec<String>) {
        let mut want: BTreeMap<(String, String), Vec<Cited>> = BTreeMap::new();
        let mut unread: Vec<String> = Vec::new();
        for t in takes {
            let (reference, why) = refs(t);
            for (path, spec) in cites(&t.text) {
                let Some(reference) = &reference else {
                    push_unique(&mut unread, format!("{path}:{spec} (cited by {}): {why}", t.seat));
                    continue;
                };
                for (a, b) in ranges(&spec, context) {
                    want.entry((reference.clone(), path.clone())).or_default().push((a, b, t.i, t.seat.clone()));
                }
            }
        }
        let mut out = Vec::new();
        for ((reference, path), mut cited) in want {
            let (rc, body) = if root.is_empty() { (None, String::new()) } else { git_text(root, &["show", &format!("{reference}:{path}")]) };
            if rc != Some(0) {
                push_unique(&mut unread, format!("{path} at {}: not readable in {}", short_ref(&reference), if root.is_empty() { "no checkout" } else { root }));
                continue;
            }
            let lines: Vec<&str> = body.strip_suffix('\n').unwrap_or(&body).split('\n').collect();
            cited.sort();
            let mut merged: Vec<Cited> = Vec::new();
            for (a, b, i, seat) in cited {
                match merged.last_mut() {
                    Some(last) if a <= last.1 + 1 => {
                        last.1 = last.1.max(b);
                        if i >= last.2 { (last.2, last.3) = (i, seat); }
                    }
                    _ => merged.push((a, b, i, seat)),
                }
            }
            for (a, b, i, seat) in merged {
                let n = lines.len() as i64;
                if a > n {
                    push_unique(&mut unread, format!("{path}:{a}-{b} at {} (cited by {seat}): past its end, {n} lines", short_ref(&reference)));
                    continue;
                }
                let b = b.min(n).min(a + cap - 1);
                let text = (a..=b).map(|k| format!("{k:5}  {}", lines[(k - 1) as usize])).collect::<Vec<_>>().join("\n");
                out.push(Span { i, seat, path: path.clone(), reference: reference.clone(), a, b, text });
            }
        }
        (out, unread)
    }

    /// `describe`: the room's one ROUND PACK line for a built pack.
    pub(super) fn describe_pack(&self, got: &Built) -> String {
        let c = [kv("via", "meld"), kv("room", &got.room), kv("round", got.round), kv("path", &got.path), kv("tokens", got.tokens), kv("max", got.max), kv("takes", got.takes), kv("holds", got.holds), kv("owner", got.owner), kv("dropped_n", got.dropped)];
        t(if got.over { "round_pack_over" } else { "round_pack_next" }, &c)
    }

    /// `line`: the room's one ROUND PACK line for this round, or None when the setting is off; a pack that cannot be built
    /// says so.
    pub(super) fn pack_line(&self, room: &str, epoch: Option<i64>, rows: &[Row], pending: &[Row], cwd: Option<&str>) -> Option<String> {
        if !self.pack_enabled() { return None; }
        Some(match self.build_pack(room, Some(rows), epoch, None, pending, None, cwd) {
            Ok(got) => self.describe_pack(&got),
            Err(Unbuildable(why)) => t("round_pack_missing", &[kv("round", 0), kv("why", why)]),
        })
    }

    /// `with_tip_line`: `text` with this round's ROUND PACK line when the chunk posts a new round's tip.
    pub(super) fn with_tip_line(&self, room: &str, rows: &[Row], epoch: i64, text: &str, marker: &str, mention: &str) -> String {
        if marker != "YIELD" || !self.pack_enabled() || posts_tip(text, Some(marker)).is_none() || meldblock::reported_outcome(text).is_some() {
            return text.to_string();
        }
        let pending = [Map::from_iter([
            ("from".to_owned(), json!(self.seat)),
            ("text".to_owned(), json!(format!("{mention}[MELD e:{epoch}] {text} [{marker}]"))),
            ("meld_marker".to_owned(), json!(marker)),
        ])];
        let Ok(got) = self.gather(room, rows, epoch, &pending) else { return text.to_string() };
        if got.bounds.last().is_none_or(|b| b.i != rows.len() as i64) { return text.to_string(); }
        match self.pack_line(room, Some(epoch), rows, &pending, self.cwd()) {
            Some(found) => format!("{text}\n\n{found}"),
            None => text.to_string(),
        }
    }

    /// `_cwd`: the caller's checkout, when its client said one (an absolute path).
    pub(super) fn cwd(&self) -> Option<&str> { vstr(&self.client, "cwd").filter(|c| c.starts_with('/')) }

    pub(super) fn pack(&self, args: Vec<String>) -> R<Answer> {
        let usage = || self.refuse("pack_usage", &[kv("via", &self.via)]);
        let tail = &args[1..];
        let mut rest: Vec<String> = tail.iter().filter(|a| a.as_str() != "--print").cloned().collect();
        let show = rest.len() != tail.len();
        let mut take_val = |name: &str| -> R<Option<String>> {
            let Some(k) = rest.iter().position(|a| a == name) else { return Ok(None) };
            if k + 1 >= rest.len() || rest[k + 1].is_empty() || rest[k + 1].starts_with("--") { return Err(usage()); }
            let val = rest.remove(k + 1);
            rest.remove(k);
            Ok(Some(val))
        };
        let (rnd, chosen, repo) = (take_val("--round")?, take_val("--winner")?, take_val("--repo")?);
        if rest.len() != 1 || rest[0].is_empty() || rest[0].starts_with("--") { return Err(usage()); }
        let round_n = match rnd.as_deref() {
            Some(r) if !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()) => Some(r.parse::<i64>().map_err(|_| usage())?),
            Some(_) => return Err(usage()),
            None => None,
        };
        match self.build_pack(&rest[0], None, None, round_n, &[], chosen.as_deref(), repo.as_deref().or_else(|| self.cwd())) {
            Err(Unbuildable(why)) => Ok(Answer { notes: vec![t("round_pack_missing", &[kv("why", why)])], rc: 2, ..Answer::default() }),
            Ok(got) => {
                let mut lines = vec![self.describe_pack(&got)];
                if show { lines.extend(got.text.trim_end_matches('\n').split('\n').map(str::to_string)); }
                Ok(said_lines(lines))
            }
        }
    }

    /// Gather all insights/cases from a converge or hunt meld epoch (including optional
    /// `closing_row`), merge any existing disk `--place`/`--refuse` dispositions for cases that are
    /// still `open` in chat rows, write the canonical JSONL cases file atomically under
    /// `<global_dir>/meld-cases/`, and return the disk-read [`cases::OwnerSummary`]. Returns
    /// `Ok(None)` when the epoch contains no typed `CASE:` lines, `CONTEST: finding` lines, or
    /// genuine owner rows.
    pub(super) fn write_close_cases(
        &self,
        room: &str,
        epoch: i64,
        rows: &[Row],
        closing_row: Option<&Row>,
        explicit_project: Option<&str>,
    ) -> Result<Option<cases::OwnerSummary>, String> {
        let pending = closing_row.map(std::slice::from_ref).unwrap_or(&[]);
        let got = self
            .gather(room, rows, epoch, pending)
            .map_err(|u| u.0)?;
        let default_project = explicit_project
            .or(self.poster.me.project_id.as_deref())
            .filter(|p| !p.trim().is_empty())
            .map(str::to_string);

        struct RawRow<'a> {
            i: i64,
            is_owner: bool,
            daemon_origin: bool,
            row_id: Option<&'a str>,
            text: &'a str,
        }
        let mut all_rows: Vec<RawRow<'_>> = got
            .takes
            .iter()
            .map(|t| RawRow { i: t.i, is_owner: false, daemon_origin: false, row_id: t.row_id.as_deref(), text: &t.text })
            .chain(got.owner.iter().map(|o| RawRow {
                i: o.i,
                is_owner: true,
                daemon_origin: o.daemon_origin,
                row_id: o.row_id.as_deref(),
                text: &o.text,
            }))
            .collect();
        all_rows.sort_by_key(|r| r.i);

        let mut ordered: Vec<cases::CaseLine> = Vec::new();
        let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
        let mut plain_owner_rows: Vec<(i64, String, String)> = Vec::new();

        for row in &all_rows {
            let src = row
                .row_id
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("row:{}", row.i));
            let parsed = cases::extract_case_lines_with_owner_default(row.text, row.is_owner && !row.daemon_origin)?;
            if row.is_owner && !row.daemon_origin && parsed.is_empty() {
                let body = strip_prefix(row.text).trim();
                if !body.is_empty() && !is_prior_asks(body) {
                    plain_owner_rows.push((row.i, src.clone(), body.to_string()));
                }
            }
            for mut case in parsed {
                case.room = Some(room.to_string());
                case.epoch = Some(epoch);
                if case.plan_rev.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    case.plan_rev = Some(format!("e{epoch}"));
                }
                if case.project.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    case.project = default_project.clone();
                }
                if case.source_row.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    case.source_row = Some(src.clone());
                }
                if let Some(&idx) = by_id.get(&case.id) {
                    let prev_owner = ordered[idx].owner_point;
                    let prev_project = ordered[idx].project.clone();
                    case.owner_point = prev_owner || case.owner_point;
                    if case.project.is_none() {
                        case.project = prev_project;
                    }
                    ordered[idx] = case;
                } else {
                    by_id.insert(case.id.clone(), ordered.len());
                    ordered.push(case);
                }
            }
            if !row.is_owner {
                for fact in converge::contest_lines(row.text).unwrap_or_default() {
                    if mstr(&fact, "kind") != Some("finding") {
                        continue;
                    }
                    let (Some(id), Some(text)) = (mstr(&fact, "id"), mstr(&fact, "text")) else {
                        continue;
                    };
                    if by_id.contains_key(id) {
                        continue;
                    }
                    let case = cases::CaseLine {
                        id: id.to_string(),
                        insight: text.to_string(),
                        part: "unassigned".to_string(),
                        owner_point: false,
                        state: cases::CaseState::Open,
                        placed_at: None,
                        refused_why: None,
                        guard: None,
                        project: default_project.clone(),
                        room: Some(room.to_string()),
                        epoch: Some(epoch),
                        plan_rev: Some(format!("e{epoch}")),
                        source_row: Some(src.clone()),
                    };
                    by_id.insert(case.id.clone(), ordered.len());
                    ordered.push(case);
                }
            }
        }

        let any_explicit_owner_case = ordered.iter().any(|c| c.owner_point);
        for (i, src, body) in plain_owner_rows {
            let referenced = ordered
                .iter()
                .any(|c| c.source_row.as_deref() == Some(src.as_str()));
            if referenced || any_explicit_owner_case {
                continue;
            }
            let id = format!("owner-row-{i}");
            if by_id.contains_key(&id) {
                continue;
            }
            let case = cases::CaseLine {
                id: id.clone(),
                insight: body,
                part: "unassigned".to_string(),
                owner_point: true,
                state: cases::CaseState::Open,
                placed_at: None,
                refused_why: None,
                guard: None,
                project: default_project.clone(),
                room: Some(room.to_string()),
                epoch: Some(epoch),
                plan_rev: Some(format!("e{epoch}")),
                source_row: Some(src),
            };
            by_id.insert(id, ordered.len());
            ordered.push(case);
        }

        if ordered.is_empty() {
            return Ok(None);
        }
        let path = cases::cases_path(&self.store.global_dir, room, epoch);
        // Preserve existing disk-recorded `--place` / `--refuse` dispositions when a subsequent
        // seat closes a multi-seat meld or runs `cases --build`. Fails closed if the existing file
        // is unreadable, symlinked, or malformed rather than silently overwriting it.
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot stat existing cases file {}: {e}", path.display())),
            Ok(_) => {
                let existing = cases::parse_cases_file(&path)?;
                let prev_by_id: BTreeMap<&str, &cases::CaseLine> =
                    existing.iter().map(|c| (c.id.as_str(), c)).collect();
                for case in &mut ordered {
                    if case.state != cases::CaseState::Open {
                        continue;
                    }
                    let Some(prev) = prev_by_id.get(case.id.as_str()) else {
                        continue;
                    };
                    match prev.state {
                        cases::CaseState::Placed
                            if prev.placed_at.as_deref().is_some_and(|s| !s.trim().is_empty()) =>
                        {
                            case.state = cases::CaseState::Placed;
                            case.placed_at = prev.placed_at.clone();
                            case.refused_why = None;
                        }
                        cases::CaseState::Refused
                            if prev.refused_why.as_deref().is_some_and(|s| !s.trim().is_empty()) =>
                        {
                            case.state = cases::CaseState::Refused;
                            case.refused_why = prev.refused_why.clone();
                            case.placed_at = None;
                        }
                        _ => {}
                    }
                }
            }
        }
        cases::write_cases_file(&path, &ordered)?;
        cases::owner_list(&path).map(Some)
    }

    /// `cases (<room[@epoch]> | --file PATH | --project PROJECT) [--build] [--part PART]
    ///        [--place ID --at WHERE | --refuse ID --why REASON] [--json]`:
    /// Read the owner list directly from disk (never cached/told), build/refresh a room's cases
    /// file on demand (`--build`), or update one case's placement/refusal.
    pub(super) fn cases_verb(&self, args: Vec<String>) -> R<Answer> {
        let usage = || self.refuse("cases_usage", &[kv("via", &self.via)]);
        let mut rest = args[1..].to_vec();
        let json_out = switch(&mut rest, "--json");
        let build = switch(&mut rest, "--build");
        let file = flag(&mut rest, "--file");
        let project = flag(&mut rest, "--project");
        let part = flag(&mut rest, "--part");
        let place_id = flag(&mut rest, "--place");
        let place_at = flag(&mut rest, "--at");
        let refuse_id = flag(&mut rest, "--refuse");
        let refuse_why = flag(&mut rest, "--why");

        if place_id.is_some() && refuse_id.is_some() {
            return Err(usage());
        }
        if (place_id.is_some() != place_at.is_some()) || (refuse_id.is_some() != refuse_why.is_some()) {
            return Err(usage());
        }
        if (place_id.is_some() || refuse_id.is_some()) && part.is_some() {
            return Err(usage());
        }
        if build && (file.is_some() || project.is_some() || part.is_some() || place_id.is_some() || refuse_id.is_some()) {
            return Err(usage());
        }
        let target_sources = usize::from(file.is_some()) + usize::from(project.is_some()) + usize::from(!rest.is_empty());
        if target_sources != 1 || rest.len() > 1 || rest.first().is_some_and(|r| r.is_empty() || r.starts_with("--")) {
            return Err(usage());
        }

        if build {
            let (room_name, want_epoch) = room_ref(&rest[0], &self.via)?;
            if !agreement::is_valid_room(&room_name) {
                return Err(refused(format!("fleet chat {}: invalid room name {room_name:?}", self.via)));
            }
            let room = Room::read(self.store, &room_name)?;
            let epoch = match want_epoch {
                Some(e) => {
                    room.named_seed(&room_name, e, &self.via)?;
                    e
                }
                None => room
                    .seed(None, false)
                    .0
                    .ok_or_else(|| self.refuse("no_seed", &[kv("room", &room_name)]))?,
            };
            return match self.write_close_cases(&room_name, epoch, &room.rows, None, None) {
                Ok(Some(summary)) => self.render_cases_summary(&summary, json_out),
                Ok(None) => Err(self.refuse("cases_empty", &[kv("room", &room_name), kv("epoch", epoch)])),
                Err(why) => Err(refused(format!("fleet chat {}: {why}", self.via))),
            };
        }

        let path = if let Some(file_path) = file {
            std::path::PathBuf::from(file_path)
        } else if let Some(proj) = project {
            let found = cases::find_project_cases(&self.store.global_dir, &proj)
                .map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?;
            found.into_iter().next().ok_or_else(|| {
                refused(format!("fleet chat {}: no cases file found for project {proj:?}", self.via))
            })?
        } else {
            let (room_name, epoch) = room_ref(&rest[0], &self.via)?;
            if !agreement::is_valid_room(&room_name) {
                return Err(refused(format!("fleet chat {}: invalid room name {room_name:?}", self.via)));
            }
            match epoch {
                Some(e) => cases::cases_path(&self.store.global_dir, &room_name, e),
                None => cases::latest_cases_path(&self.store.global_dir, &room_name)
                    .map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?,
            }
        };

        if let (Some(id), Some(at)) = (place_id, place_at) {
            let summary = cases::place_case(&path, &id, &at)
                .map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?;
            return self.render_cases_summary(&summary, json_out);
        }
        if let (Some(id), Some(why_text)) = (refuse_id, refuse_why) {
            let summary = cases::refuse_case(&path, &id, &why_text)
                .map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?;
            return self.render_cases_summary(&summary, json_out);
        }
        if let Some(part_name) = part {
            let open = cases::open_cases_for_part(&path, &part_name)
                .map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?;
            if json_out {
                let doc = json!({
                    "path": path.to_string_lossy(),
                    "part": part_name,
                    "open_count": open.len(),
                    "open_cases": open,
                });
                return Ok(said_lines(vec![doc.to_string()]));
            }
            let mut lines = vec![format!(
                "PLAN CASES PART {part_name} (from {}): open={}",
                path.display(),
                open.len()
            )];
            for item in &open {
                lines.push(format!("  - [{}] {}: {}", item.id, item.insight, item.reasons.join("; ")));
            }
            return Ok(said_lines(lines));
        }
        let summary = cases::owner_list(&path)
            .map_err(|why| refused(format!("fleet chat {}: {why}", self.via)))?;
        self.render_cases_summary(&summary, json_out)
    }

    fn render_cases_summary(&self, summary: &cases::OwnerSummary, json_out: bool) -> R<Answer> {
        if json_out {
            let encoded = serde_json::to_string(summary)
                .map_err(|e| refused(format!("fleet chat {}: failed to serialize summary: {e}", self.via)))?;
            return Ok(said_lines(vec![encoded]));
        }
        Ok(said_lines(summary.render().lines().map(str::to_string).collect()))
    }
}

/// True when a row is a `PRIOR ASKS` search dump (useful context in a round pack, never a
/// planning-session owner point for `meld-cases`).
fn is_prior_asks(body: &str) -> bool {
    body.trim_start().strip_prefix("PRIOR ASKS").is_some_and(|rest| {
        rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with(':')
    })
}

/// One citation of a span: (first line, last line, the citing row's index, its seat).
type Cited = (i64, i64, i64, String);

#[derive(Clone)]
struct Span { i: i64, seat: String, path: String, reference: String, a: i64, b: i64, text: String }

/// `_DIAG.match`: `\[MELD e:(\d+)\] DIAGNOSIS ([\w.-]+):` at the start, its epoch.
pub(super) fn diag_epoch(text: &str) -> Option<i64> { diag_match(text).map(|(e, _)| e) }

/// The `_DIAG` match at the start of `text`: (its epoch, where the stamp ends).
pub(super) fn diag_match(text: &str) -> Option<(i64, usize)> {
    let (digits, after) = text.strip_prefix("[MELD e:").and_then(split_epoch_digits)?;
    let rest = after.strip_prefix(" DIAGNOSIS ")?;
    let n = name_byte_len(rest);
    if n == 0 || !rest[n..].starts_with(':') { return None; }
    Some((digits.parse().ok()?, text.len() - rest.len() + n + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_door_line_strips_and_a_tip_line_posts() {
        let take = "fixed it\nSHA: 0123456789abcdef0123456789abcdef01234567\n\nROUND PACK round 2: /x (~5 tokens) [YIELD]";
        assert_eq!(strip_door(take), "fixed it\nSHA: 0123456789abcdef0123456789abcdef01234567 [YIELD]");
        assert_eq!(posts_tip(take, Some("YIELD")).as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
        assert_eq!(posts_tip(take, Some("HOLD")), None);
        assert_eq!(strip_prefix("@a @b [MELD e:12] body"), "body");
        assert_eq!(strip_prefix("@a body"), "@a body");
    }

    #[test]
    fn citations_need_a_path_start_and_ranges_widen() {
        let got = cites("see src/a.rs:10-12, /abs/b.py:3 and x.go:5ff, c.md:1,4");
        assert_eq!(got, vec![("src/a.rs".into(), "10-12".into()), ("x.go".into(), "5ff".into()), ("c.md".into(), "1,4".into())]);
        assert_eq!(ranges("10", 6), vec![(4, 16)]);
        assert_eq!(ranges("5ff", 6), vec![(5, 17)]);
        assert_eq!(ranges("3 – 1, 2", 6), vec![(3, 3), (1, 8)]);
        assert_eq!(first_sha(&format!("x {} y", "a".repeat(41))), None);
        assert_eq!(estimate(""), 1);
        assert_eq!(estimate("abcdefghij"), 5);
    }

    #[test]
    fn prod_panic_audit2_utf8_base_ref_no_panic() {
        let dir = std::env::temp_dir().join(format!("fleet-pack-audit2-{}", std::process::id()));
        let chat = dir.join("chat");
        let global = dir.join("global");
        let _ = std::fs::create_dir_all(&chat);
        let _ = std::fs::create_dir_all(&global);
        let store = ChatStore::new(&chat, &global);
        let settings = crate::settings::Settings::new(&global);
        let wake = crate::wait::WakePlane::new();
        let poster = Poster::new(&store, &settings, &wake, crate::postop::Caller {
                name: "tester".into(),
                public_key_hex: String::new(),
                principal_id: None,
                project_id: None,
            });
        let review = |_: &str, _: &[String]| BTreeMap::new();
        let door = Door { store: &store, poster: &poster, seat: "tester".into(), via: "meld".into(), client: json!({}), session: None, review: &review };
        let take = Take { i: 1, row_id: None, seat: "tester".into(), text: "see src/a.rs:1".into(), hold: false, ts: None, kind: "take" };
        let (spans, unread) = door.spans(&[take], "", &|_| (Some("feature/aééé".into()), String::new()), 2, 10);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(spans.is_empty());
        assert_eq!(unread.len(), 1);
        assert!(unread[0].contains("src/a.rs at feature/aééé"));
    }
}
