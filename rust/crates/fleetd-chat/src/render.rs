
use crate::delivery;
use crate::ownerclock::{OwnerClock, STAMP_MOST};
use crate::settings::Settings;
use crate::store::{dm_room, slug, today_utc_date, ChatStore, DM_PREFIX};
use serde_json::{Map, Value};
use std::collections::HashMap;
pub use fleetd_infra::json::truthy_opt as truthy;

pub type Row = Map<String, Value>;

/// read.py ID_SHOWN: the id characters a read prints beside a row's [n].
pub const ID_SHOWN: usize = 8;
/// read.py QUOTE_CHARS: a quoted parent's snippet budget.
const QUOTE_CHARS: usize = 72;
/// read.py ACK_NOTES_SHOWN.
const ACK_NOTES_SHOWN: usize = 3;
/// read.py FIELD_SEP.
const FIELD_SEP: char = '\u{1e}';
/// budget.py FULL_BYTES, FULL_LINES, HEAD_BYTES: what a harness shows whole.
pub const FULL_BYTES: usize = 10 * 1024;
pub const FULL_LINES: usize = 256;
pub const HEAD_BYTES: usize = 2 * 1024;

const MONTHS: [&str; 13] = ["???", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

pub use fleetd_infra::json::{py_repr, py_str};

/// `str(row.get(key) or default)`.
pub fn field(row: &Row, key: &str, default: &str) -> String {
    match row.get(key) {
        v if truthy(v) => py_str(v.unwrap()),
        _ => default.to_string(),
    }
}

pub use fleetd_infra::text::{is_format, launder};

/// redact.py _dsan over `str(value or default)`: a string is laundered, anything else prints as Python prints it.
fn dsan_field(row: &Row, key: &str, default: &str) -> String {
    match row.get(key) {
        Some(Value::String(s)) if !s.is_empty() => launder(s),
        v if truthy(v) => py_str(v.unwrap()),
        _ => default.to_string(),
    }
}

/// read.py _day_stamp: HH:MMZ for today's rows, "Mmm DD HH:MMZ" for another day, "--:--" when malformed. The console's page
/// reads this form out of a line (its chat.rs split_stamp) and draws the time itself; an agent reads crate::ownerclock's.
pub fn day_stamp(ts: &str) -> String {
    let chars: Vec<char> = ts.chars().collect();
    if chars.len() < 16 {
        return "--:--".into();
    }
    let hhmm: String = chars[11..16].iter().collect();
    let day: String = chars[..10].iter().collect();
    if day == today_utc_date() {
        return format!("{hhmm}Z");
    }
    let month = chars[5..7]
        .iter()
        .collect::<String>()
        .parse::<usize>()
        .ok()
        .filter(|m| (1..=12).contains(m))
        .unwrap_or(0);
    let dd: String = chars[8..10].iter().collect();
    format!("{} {dd} {hhmm}Z", MONTHS[month])
}

/// read.py display_note.
pub fn display_note(row: &Row) -> String {
    match row.get("display_from") {
        Some(Value::String(s)) if !s.is_empty() => format!(" [display: {}; advisory]", launder(s)),
        _ => String::new(),
    }
}

/// How an agent answers what a person said to it alone, None for every other row. No name of a person is an address: the lane is
/// his, and an answer finds it by the row.
pub(crate) fn way_back(row: &Row) -> Option<String> {
    let lane = row.get("foreign")?.get("channel")?.as_str()?;
    // Such a row opens a turn whose fence reads the text of `fleet chat reply` in quotes alone (fleetd-hooks outside_turn.rs).
    crate::store::is_person_lane(lane).then(|| answer_him(&field(row, "id", "ID"), false))
}

/// The command that answers row `id`, for the line that shows it. `any_words`: in the form that also takes an apostrophe.
pub(crate) fn answer_him(id: &str, any_words: bool) -> String {
    let id = launder(id);
    if any_words { return format!("answer him with this command, your text on the next lines, EOF alone on the last: fleet chat reply {id} <<'EOF'"); }
    format!("answer him with fleet chat reply {id} 'your answer'")
}

/// read.py foreign_note.
pub fn foreign_note(row: &Row) -> String {
    let value = row.get("foreign");
    if value.is_none_or(Value::is_null) && row.get("from").and_then(Value::as_str) != Some("room-relay") {
        return String::new();
    }
    let empty = Map::new();
    let value = value.and_then(Value::as_object).unwrap_or(&empty);
    let part = |k: &str, default: &str| launder(&field(value, k, default)).replace(']', ")");
    let set = |k: &str| value.get(k).is_some_and(|v| !v.is_null());
    if set("service") || set("channel") || set("remote_id") {
        let (service, channel, author) = (part("service", "?"), part("channel", "?"), part("author", "?"));
        let remote = part("remote_id", "");
        let remote = if remote.is_empty() { String::new() } else { format!(" ({remote})") };
        let answer = way_back(row).map(|way| format!("; {way}")).unwrap_or_default();
        return format!(" [foreign: {service}/{author} via {service}/{channel}{remote}; not a seat here{answer}]");
    }
    let who = format!("{}/{}", launder(&field(value, "fleet", "?")), launder(&field(value, "name", "?")));
    format!(" [foreign: {} via fab; not a seat here]", who.replace(']', ")"))
}

/// Where the owner wrote a row that came here from a shared room, and what he answered with it, in the words a room's own row
/// has for both: ` [in #general of library ↳Baker "the oven is hot"]`. Names and words of others, so it never stands before his.
pub fn shared_note(row: &Row) -> String {
    let Some(shared) = row.get("shared").and_then(Value::as_object) else { return String::new() };
    let part = |of: &Map<String, Value>, k: &str| launder(&field(of, k, "?")).replace(']', ")");
    let answers = shared.get("answers").and_then(Value::as_object).map(|a| format!(" \u{21b3}{} \"{}\"", part(a, "from"), snip(&part(a, "text")))).unwrap_or_default();
    format!("{SHARED_NOTE}{} of {}{answers}]", part(shared, "room"), part(shared, "project"))
}
/// How it begins.
pub const SHARED_NOTE: &str = " [in #";

pub fn shown(settings: &Settings, row: &Row) -> String {
    if !crate::members::let_in(settings, row) { return quoted(&crate::members::as_guest(row)); }
    let text = quoted(row);
    // What the line of rooms writes under a member's question itself: here his words stand alone in the row, for people read it too.
    let calls = row.get("to").and_then(Value::as_array).is_some_and(|to| !to.is_empty());
    // The row of a press says it itself (`owner_cards::PressChat`).
    let calls = calls && !text.contains(crate::members::MEMBER_MAY);
    match row.get("foreign").filter(|f| calls && f["service"] == "person" && f[fleetd_infra::outside::MEMBER] == true).and_then(|f| f["author"].as_str()) {
        Some(who) => format!("{text}\nOf {}: {}", fleetd_infra::outside::plain_name(who), crate::members::MEMBER_MAY),
        None => text,
    }
}

fn quoted(row: &Row) -> String {
    let text = field(row, "text", "");
    if text.is_empty() || !fleetd_infra::chat_lead::is_foreign(row) {
        return text;
    }
    each_line(&text, |_, line| if line.is_empty() { ">".to_owned() } else { format!("> {line}") })
}

/// `text` with each of its lines, wherever a terminal or a reader may break it, as `as_shown` has it; the number is how many
/// stand before it.
fn each_line(text: &str, as_shown: impl Fn(usize, &str) -> String) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let (mut rest, mut before) = (Some(text), 0);
    while let Some(chunk) = rest {
        // One line: up to its break, or to the end of the text.
        let end = chunk.find(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']).unwrap_or(chunk.len());
        let line = &chunk[..end];
        // Past the break: "\r\n" as one, each other break one character.
        let tail = &chunk[end..];
        let tail = if tail.starts_with("\r\n") { &tail[2..] } else { &tail[tail.chars().next().map_or(0, char::len_utf8)..] };
        if before > 0 { out.push('\n'); }
        out.push_str(&as_shown(before, line));
        before += 1;
        if tail.is_empty() { break; }
        rest = Some(tail);
    }
    out
}

/// What the line of rooms says under a person's question: who asks, what may be done on their word, how to answer
/// (fleetd-line `ASK`, `OUT`). It is one paragraph, the same under every question but for the name, and the command stands under it.
/// Said once a page, for an agent keeps all it reads: a later question whose paragraph stood above has only its name and its own
/// command, and the id of the row whose paragraph holds: a member may stand between two guests, and what he may ask for they may
/// not. By its id and by no name, for a guest calls himself what he likes. (the paragraph without the name, the row's text in short
/// for the id printed of that row), or None for a row that has no such paragraph.
pub fn said_above(settings: &Settings, row: &Row) -> Option<(String, impl Fn(&str) -> String)> {
    if row.get("from").and_then(Value::as_str) != Some(crate::post::RELAY) || !fleetd_infra::chat_lead::is_foreign(row) {
        return None;
    }
    let text = shown(settings, row);
    let at = text.rfind("\n> fleet chat post --room ")?;
    let (above, command) = (&text[..at], &text[at + 1..]);
    if command.split_once('\n').is_some_and(|(line, answer)| !line.ends_with(" <<'EOF'") || answer != "> your answer\n> EOF") { return None; }
    let (above, paragraph) = above.rsplit_once('\n')?;
    let who = row.get("foreign")?.get("author")?.as_str().filter(|w| !w.is_empty())?;
    let rest = paragraph.strip_prefix(&format!("> {who} "))?.to_owned();
    let below = format!(" above holds for {who} too, word for word. Your answer goes out by this command alone:\n{command}");
    let above = format!("{above}\n{SAID_UNDER}");
    Some((rest, move |id: &str| format!("{above}{id}{below}")))
}
const SAID_UNDER: &str = "> What stands under ";

/// One read's signature verdicts: the keyring and machine ledger read once (sig.py `reading()`).
pub struct Verifier<'a> {
    store: &'a ChatStore,
    ring: std::collections::BTreeMap<String, String>,
    machine: Result<std::collections::BTreeMap<String, String>, String>,
    aliases: std::sync::Arc<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>>,
    /// The clock every row of this read is stamped on, made at the first row; None prints `day_stamp`.
    clock: std::sync::OnceLock<Option<OwnerClock>>,
    /// The owner reads, no agent, and where: what a person of his console wrote stands in that person's words.
    owner: Option<OwnerAt>,
}

/// Where the owner reads. On his page a message is a box; at a terminal nothing but its look says whose line it is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OwnerAt { Page, Terminal }

impl<'a> Verifier<'a> {
    pub fn new(store: &'a ChatStore) -> Self {
        Self {
            store,
            ring: store.load_keyring(),
            machine: store.load_machine_key_states().map_err(|e| e.to_string()),
            aliases: crate::roster::load_alias_map(store),
            clock: std::sync::OnceLock::new(),
            owner: None,
        }
    }

    pub fn for_owner(self, owner: Option<OwnerAt>) -> Self { Self { owner, ..self } }

    /// A person's row in his own words, where it is the owner who reads: who, and what (`members::own_words`). At a terminal each
    /// line after the first is set in, so that none can stand as a line of Fleet's own, and no control character of his gets there.
    fn own_words(&self, row: &Row) -> Option<(String, String)> {
        let at = self.owner?;
        let (who, said) = crate::members::own_words(row)?;
        let set_in = |before: usize, line: &str| format!("{}{}", if before > 0 { "  " } else { "" }, launder(line));
        Some((launder(&who), if at == OwnerAt::Terminal { each_line(said, set_in) } else { said.to_owned() }))
    }

    /// The same verifier with its rows stamped in UTC (`day_stamp`), for a page that draws each time itself.
    pub fn in_utc(self) -> Self {
        Self { clock: None.into(), ..self }
    }

    fn clock(&self) -> Option<&OwnerClock> {
        self.clock.get_or_init(|| Some(OwnerClock::of(&self.store.settings()))).as_ref()
    }

    fn stamp(&self, ts: &str) -> String {
        self.clock().and_then(|c| c.stamp(ts)).unwrap_or_else(|| day_stamp(ts))
    }

    /// The time of a row another row answers: no age, since the line has one.
    fn when(&self, ts: &str) -> String {
        self.clock().and_then(|c| c.when(ts)).unwrap_or_else(|| day_stamp(ts))
    }

    /// sig.py verify: ("VERIFIED"|"UNSIGNED"|"BAD-SIG", detail).
    pub fn verify(&self, row: &Row) -> (String, Option<String>) {
        let value = Value::Object(row.clone());
        match &self.machine {
            Ok(states) => self.store.verify_row_value(&value, &self.ring, states, &self.aliases),
            Err(why) => {
                let (state, detail) = self.store.verify_row_value(&value, &self.ring, &Default::default(), &self.aliases);
                if state == "BAD-SIG" && detail.as_deref().is_some_and(|d| d.contains("no local profile")) {
                    let pk = row.get("ksig").and_then(|k| k.get("pk")).and_then(Value::as_str).unwrap_or("");
                    let short: String = pk.chars().take(16).collect();
                    return ("BAD-SIG".into(), Some(format!("key {short}: this machine's {why}")));
                }
                (state, detail)
            }
        }
    }

    /// read.py _transport_tag.
    pub fn tag(&self, row: &Row) -> String {
        let (state, detail) = self.verify(row);
        if state == "BAD-SIG" {
            return format!(" [BAD-SIG: {}]", launder(detail.as_deref().unwrap_or("")).replace(']', ")"));
        }
        if row.get("chain").is_some_and(|v| !v.is_null()) || state == "VERIFIED" {
            return String::new();
        }
        if (row.get("redacted").is_some_and(Value::is_object) || truthy(row.get("redacted_quote")))
            && !row.contains_key("ksig")
        {
            return String::new();
        }
        let actor = row.get("rc").and_then(|rc| rc.get("actor"));
        if row.get("foreign").is_none_or(Value::is_null) && actor.is_some_and(|a| a["sort"] == "service" && a["id"] == "fleet") {
            return String::new();
        }
        " [unsigned]".into()
    }
}

/// read.py ack_ids: the ids an ack row acks, in its order; empty for a row that is not an ack.
pub fn ack_ids(row: &Row) -> Vec<String> {
    let Some(Value::String(one)) = row.get("ack") else { return Vec::new() };
    if one.is_empty() {
        return Vec::new();
    }
    if let Some(Value::Array(many)) = row.get("acks") {
        let ids: Option<Vec<String>> =
            many.iter().map(|a| a.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect();
        if let Some(ids) = ids.filter(|ids| ids.first() == Some(one)) {
            return ids;
        }
    }
    vec![one.clone()]
}

fn folds(row: &Row) -> bool {
    !ack_ids(row).is_empty() && field(row, "ackstate", "done").to_lowercase() == "done"
}

/// read.py ack_runs: consecutive DONE acks from one sender form one run; every other row is a run of one.
pub fn ack_runs<'r>(pairs: &[(usize, &'r Row)]) -> Vec<Vec<(usize, &'r Row)>> {
    let mut runs: Vec<Vec<(usize, &Row)>> = Vec::new();
    let mut prev: Option<&Row> = None;
    for &(i, m) in pairs {
        let joins = prev.is_some_and(|p| !runs.is_empty() && folds(m) && folds(p) && p.get("from") == m.get("from"));
        if joins {
            runs.last_mut().unwrap().push((i, m));
        } else {
            runs.push(vec![(i, m)]);
        }
        prev = Some(m);
    }
    runs
}

/// The thread index of a room (read.py index_rows).
#[derive(Default)]
pub struct Index<'r> {
    by_id: HashMap<String, &'r Row>,
    by_key: HashMap<String, Vec<&'r Row>>,
    replies: HashMap<String, usize>,
}

fn rkey(m: &Row) -> String {
    format!("{}|{}", field(m, "ts", ""), field(m, "from", ""))
}

fn reply_field(v: &str) -> String {
    v.replace('\\', "\\\\").replace(FIELD_SEP, "\\x1e")
}

fn tkey(m: &Row) -> String {
    if truthy(m.get("id")) {
        return py_str(&m["id"]);
    }
    format!("{}{FIELD_SEP}{}", rkey(m), reply_field(&field(m, "text", "")))
}

fn is_reply(m: &Row) -> bool {
    !truthy(m.get("react")) && (truthy(m.get("reply_to")) || truthy(m.get("rts")))
}

impl<'r> Index<'r> {
    pub fn of(rows: &[&'r Row]) -> Self {
        let mut idx = Index::default();
        for &m in rows {
            if truthy(m.get("react")) {
                continue;
            }
            if truthy(m.get("id")) {
                idx.by_id.insert(py_str(&m["id"]), m);
            }
            idx.by_key.entry(rkey(m)).or_default().push(m);
        }
        for &m in rows {
            if let Some(p) = idx.parent_of(m) {
                *idx.replies.entry(tkey(p)).or_insert(0) += 1;
            }
        }
        idx
    }

    pub(crate) fn sparse(
        by_id: HashMap<String, &'r Row>,
        replies: HashMap<String, usize>,
    ) -> Self {
        Self { by_id, by_key: HashMap::new(), replies }
    }

    fn parent_of(&self, m: &Row) -> Option<&'r Row> {
        if !is_reply(m) {
            return None;
        }
        if truthy(m.get("reply_to")) {
            return self.by_id.get(&py_str(&m["reply_to"])).copied();
        }
        if !truthy(m.get("rts")) || !m.contains_key("rtext") {
            return None;
        }
        let key = format!("{}|{}", field(m, "rts", ""), field(m, "rfrom", ""));
        let want = m.get("rtext").cloned().unwrap_or(Value::Null);
        let hits: Vec<&Row> = self
            .by_key
            .get(&key)
            .into_iter()
            .flatten()
            .copied()
            .filter(|p| Value::String(field(p, "text", "")) == want)
            .collect();
        (hits.len() == 1).then(|| hits[0])
    }

    /// A visible reply (even a STOP) must not bring a held job with it as a quote. Check the actual parent,
    /// which can be outside the page, without changing the reply's own visibility or receipt.
    pub(crate) fn for_read(&self, row: &Row, later: Option<&crate::look::ForLater<'_>>) -> Option<&Self> {
        (!later.is_some_and(|kept| self.parent_of(row).is_some_and(|parent| kept.keeps(parent)))).then_some(self)
    }

    /// Who a reply answers and the start of what they said; `None` for a row that answers none.
    pub fn quote_of(&self, m: &Row, v: &Verifier) -> Option<(String, String)> {
        if !is_reply(m) {
            return None;
        }
        Some(match self.parent_of(m) {
            None => (field(m, "rfrom", "?"), "(parent rotated out)".into()),
            Some(p) => { let (who, said) = v.own_words(p).unwrap_or_else(|| (field(p, "from", "?"), quoted(p))); (who, snip(&said)) }
        })
    }
}

pub(crate) fn snip(text: &str) -> String {
    let s = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= QUOTE_CHARS {
        s
    } else {
        s.chars().take(QUOTE_CHARS - 1).collect::<String>() + "\u{2026}"
    }
}

/// The bytes of `text` that hold `row` as a read prints it, whole or by [`said_above`], after its [n] and id, at `text`'s start; a printed space may be a
/// wrapped line's end. The words must be the row's own to the last byte. Its stamp need only hold the row's own clock: the
/// age beside it, and whether it names the day, were true when the line was printed and may not be now.
pub fn printed(text: &[u8], row: &Row, v: &Verifier, idx: Option<&Index>) -> Option<usize> {
    printed_as(text, row, v, idx, None).or_else(|| {
        let (_, short) = said_above(&v.store.settings(), row)?;
        // Which row it names is the page's to say.
        text.windows(SAID_UNDER.len()).enumerate().filter(|(_, words)| *words == SAID_UNDER.as_bytes()).find_map(|(at, _)| {
            let id = text.get(at + SAID_UNDER.len()..)?.get(..ID_SHOWN).and_then(|id| std::str::from_utf8(id).ok()).filter(|id| is_row_id(id))?;
            printed_as(text, row, v, idx, Some(&short(id)))
        })
    })
}

fn printed_as(text: &[u8], row: &Row, v: &Verifier, idx: Option<&Index>, body: Option<&str>) -> Option<usize> {
    let ts = field(row, "ts", "");
    let (line, stamp) = (fmt(row, v, idx, body), v.stamp(&ts));
    let words = line.strip_prefix(stamp.as_str())?.as_bytes();
    let clock = v.clock().and_then(|c| c.clock(&ts)).unwrap_or(stamp);
    let same = |hay: &[u8], want: &[u8]| hay.len() >= want.len() && want.iter().zip(hay).all(|(&w, &g)| w == g || (w == b' ' && g == b'\n'));
    (clock.len()..=STAMP_MOST.min(text.len()))
        .find(|&n| same(&text[n..], words) && (0..=n - clock.len()).any(|i| same(&text[i..n], clock.as_bytes())))
        .map(|n| n + words.len())
}

pub use fleetd_infra::helperplaces::helper_short_id;

/// Sender label as wake, read and pending lines print it when `row` carries a non-empty `helper` field:
/// `<seat>/helper/<short-id>` (no whitespace or colons so wake-line parsers read it as one author token).
pub fn helper_sender_label(row: &Row) -> Option<String> {
    let helper = row
        .get("helper")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let seat = dsan_field(row, "from", "?");
    let short = helper_short_id(&seat, helper);
    Some(format!("{seat}/helper/{short}"))
}

pub fn helper_address(address: &str) -> Option<(String, String)> {
    let token = address.trim().trim_start_matches('@');
    let mut parts = token.split('/');
    let (Some(seat), Some(word), Some(id), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    if !word.eq_ignore_ascii_case("helper") || !crate::names::is_seat_token(seat) || !delivery::valid_helper_id(id) {
        return None;
    }
    Some((seat.to_owned(), id.to_owned()))
}

/// read.py _fmt: one row, rendered. `idx` renders the one-level thread; `body` prints in place of the text.
pub fn fmt(m: &Row, v: &Verifier, idx: Option<&Index>, body: Option<&str>) -> String {
    let stamp = v.stamp(&field(m, "ts", ""));
    let words = if truthy(m.get(crate::ownerproof::FIELD)) {
        format!(" [quotes the owner: fleet chat read --id {} shows his prompt]", field(m, "id", "").chars().take(ID_SHOWN).collect::<String>())
    } else {
        String::new()
    };
    let asked = fleetd_infra::outside::label(m).map(|who| format!(" [asked from outside by {who}]")).unwrap_or_default();
    // Of a person's row his console vouches for who wrote it: only a broken signature is news.
    let own = v.own_words(m);
    let (foreign, sign) = if own.is_some() { (String::new(), v.tag(m).replace(" [unsigned]", "")) } else { (foreign_note(m), v.tag(m)) };
    let tag = words + &display_note(m) + &foreign + &shared_note(m) + &asked + &sign;
    if truthy(m.get("react")) {
        return format!(
            "{stamp} {} {} {} -> {}@{}{tag}",
            dsan_field(m, "from", "?"),
            if truthy(m.get("un")) { "un-reacted" } else { "reacted" },
            py_str(&m["react"]),
            dsan_field(m, "tfrom", "?"),
            v.when(&field(m, "tts", "")),
        );
    }
    if truthy(m.get("ack")) {
        return fmt_acks(&[m], v);
    }
    let quote = idx
        .and_then(|i| i.quote_of(m, v))
        .map(|(who, text)| format!(" \u{21b3}{} \"{text}\"", launder(&who)))
        .unwrap_or_default();
    let n = idx.and_then(|i| i.replies.get(&tkey(m)).copied()).unwrap_or(0);
    let thread = if n > 0 { format!(" \u{21a9}{n}") } else { String::new() };
    let (own_name, own_text) = own.unzip();
    let text = body.map(str::to_owned).or(own_text).unwrap_or_else(|| shown(&v.store.settings(), m));
    let text = if text.is_empty() {
        // Check if this is a Work/Accepted row with no body.
        if let Some(rc) = m.get("rc").and_then(Value::as_object) {
            if let Some(said) = rc.get("said").and_then(Value::as_object) {
                let kind = said.get("kind").and_then(Value::as_str).unwrap_or("");
                let state = said.get("state").and_then(Value::as_str).unwrap_or("");
                if kind == "work" && state == "accepted" {
                    // Print "taken by {actor.name}" like the console page does.
                    if let Some(actor) = rc.get("actor").and_then(Value::as_object) {
                        if let Some(name) = actor.get("name").and_then(Value::as_str) {
                            format!("taken by {name}")
                        } else {
                            "taken".to_string()
                        }
                    } else {
                        "taken".to_string()
                    }
                } else {
                    text
                }
            } else {
                text
            }
        } else {
            text
        }
    } else {
        text
    };
    // Beside the name, where no row's text can put it.
    let his = if owner_origin(m) && crate::needs_act::owner_message(m, &v.store.settings()) { crate::ownerproof::typed_record(&v.store.settings(), m) } else { None };
    let base_from = helper_sender_label(m).or(own_name).unwrap_or_else(|| dsan_field(m, "from", "?"));
    let quoting = if truthy(m.get(crate::ownerproof::FIELD)) { crate::wake::speaker_header(m, &v.store.settings()) } else { "".into() };
    let from = base_from + &his.map_or(String::new(), |id| format!(" {}{id})", crate::names::TYPED_MARK))
        + &if quoting.starts_with(crate::names::QUOTING_HEADER) { format!(" {}", quoting.trim_end()) } else { String::new() }
        + &if crate::needs_act::by_phone(m, &v.store.settings()) { format!(" {}", crate::names::PHONE_MARK) } else { String::new() };
    if truthy(m.get("dm")) {
        let to = if truthy(m.get("dm_display")) { dsan_field(m, "dm_display", "") } else { dsan_field(m, "dm", "") };
        return format!("{stamp} {from}{quote} -> @{to} (dm): {text}{thread}{tag}");
    }
    format!("{stamp} {from}{quote}: {text}{thread}{tag}")
}

/// read.py _fmt_acks: one line for a run of ack rows from one sender.
pub fn fmt_acks(rows: &[&Row], v: &Verifier) -> String {
    let m = rows[0];
    let ids: Vec<String> = rows.iter().flat_map(|r| ack_ids(r)).collect();
    let stamp = v.stamp(&field(m, "ts", ""));
    let mut notes: Vec<String> = Vec::new();
    for r in rows {
        let t = quoted(r);
        if !t.is_empty() && !notes.contains(&t) {
            notes.push(t);
        }
    }
    let note = if notes.is_empty() {
        String::new()
    } else {
        let more = notes.len().saturating_sub(ACK_NOTES_SHOWN);
        format!(
            ": {}{}",
            notes.iter().take(ACK_NOTES_SHOWN).cloned().collect::<Vec<_>>().join(" | "),
            if more > 0 { format!(" | +{more} more notes") } else { String::new() }
        )
    };
    let short = |s: &str| s.chars().take(8).collect::<String>();
    let what = if ids.len() > 1 {
        format!("{} rows ({} \u{2026} {})", ids.len(), short(&ids[0]), short(ids.last().unwrap()))
    } else {
        short(&field(m, "ack", ""))
    };
    let mut tags: Vec<String> = Vec::new();
    for r in rows {
        let t = v.tag(r);
        if !tags.contains(&t) {
            tags.push(t);
        }
    }
    format!(
        "{stamp} {} ACK {} -> {what}{note}{}",
        dsan_field(m, "from", "?"),
        field(m, "ackstate", "done").to_uppercase(),
        tags.concat()
    )
}

enum PrefixData {
    Dense { ords: Vec<Option<usize>>, ids: Vec<String> },
    Sparse { entries: HashMap<usize, (Option<usize>, String)> },
}

/// read.py read_prefix: the [n] column and the row's id, over a whole room's rows.
pub struct Prefix {
    width: usize,
    data: PrefixData,
}

/// read.py _ROW_ID: a row id a read prints and a continuation may name.
pub fn is_row_id(s: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex_range(s, ID_SHOWN, 64)
}

impl Prefix {
    pub fn of(rows: &[&Row]) -> Self {
        let mut n = 0;
        let mut ords = Vec::with_capacity(rows.len());
        let mut ids = Vec::with_capacity(rows.len());
        for m in rows {
            if truthy(m.get("react")) {
                ords.push(None);
                ids.push(String::new());
            } else {
                n += 1;
                ords.push(Some(n));
                let rid = field(m, "id", "");
                ids.push(if is_row_id(&rid) { rid.chars().take(ID_SHOWN).collect() } else { String::new() });
            }
        }
        let width = ords.iter().flatten().map(|o| format!("[{o}]").len()).max().unwrap_or(0);
        Self { width, data: PrefixData::Dense { ords, ids } }
    }

    pub(crate) fn sparse(width: usize, entries: HashMap<usize, (Option<usize>, String)>) -> Self {
        Self { width, data: PrefixData::Sparse { entries } }
    }

    /// The [n] beside row `i`, as `react n` takes it (read.py react_ordinals).
    pub fn ordinal(&self, i: usize) -> Option<usize> {
        match &self.data {
            PrefixData::Dense { ords, .. } => ords.get(i).copied().flatten(),
            PrefixData::Sparse { entries } => entries.get(&i).and_then(|e| e.0),
        }
    }

    pub fn tag(&self, i: usize) -> String {
        let ord = match self.ordinal(i) {
            Some(o) => format!("{:>w$}", format!("[{o}]"), w = self.width),
            None => " ".repeat(self.width),
        };
        let id = match &self.data {
            PrefixData::Dense { ids, .. } => ids.get(i).cloned().unwrap_or_default(),
            PrefixData::Sparse { entries } => entries.get(&i).map(|e| e.1.clone()).unwrap_or_default(),
        };
        format!("{ord} {id:<ID_SHOWN$} ")
    }
}

/// read.py run_line: the line a read prints for one run, under its first row's tag.
pub fn run_line(run: &[(usize, &Row)], prefix: &Prefix, idx: Option<&Index>, v: &Verifier) -> String {
    let (i, m) = run[0];
    let body = if run.len() == 1 {
        fmt(m, v, idx, None)
    } else {
        fmt_acks(&run.iter().map(|(_, r)| *r).collect::<Vec<_>>(), v)
    };
    prefix.tag(i) + &body
}

/// A printed line, and whether it shows its row only in part (budget.py Partial: no read delivers it).
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub partial: bool,
}

/// budget.py size: (bytes, lines) one printed line costs.
pub fn size(line: &str) -> (usize, usize) {
    (line.len() + 1, line.matches('\n').count() + 1)
}

/// budget.py whole: how many of the printed lines, from the first, a harness shows whole. A None is a row printed in
/// the line before it.
pub fn whole(lines: &[Option<&str>]) -> usize {
    let sizes: Vec<usize> = lines.iter().map(|x| x.map_or(0, |l| l.len() + 1)).collect();
    let line_count: usize = lines.iter().flatten().map(|l| l.matches('\n').count() + 1).sum();
    if sizes.iter().sum::<usize>() <= FULL_BYTES && line_count <= FULL_LINES {
        return lines.len();
    }
    let (mut n, mut total) = (0, 0);
    for s in sizes {
        total += s;
        if total > HEAD_BYTES {
            break;
        }
        n += 1;
    }
    n
}

/// budget.py Budget: the bytes and lines one read may still print.
pub struct Budget {
    pub cap: usize,
    bytes: usize,
    lines: usize,
    taken: usize,
}

impl Budget {
    pub fn new(settings: &Settings) -> Self {
        let cap = settings.usize("chat.read_budget_bytes");
        Self { cap, bytes: cap, lines: FULL_LINES, taken: 0 }
    }

    pub fn admit(&mut self, line: &str) -> bool {
        let (b, n) = size(line);
        if self.taken > 0 && (b > self.bytes || n > self.lines) {
            return false;
        }
        self.bytes = self.bytes.saturating_sub(b);
        self.lines = self.lines.saturating_sub(n);
        self.taken += 1;
        true
    }

    pub fn more(&self, left: usize, unit: &str, command: &str) -> String {
        format!(
            "fleet: {left} {unit}{} not printed (read budget {} KiB, setting chat.read_budget_bytes); nothing past here was read or consumed. Next page: {command}",
            if left == 1 { "" } else { "s" },
            self.cap / 1024
        )
    }
}

/// budget.py clip: (kept, dropped, unit) of `text` cut at `chars` characters or `nbytes` UTF-8 bytes.
pub fn clip(text: &str, chars: Option<usize>, nbytes: Option<usize>) -> (String, usize, &'static str) {
    if let Some(chars) = chars {
        let n = text.chars().count();
        return if n <= chars { (text.into(), 0, "chars") } else { (text.chars().take(chars).collect(), n - chars, "chars") };
    }
    let nbytes = nbytes.unwrap_or(usize::MAX);
    if text.len() <= nbytes {
        return (text.into(), 0, "bytes");
    }
    let mut cut = nbytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].into(), text.len() - cut, "bytes")
}

/// names.py whole_command.
pub fn whole_command(rid: &str) -> String {
    format!("fleet chat read --id {rid} --full")
}

/// A chat row's character cut in a read.
pub const READ_ROW_CHARS: usize = 1200;

/// budget.py cut_tail.
pub fn cut_tail(rid: &str, dropped: usize, unit: &str, full: bool, limit: Option<&str>) -> String {
    let more = if full { String::new() } else { format!("; {} prints it whole", whole_command(rid)) };
    let setting = if full { limit.unwrap_or("None") } else { "1200 chars" };
    format!("\n\u{2026} [+{dropped} {unit} cut at setting {setting}{more}]")
}

/// budget.py owner_origin.
fn owner_origin(m: &Row) -> bool {
    matches!(m.get("origin").and_then(Value::as_str), Some("web" | "tui"))
}

/// budget.py cut_line, for a read that publishes no recovery artifact: `line` as rendered, unless it is one message
/// row whose body passes the row cut, then a Partial line printing the body cut there.
pub fn cut_line(
    run: &[(usize, &Row)],
    prefix: &Prefix,
    idx: Option<&Index>,
    line: String,
    full: bool,
    s: &Settings,
    v: &Verifier,
) -> Line {
    let (i, m) = run[0];
    if run.len() > 1 || truthy(m.get("react")) || truthy(m.get("ack")) {
        return Line { text: line, partial: false };
    }
    let big = full || owner_origin(m);
    let text = v.own_words(m).map_or_else(|| shown(s, m), |(_, said)| said);
    const READ_FULL_ROW_BYTES: usize = 65_536;
    let (mut body, mut dropped, mut unit) = if big {
        clip(&text, None, Some(READ_FULL_ROW_BYTES))
    } else {
        clip(&text, Some(READ_ROW_CHARS), None)
    };
    if dropped == 0 {
        return Line { text: line, partial: false };
    }
    /// Preview byte cap for a single full-row read slice.
    const READ_FULL_ROW_PREVIEW_BYTES: usize = 4096;
    if full {
        (body, dropped, unit) = clip(&text, None, Some(READ_FULL_ROW_PREVIEW_BYTES));
    }
    let rid = field(m, "id", "");
    let tail = cut_tail(&rid, dropped, unit, big, None);
    Line { text: prefix.tag(i) + &fmt(m, v, idx, Some(&(body + &tail))), partial: true }
}

pub const SHORT_CHARS: usize = 160;

/// parts/short.py line: one message row folded onto one line and cut at SHORT_CHARS, or None when the row is no message or
/// fits there, so it prints as a full read prints it. The cut line is Partial: no read delivers it.
pub fn short_line(run: &[(usize, &Row)], prefix: &Prefix, idx: Option<&Index>, v: &Verifier) -> Option<Line> {
    let (i, m) = run[0];
    if run.len() > 1 || truthy(m.get("react")) || truthy(m.get("ack")) { return None; }
    let body = v.own_words(m).map_or_else(|| shown(&v.store.settings(), m), |(_, said)| said).split_whitespace().collect::<Vec<_>>().join(" ");
    let (cut, dropped, unit) = clip(&body, Some(SHORT_CHARS), None);
    (dropped > 0).then(|| Line { text: prefix.tag(i) + &fmt(m, v, idx, Some(&format!("{cut}\u{2026} [+{dropped} {unit}]"))), partial: true })
}

/// budget.py wrap: each line past `cols` characters broken at a space, that space becoming a newline; 0 wraps nothing.
pub fn wrap(text: &str, cols: usize) -> String {
    if cols == 0 || (text.chars().count() <= cols && !text.contains('\n')) {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let mut line: Vec<char> = line.chars().collect();
        while line.len() > cols {
            let window = &line[1..(cols + 1).min(line.len())];
            let cut = match window.iter().rposition(|c| *c == ' ') {
                Some(p) => p + 1,
                None => match line[cols + 1..].iter().position(|c| *c == ' ') {
                    Some(p) => p + cols + 1,
                    None => break,
                },
            };
            out.push(line[..cut].iter().collect());
            line = line[cut + 1..].to_vec();
        }
        out.push(line.into_iter().collect());
    }
    out.join("\n")
}

/// read.py _live_room_state: ("has"|"empty"|"absent"|"unreadable", detail) for a room's file.
pub fn live_room_state(store: &ChatStore, room: &str, rows_known: bool) -> (&'static str, String) {
    let path = store.room_path(room);
    let st = match std::fs::metadata(&path) {
        Ok(st) => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ("absent", String::new()),
        Err(e) => return ("unreadable", strerror(&e)),
    };
    if st.len() == 0 {
        return ("empty", String::new());
    }
    if rows_known {
        return ("has", String::new());
    }
    let got = crate::rows::read_checked(store, &slug(room));
    if !got.rows.is_empty() {
        return ("has", String::new());
    }
    if let Some(fault) = &got.fault {
        return ("unreadable", format!("the lane holds {} bytes that yield no rows ({fault})", st.len()));
    }
    match std::fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ("absent", String::new()),
        Err(e) => ("unreadable", strerror(&e)),
        Ok(_) => ("empty", String::new()),
    }
}

/// Python's `exc.strerror`: the C library's sentence for an errno.
pub fn strerror(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error") {
        Some(at) => s[..at].to_string(),
        None => s,
    }
}

/// read.py empty_room_line: what a read that found nothing says, as one of three facts.
pub fn empty_room_line(store: &ChatStore, room: &str, label: &str, rows_known: bool) -> String {
    let (state, detail) = live_room_state(store, room, rows_known);
    match state {
        "has" | "empty" => format!(
            "fleet chat [{label}]: no messages \u{2014} post one: fleet chat post <text>{}",
            if room.starts_with(DM_PREFIX) { " (or: fleet chat dm <seat> <text>)" } else { "" }
        ),
        "unreadable" => format!(
            "fleet chat [{label}]: CANNOT SAY \u{2014} the room file for {} could not be read ({detail}), so whether anything was posted here is UNKNOWN, which is a third answer and not the empty one.",
            slug(room)
        ),
        _ => {
            let restorable = !store.restored_sentinel().exists();
            format!(
                "fleet chat [{label}]: NO LIVE ROOM \u{2014} nothing is posted to {} on this host right now, so this is not an empty room.{}{}",
                slug(room),
                if restorable {
                    " This host cannot prove the journal was restored since it came up, so history under this name may exist and return on the next list or post."
                } else {
                    ""
                },
                dm_lane_hint(store, room)
            )
        }
    }
}

/// read.py _dm_lane_hint: the lane a DM-shaped name meant, or "".
fn dm_lane_hint(store: &ChatStore, raw: &str) -> String {
    if slug(raw) == "dm" {
        return " DM lanes are keyed by seat identity, not held in a shared room \u{2014} read your own with `fleet chat read --dm`, or the lane a seat owns with `fleet chat dm <seat> --read`.".into();
    }
    let seat = if let Some(rest) = raw.strip_prefix('@') {
        rest.to_string()
    } else if slug(raw).starts_with(DM_PREFIX) {
        let b = raw.as_bytes();
        if b.len() > 3 && b[..2].eq_ignore_ascii_case(b"dm") && matches!(b[2], b'-' | b':' | b'_' | b'/') {
            raw[3..].to_string()
        } else {
            return String::new();
        }
    } else {
        return String::new();
    };
    if seat.is_empty() {
        return String::new();
    }
    let Ok(real) = store.resolve_dm_target(&dm_room(&seat)) else { return String::new() };
    if real.is_empty() || slug(&real) == slug(raw) {
        return String::new();
    }
    let shown = strip_digest(&seat);
    match live_room_state(store, &real, false) {
        ("has", _) => format!(" A DM lane is keyed by seat identity, not by the name you type: the lane for seat {shown} HAS messages. Read it with `fleet chat dm {shown} --read`."),
        ("empty", _) => format!(" A DM lane is keyed by seat identity, not by the name you type: the lane for seat {shown} exists and is empty, so nothing is hiding there."),
        ("unreadable", d) => format!(" A DM lane is keyed by seat identity, not by the name you type: the lane for seat {shown} could not be read ({d}), so whether anything is there is UNKNOWN."),
        _ => format!(" A DM lane is keyed by seat identity, not by the name you type: no lane for seat {shown} exists on this host yet, because nothing has been sent to it directly. Send one with `fleet chat dm {shown} TEXT` (one that asks something goes to the pair's standing room, which `fleet chat meld status` lists); your own inbox, rooms included, is `fleet chat read --dm`, and `fleet chat pending` shows what you sent."),
    }
}

/// `re.sub(r"-[0-9a-f]{8}\Z", "", seat)`.
fn strip_digest(seat: &str) -> String {
    let b = seat.as_bytes();
    if b.len() >= 9
        && b[b.len() - 9] == b'-'
        && b[b.len() - 8..].iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
    {
        seat[..seat.len() - 9].to_string()
    } else {
        seat.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launder_strips_control_chars_and_keeps_tabs() {
        assert_eq!(launder("a\u{1b}[31mb\u{202e}c\nd\te\u{2028}"), "a[31mbcd\te");
    }

    #[test]
    fn day_stamp_formats_other_days_and_malformed_input() {
        assert_eq!(day_stamp("2026-01-02T03:04:05Z"), "Jan 02 03:04Z");
        assert_eq!(day_stamp("short"), "--:--");
        assert_eq!(day_stamp("2026-13-02T03:04:05Z"), "??? 02 03:04Z");
    }

    #[test]
    fn py_str_prints_as_python_does() {
        assert_eq!(py_str(&serde_json::json!(true)), "True");
        assert_eq!(py_str(&serde_json::json!(["a", 1])), "['a', 1]");
        assert_eq!(py_str(&serde_json::json!(1.5)), "1.5");
        assert_eq!(py_str(&serde_json::json!(2.0)), "2.0");
    }

    #[test]
    fn work_accepted_row_prints_taken_by_name_not_empty() {
        use fleetd_room::{Actor, ActorSort, Adds, DecidedBy, Entry, Kept, Origin, Said, WorkItem};
        use fleetd_room::{By, Kind, Via};
        // The entry as the producer (rules.rs Post::Work) writes it: kind Work, state accepted, and the
        // accepted WorkItem whose id is the said work_id. The guest's own Fleet takes it, so actor.id
        // names that agent.
        let entry = Entry {
            n: 1,
            id: "a1b2c3d4e5f60708".into(),
            project_id: "proj".into(),
            room_id: Some("room".into()),
            actor: Actor {
                id: "guest-agent".into(),
                name: "guest-agent".into(),
                sort: ActorSort::Agent,
            },
            origin: Origin {
                by: By::Key,
                via: Via::Fleet,
                caller: Some("guest-fleet".into()),
            },
            at: 1798700000,
            decided_by: DecidedBy { core: 1, rules: 1 },
            said: Said {
                kind: Kind::Work,
                body: None,
                work_id: Some("a1b2c3d4e5f60708".into()),
                state: Some("accepted".into()),
                ..Said::default()
            },
            adds: Adds {
                work: vec![WorkItem::Accepted {
                    id: "a1b2c3d4e5f60708".into(),
                    agent_id: "guest-agent".into(),
                }],
                ..Adds::default()
            },
            kept: Kept::default(),
            rest: Map::new(),
        };
        // The row as the read path holds it, built by the real producer.
        let row = crate::shared_rooms::build_commit_row(&entry, None).unwrap();
        let dir = std::env::temp_dir().join(format!("fleetd-chat-taken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ChatStore::new(dir.join("chat"), dir.join("global"));
        let v = Verifier::new(&store);
        // fmt() on the real row: the sentence stands under the name, not an empty line.
        let line = fmt(&row, &v, None, None);
        std::fs::remove_dir_all(&dir).ok();
        assert!(line.contains("taken by guest-agent"), "fmt printed: {line}");
        assert!(!line.trim_end().ends_with(':'), "fmt printed an empty line under the name: {line}");
    }
}
