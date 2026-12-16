//! gen3's post door (fleetd/chatread/post.py parse, prepare, prepare_keyed, commit, echo; parts/posttime.py notes): a post is
//! two calls, a prepare that answers the whole row and the bytes the client signs, and a commit that verifies the signature
//! under the key the caller proved and appends under the room lock, deduping by the client's row id. A keyed post binds its
//! operation key to one prepared row in a retained record beneath the state root (post.py:1043-1145), so a retry answers the
//! same row and another body under the same key is refused.
//!
//! The sender's door every row passes, a post's and the meld door's alike (`door_text`, `seal`): shortcodes expand
//! (emoji.rs), the outbound secret guard (outboundguard.rs) and the padded-sha guard (shaguard.rs) refuse, and the tag door
//! (tags.rs) seals a tagged row or sends it as speech with a note; the commit holds the outbound guard and the sealed field again.
//!
//! The hold-verdict guard (parts/holdguard.py) is crate::holdguard, asked at prepare and again at commit.
//! Not built here, each a refusal or a note where it would act, never a silent pass: the DM FYI typing (needs_act type_dm), the meld door's move of an ask into the
//! pair's room (parts/meld.py into_room), the lane-cap judgement (duty 8's lane slots, ledger py_file:fleetd/laneslots.py), the
//! relayed owner record (duty 6, hooks directives) and the recipient-down reading (duty 2, fleetd/seats/state.py, which gen3
//! itself leaves unbound when no seat domain is composed).
//!
//! The pane wake (gen3 posttime.py notes :139-218, panewake.py wake): a row addressed to a seat its pane drives is typed
//! into its idle pane at post time through duty 9's beacon waker ([`Poster::with_pane`]), once per row in the ledger the
//! beacon pass shares.

use crate::address;
use crate::names::{canonical, recipient_matches, seat_label};
use fleetd_infra::argv::suggest;
use fleetd_infra::text::repr;
use crate::render::{fmt, launder, Index, Row, Verifier};
use crate::roster;
use crate::rows::read_checked;
use crate::settings::Settings;
use crate::store::{canonical_row_bytes, commit_stamp, dm_room, is_machine, now_ts, slug, ChatStore, DM_PREFIX};
use crate::wait::WakePlane;
use fleetd_infra::crypto;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A post that does not go: its stderr text and exit code (post.py Refused, rc 2 unless named).
#[derive(Debug)]
pub struct Refused {
    pub text: String,
    pub rc: i64,
}

/// Seconds since the epoch, as the rest records and the wake notes read the clock.
fn epoch_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn no(text: impl Into<String>) -> Refused {
    Refused { text: text.into(), rc: 2 }
}

pub(crate) fn valid_row_id(id: &str) -> bool {
    (12..=64).contains(&id.len())
        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Maximum length (in ASCII bytes) of a room name excluding an optional single leading `#`.
/// Canonical room slugs cap at 60 chars (`store::slug`); 64 matches `names::is_seat_token` and
/// refuses clobbered room dumps or prose before `store::slug` can silently truncate them.
pub const MAX_ROOM_NAME_LEN: usize = 64;

/// Validate a raw room name passed to `fleet chat post`/`reply` (`--room` or request `room`).
///
/// Accepts an optional single leading `#`, followed by `1..=64` ASCII chars in `[A-Za-z0-9._-]`
/// starting with `[A-Za-z0-9]`. Refuses empty strings, whitespace (spaces, tabs, CR, LF),
/// control characters, invalid punctuation (e.g. `[`, `]`, `/`, `:`, `##`), leading `.`/`_`/`-`,
/// and values over `MAX_ROOM_NAME_LEN` bytes so `store::slug` never silently turns a clobbered
/// variable or room-read dump into a truncated junk room.
pub fn validate_room_name(raw: &str) -> Result<(), String> {
    let body = raw.strip_prefix('#').unwrap_or(raw);
    let (prefix, _) = crate::names::scrub_cut(raw, 64);
    let shown = prefix.replace(['\r', '\n', '\t'], " ");
    if body.is_empty() {
        return Err(format!(
            "fleet chat: room name {} is empty — give 1-{MAX_ROOM_NAME_LEN} chars of [A-Za-z0-9._-] (optional leading #); nothing was sent.",
            repr(&shown)
        ));
    }
    if body.len() > MAX_ROOM_NAME_LEN {
        return Err(format!(
            "fleet chat: room name {} is {} bytes (max {MAX_ROOM_NAME_LEN}) — looks like a clobbered variable or message text, not a room name; nothing was sent.",
            repr(&shown),
            body.len()
        ));
    }
    if let Some(bad) = body
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    {
        let why = if bad == '\n' || bad == '\r' {
            "contains a newline"
        } else if bad.is_whitespace() {
            "contains whitespace"
        } else if bad.is_control() {
            "contains a control character"
        } else {
            "contains invalid characters"
        };
        return Err(format!(
            "fleet chat: room name {} {why} — room names may only use [A-Za-z0-9._-] (optional leading #, max {MAX_ROOM_NAME_LEN} chars); nothing was sent.",
            repr(&shown)
        ));
    }
    if !body.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric) {
        return Err(format!(
            "fleet chat: room name {} must start with a letter or digit [A-Za-z0-9] (optional leading #); nothing was sent.",
            repr(&shown)
        ));
    }
    Ok(())
}

fn no1(text: impl Into<String>) -> Refused {
    Refused { text: text.into(), rc: 1 }
}

type R<T> = Result<T, Refused>;

/// The caller as the front proved it.
pub struct Caller {
    pub name: String,
    pub public_key_hex: String,
    pub principal_id: Option<String>,
    pub project_id: Option<String>,
}

pub struct Poster<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
    pub wake: &'a WakePlane,
    pub me: Caller,
    /// Duty 2's seat side (the front binds `beaconcensus::SeatsReads` through `ChatDuty::with_census`); None where nothing
    /// binds it, and then every addressee's program reads UNKNOWN.
    seats: Option<&'a dyn crate::beaconcensus::SeatSide>,
    /// The one DOWN reading this answer took, per seat (gen3 post.py `echo`'s `dead`): the wake note and the RECIPIENT
    /// DOWN line read the same measurement, so a post walks the census at most once per addressee.
    down_seen: std::sync::Mutex<std::collections::BTreeMap<String, Down>>,
    /// The pane waker (gen3 parts/posttime.py `bind_pane_wake`): duty 9's beacon census, whose waker holds the
    /// once-per-row ledger and the pane cooldown the beacon pass shares, and the front's pane side. None where nothing
    /// binds it, and then a pane addressee is told no wake was typed.
    pane: Option<PaneWaker<'a>>,
}

/// The post door's pane waker: the beacon census whose waker types, and the pane side it types through.
pub type PaneWaker<'a> = (&'a crate::beaconcensus::Beacons, &'a (dyn crate::beaconpass::PaneSide + Send + Sync));

/// A recorded seat whose program duty 2's census reads gone: `(state, saved, record)` (`SeatSide::down_verdict`).
pub(crate) type Down = Option<(String, Option<bool>, Map<String, Value>)>;

impl<'a> Poster<'a> {
    pub fn new(store: &'a ChatStore, settings: &'a Settings, wake: &'a WakePlane, me: Caller) -> Self {
        Poster { store, settings, wake, me, seats: None, down_seen: Default::default(), pane: None }
    }

    /// The post door typing a pane seat's read into its idle pane through `pane` (gen3 posttime.py `bind_pane_wake`).
    pub fn with_pane(mut self, pane: Option<PaneWaker<'a>>) -> Self {
        self.pane = pane;
        self
    }

    /// The post door reading duty 2's process census for each addressee's program.
    pub fn with_seats(mut self, seats: Option<&'a dyn crate::beaconcensus::SeatSide>) -> Self {
        self.seats = seats;
        self
    }

    /// Whether duty 2's census is bound to this door.
    pub(crate) fn reads_seats(&self) -> bool {
        self.seats.is_some()
    }
}

const ROW_FIELDS: [&str; 19] = [
    "ts", "from", "text", "id", "addressees", "dm", "dm_display", "slot", "reply_to", "rts", "rfrom", "rtext", "display_from",
    "meld_marker", "foreign", "tagged", "rapid", "hold_why", "relay_owner",
];
const FOREIGN_FLAGS: [(&str, &str); 4] = [
    ("--foreign-service", "service"),
    ("--foreign-channel", "channel"),
    ("--foreign-author", "author"),
    ("--foreign-id", "remote_id"),
];
const BASES: [&str; 3] = ["measured", "inferred", "unverified"];
const HOLD_REASONS: [&str; 4] = ["design-fork", "owner", "large", "in-progress"];

/// The four `--hold-why` words as the usage lines print them. The parser (`pop_hold_why`) already reads them from
/// `HOLD_REASONS`; the usage strings carried their own copy and printed three of the four, so a reader following the
/// usage found `in-progress` refused by the very line that told him the flag was there.
fn hold_why_usage() -> String {
    HOLD_REASONS.join("|")
}
const BODY_VALUED: [&str; 11] = [
    "--room", "--seat", "--dm", "--reply-to", "--body-file", "--hold-why", "--relay-owner", "--foreign-service",
    "--foreign-channel", "--foreign-author", "--foreign-id",
];
const BODY_BARE: [&str; 7] = ["--to-integrator", "--stdin", "--clear", "--require-recipient", "--measured", "--inferred", "--unverified"];
const BODY_TAIL_VALUED: [&str; 10] = [
    "--room", "--seat", "--dm", "--reply-to", "--hold-why", "--relay-owner", "--foreign-service", "--foreign-channel",
    "--foreign-author", "--foreign-id",
];
const POST_KNOWN: [&str; 14] = [
    "--room", "--seat", "--dm", "--reply-to", "--to-integrator", "--body-file", "--stdin", "--require-recipient", "--hold-why",
    "--relay-owner", "--foreign-service", "--foreign-channel", "--foreign-author", "--foreign-id",
];
fn post_flag_usage() -> String {
    format!("<text...> [--room R] [--seat S] [--dm SEAT] [--reply-to <id|n>] [--to-integrator] [--body-file FILE] [--stdin] [--require-recipient] [--hold-why {}] [--relay-owner OWNER_RECORD_ID] [--foreign-service S --foreign-channel C --foreign-author A --foreign-id M]", hold_why_usage())
}
const TO_HINT: &str = "to reach ONE seat privately use --dm <seat>; without it every post is PUBLIC to the room.";
const BODY_FLAG_HINT: &str = "the body flags `fleet chat post` takes are --body-file FILE and --stdin; otherwise give the text as arguments, or give NO text and pipe it on stdin.";
const HELP_HINT: [&str; 2] = [
    "no body argument = read from stdin (pipe it or use a quoted heredoc delimiter for literal backticks/$)",
    "nothing was sent — a bare `--help` asks usage; `--` before the body sends it.",
];
fn post_usage() -> String {
    format!("usage: fleet chat post <text...> [--room R] [--seat S] [--dm SEAT] [--reply-to <id|n>] [--to-integrator] [--hold-why {}]\n  or pipe the body on stdin (`--stdin`) / use <<'EOF' with no text argument\n  or name a file: fleet chat post --body-file FILE", hold_why_usage())
}
const REPLY_USAGE: &str = "usage: fleet chat reply <id|n> <text...> [--room R] [--seat S]  (id = the parent row's id, n = its 1-based number, -1 = latest)";
const DM_USAGE: &str = "usage: fleet chat dm <seat> <text...> [--seat S]  (one private recipient — never a room)\n  or give NO text and pipe the body on stdin / use a quoted heredoc: fleet chat dm <seat> <<'EOF'\n  or READ the lane: fleet chat dm [<seat>] --read  (your own lane with no seat, the named seat's when given)";
const REPORT_HINT: &str = "fleet chat: this row leads with %s and addresses a seat, so it wakes one. A report that needs no reply leads with [FYI] — it still lands in the room and reaches its reader at the next tool boundary. The row was posted as you wrote it.";
const POST_KEY_BYTES: usize = 1 << 20;

fn hint(flag: &str, post: bool) -> Vec<&'static str> {
    match flag {
        "--to" | "--recipient" | "--text" => vec![TO_HINT],
        "--subject" => vec!["a chat row has no subject field: the FIRST LINE of the body is what every reader sees in a listing. Put it in the body."],
        "--help" | "-h" => HELP_HINT.to_vec(),
        "--body-file" | "--body-stdin" | "--body" | "--message" if post => vec![BODY_FLAG_HINT],
        "--body-stdin" => vec!["there is no body flag: give the text as arguments, or give NO text and pipe it on stdin (a quoted heredoc delimiter keeps backticks and $ literal)."],
        "--body" | "--message" | "--msg" => vec!["there is no body flag: give the text as arguments."],
        _ => Vec::new(),
    }
}

/// The words of a post's argv, each marked when it is a flag's spelling inside the body (post.py _Lit): such a word equals
/// nothing but itself, so a flag search walks past it and it joins as text.
struct Words(Vec<(String, bool)>);

impl Words {
    fn find(&self, name: &str) -> Option<usize> {
        self.0.iter().position(|(w, lit)| !lit && w == name)
    }
    fn has(&self, name: &str) -> bool {
        self.find(name).is_some()
    }
    fn at(&self, i: usize) -> Option<&str> {
        self.0.get(i).map(|(w, _)| w.as_str())
    }
    fn is(&self, i: usize, set: &[&str]) -> bool {
        self.0.get(i).is_some_and(|(w, lit)| !lit && set.contains(&w.as_str()))
    }
    fn drop_range(&mut self, i: usize, n: usize) {
        let end = (i + n).min(self.0.len());
        self.0.drain(i..end);
    }
    /// _pop_value: the word after `name` (or None at the end), both removed.
    fn pop_value(&mut self, name: &str) -> Option<Option<String>> {
        let i = self.find(name)?;
        let value = self.at(i + 1).map(str::to_string);
        self.drop_range(i, 2);
        Some(value)
    }
    fn joined(&self, from: usize) -> String {
        self.0.iter().skip(from).map(|(w, _)| w.as_str()).collect::<Vec<_>>().join(" ")
    }
}

/// post.py _protect_body_tokens.
fn protect(args: &mut Words, positionals: usize) {
    let valued = &BODY_VALUED[..];
    let bare: Vec<&str> = BODY_BARE.to_vec();
    let (mut i, mut left) = (0, positionals);
    while i < args.0.len() {
        let word = args.0[i].0.as_str();
        if word == "--" {
            break;
        }
        if valued.contains(&word) {
            i += 2;
        } else if bare.contains(&word) {
            i += 1;
        } else if left > 0 && !word.starts_with('-') {
            left -= 1;
            i += 1;
        } else {
            break;
        }
    }
    let (first, end, spelled): (usize, usize, Vec<&str>) = if args.at(i) == Some("--") {
        (i + 1, args.0.len(), valued.iter().chain(bare.iter()).copied().collect())
    } else {
        let tail: Vec<&str> = BODY_TAIL_VALUED.iter().copied().chain(["--to-integrator"]).collect();
        let mut j = args.0.len();
        while j > i {
            if tail.contains(&args.0[j - 1].0.as_str()) {
                j -= 1;
            } else if j >= i + 2 && BODY_TAIL_VALUED.contains(&args.0[j - 2].0.as_str()) {
                j -= 2;
            } else {
                break;
            }
        }
        (i, j, tail)
    };
    for k in first..end.min(args.0.len()) {
        if spelled.contains(&args.0[k].0.as_str()) {
            args.0[k].1 = true;
        }
    }
}

fn flag_shaped(word: &str) -> bool {
    let rest = word.strip_prefix("--").or_else(|| word.strip_prefix('-'));
    rest.and_then(|r| r.chars().next()).is_some_and(|c| c.is_ascii_alphabetic())
}

fn leading_flag_refusal(label: &str, flag: &str, known: &[&str], usage: &str, post: bool) -> Refused {
    if flag == "--help" || flag == "-h" {
        let mut lines = vec![format!("usage: fleet chat {label} {usage}")];
        lines.extend(HELP_HINT.iter().map(|l| format!("  {l}")));
        return Refused { text: lines.join("\n"), rc: 0 };
    }
    let mut lines = vec![
        format!("fleet chat {label}: {} is not the message — this verb does not implement it, so it would have become the record itself and the text you meant would be corrupted or dropped.", repr(flag)),
        format!("  {label} accepts: {}", known.join(", ")),
    ];
    lines.extend(hint(flag, post).iter().map(|l| format!("  {l}")));
    lines.push(format!("  usage: fleet chat {label} {usage}"));
    lines.push("  to write a record that STARTS with a flag-shaped token, put \u{60}--\u{60} before it.".into());
    no(lines.join("\n"))
}

fn refuse_leading_flags(args: &mut Words, start: usize, known: &[&str], label: &str, usage: &str, post: bool) -> R<()> {
    if let Some(word) = args.at(start).map(str::to_string) {
        if word == "--" {
            args.0.remove(start);
        } else if flag_shaped(&word) {
            return Err(leading_flag_refusal(label, &word, known, usage, post));
        }
    }
    Ok(())
}

/// `_refuse_leading_flags` over a plain argv (a verb past post's own parse, the meld say): CHAT_HINTS.
pub(crate) fn refuse_leading_words(args: &mut Vec<String>, start: usize, known: &[&str], label: &str, usage: &str) -> R<()> {
    let mut words = Words(args.iter().map(|w| (w.clone(), false)).collect());
    refuse_leading_flags(&mut words, start, known, label, usage, false)?;
    *args = words.0.into_iter().map(|(w, _)| w).collect();
    Ok(())
}

pub(crate) fn one_body(text: String, body: Option<&str>, label: &str) -> R<String> {
    let Some(body) = body else { return Ok(text) };
    if !text.is_empty() {
        return Err(no(format!("fleet chat {label}: REFUSING — both a positional message and --stdin are present, and choosing either silently discards the other. Send ONE body: drop the positional text to read the pipe, or drop --stdin to use the positional form.")));
    }
    Ok(body.strip_suffix('\n').unwrap_or(body).to_string())
}

#[derive(Default, Debug)]
pub struct Parsed {
    pub room: Option<String>,
    pub dm: Option<String>,
    pub reference: Option<String>,
    pub basis: Option<String>,
    pub seat: Option<String>,
    pub hold_why: Option<String>,
    pub relay_owner: Option<String>,
    pub require_recipient: bool,
    pub foreign: Option<Map<String, Value>>,
    pub integrator: bool,
    pub text: String,
}

fn pop_hold_why(args: &mut Words) -> R<Option<String>> {
    let Some(value) = args.pop_value("--hold-why") else { return Ok(None) };
    let reasons = HOLD_REASONS.join("|");
    match value {
        Some(v) if !v.is_empty() && !v.starts_with('-') => {
            if HOLD_REASONS.contains(&v.as_str()) {
                Ok(Some(v))
            } else {
                Err(no(format!("fleet chat post: --hold-why is one of {reasons}, and {} is not one — nothing was sent.", repr(&v))))
            }
        }
        _ => Err(no(format!("fleet chat post: --hold-why wants one of {reasons} — a hold verdict names its reason or its cure sha"))),
    }
}

fn pop_relay_owner(args: &mut Words) -> R<Option<String>> {
    match args.pop_value("--relay-owner") {
        None => Ok(None),
        Some(Some(v)) if !v.is_empty() && !v.starts_with('-') => Ok(Some(v)),
        Some(_) => Err(no("fleet chat: --relay-owner wants an authenticated owner record id — nothing was sent.")),
    }
}

fn pop_foreign(args: &mut Words) -> R<Option<Map<String, Value>>> {
    let mut named = Map::new();
    for (flag, key) in FOREIGN_FLAGS {
        if let Some(i) = args.find(flag) {
            let value = args.at(i + 1).map(str::to_string);
            match value {
                Some(v) if !v.is_empty() && !v.starts_with('-') => {
                    named.insert(key.into(), Value::String(v));
                    args.drop_range(i, 2);
                }
                _ => {
                    return Err(no(format!("fleet chat post: {flag} wants a value (a foreign source names its service, channel, author and remote id)")));
                }
            }
        }
    }
    if named.is_empty() {
        return Ok(None);
    }
    let missing: Vec<&str> = FOREIGN_FLAGS.iter().filter(|(_, k)| !named.contains_key(*k)).map(|(f, _)| *f).collect();
    if !missing.is_empty() {
        return Err(no(format!("fleet chat post: a foreign source names all four words, and this one left out {} — nothing was sent. A row carrying half a source would read as another system's words with a sender nobody can check.", missing.join(", "))));
    }
    Ok(Some(named))
}

impl Poster<'_> {
    fn positional_room(&self, word: Option<&str>, label: &str, room_named: bool) -> R<Option<String>> {
        let Some(word) = word.filter(|w| !w.is_empty() && !w.starts_with('-')) else { return Ok(None) };
        if !self.store.room_path(word).exists() {
            return Ok(None);
        }
        if self.settings.text("chat.post_positional_room") == "honour" && !room_named {
            return Ok(Some(word.to_string()));
        }
        let q = crate::locate::py_quote(word);
        let mut refusal = format!(
            "fleet chat {label}: {} names the room #{}, and the LEADING positional word of a post is its BODY — so this command reads either as a room you meant to address or as a message that starts with that word, and NOTHING was sent.\n  name the room with its flag:  fleet chat {label} --room {q} <text...>\n  or send that word as text:    fleet chat {label} -- {q} <text...>",
            repr(word),
            slug(word)
        );
        if room_named {
            refusal += "\n  --room already named the room this row would land in, so that word is either a duplicate or the body.";
        }
        Err(no(refusal))
    }

    /// post.py parse.
    pub fn parse(&self, verb: &str, args: &[String], body: Option<&str>) -> R<Parsed> {
        let mut args = Words(args.iter().map(|w| (w.clone(), false)).collect());
        protect(&mut args, if verb == "post" { 0 } else { 1 });
        let mut out = Parsed::default();
        let room_named = args.has("--room");
        if let Some(value) = args.pop_value("--room") {
            match value {
                Some(v) if !v.is_empty() && !v.starts_with('-') => {
                    validate_room_name(&v).map_err(no)?;
                    out.room = Some(v.strip_prefix('#').unwrap_or(&v).to_string());
                }
                other => {
                    let got = other
                        .filter(|v| !v.is_empty())
                        .map(|v| {
                            let (prefix, _) = crate::names::scrub_cut(&v, 64);
                            format!(" — got {}", repr(&prefix.replace(['\r', '\n', '\t'], " ")))
                        })
                        .unwrap_or_default();
                    return Err(no(format!("fleet chat: --room wants a room name{got}")));
                }
            }
        }
        out.seat = args.pop_value("--seat").flatten();
        out.require_recipient = args.has("--require-recipient");
        if let Some(i) = args.find("--require-recipient") {
            args.0.remove(i);
        }
        if verb == "dm" {
            out.dm = args.at(0).map(str::to_string);
            if out.dm.is_none() {
                return Err(no(DM_USAGE));
            }
            out.hold_why = pop_hold_why(&mut args)?;
            out.relay_owner = pop_relay_owner(&mut args)?;
            refuse_leading_flags(&mut args, 1, &["--seat", "--hold-why", "--relay-owner"], "dm", "<seat> <text...> [--seat S]", false)?;
            let text = one_body(args.joined(1).trim().to_string(), body, "dm")?;
            if text.trim().is_empty() {
                return Err(no(DM_USAGE));
            }
            out.text = text;
            return Ok(out);
        }
        if let Some(i) = args.find("--reply-to") {
            if args.at(i + 1).is_none_or(|v| v.is_empty() || v.starts_with("--")) {
                return Err(no("fleet chat: --reply-to wants a parent id or number"));
            }
        }
        out.reference = args.pop_value("--reply-to").flatten();
        out.foreign = pop_foreign(&mut args)?;
        out.hold_why = pop_hold_why(&mut args)?;
        out.relay_owner = pop_relay_owner(&mut args)?;
        if verb == "reply" {
            if args.0.len() < 2 && (args.0.is_empty() || body.is_none()) {
                return Err(no(REPLY_USAGE));
            }
            out.reference = Some(args.0.remove(0).0);
        }
        if let Some(i) = args.find("--dm") {
            let to = args.at(i + 1).map(str::to_string);
            args.drop_range(i, 2);
            match to {
                Some(t) if !t.is_empty() && !t.starts_with('-') => out.dm = Some(t),
                other => {
                    let got = other.filter(|v| !v.is_empty()).map(|v| format!(" — got {}", repr(&v))).unwrap_or_default();
                    return Err(no(format!("fleet chat: --dm wants a seat name{got}")));
                }
            }
        }
        if let Some(i) = args.find("--to-integrator") {
            if out.dm.is_some() {
                return Err(no("fleet chat: --to-integrator addresses the ROOM and --dm opens a private lane — they are different deliveries, so nothing was sent. Pick one."));
            }
            args.0.remove(i);
            out.integrator = true;
        }
        let mut bases = Vec::new();
        while args.is(0, &["--measured", "--inferred", "--unverified"]) {
            bases.push(args.0.remove(0).0[2..].to_string());
        }
        if bases.len() > 1 {
            let all: Vec<String> = BASES.iter().map(|b| format!("--{b}")).collect();
            return Err(no(format!("fleet chat: a post states ONE basis — {} — and this one gave {}, so nothing was sent.", all.join(" | "), bases.len())));
        }
        out.basis = bases.pop();
        let escaped = args.at(0) == Some("--") && !args.0[0].1;
        if !escaped {
            for flag in ["--body-file", "--stdin"] {
                if args.has(flag) {
                    return Err(no(format!("fleet chat: {flag} appeared AFTER the body began, so it would either be sent as text or silently eaten — nothing was sent. Put options before the message, or write \u{60}--\u{60} before the body to send the token literally.")));
                }
            }
        }
        refuse_leading_flags(&mut args, 0, &POST_KNOWN, "post", &post_flag_usage(), true)?;
        if !escaped && out.dm.is_none() {
            if let Some(word) = self.positional_room(args.at(0), verb, room_named)? {
                out.room = Some(word);
                args.0.remove(0);
            }
        }
        let text = one_body(args.joined(0).trim().to_string(), body, "post")?;
        if text.trim().is_empty() {
            return Err(no(post_usage()));
        }
        out.text = text;
        Ok(out)
    }

    fn now(&self) -> i64 {
        crate::readop::now_epoch()
    }

    /// machine.owner_names: the setting, else the login.
    pub(crate) fn owner_names(&self) -> Vec<String> {
        let names: Vec<String> = self
            .settings
            .words("chat.owner_names")
            .iter()
            .map(|n| n.trim().to_lowercase())
            .filter(|n| !n.is_empty())
            .collect();
        if !names.is_empty() {
            return names;
        }
        for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
            if let Some(v) = std::env::var(var).ok().filter(|v| !v.is_empty()) {
                return vec![v.to_lowercase()];
            }
        }
        vec!["owner".into()]
    }

    /// post.py owner_route_refusal: a DM to the owner has no lane.
    fn owner_route_refusal(&self, to: Option<&str>) -> Option<String> {
        let to = to?;
        let name = to.trim().trim_start_matches('@').to_lowercase();
        self.owner_names().contains(&name).then(|| {
            "fleet chat: a DM addressed to the owner reaches nobody — he is not a seat, and a lane for him never delivers. Nothing was sent.\n  To reach him: fleet seat shout --need \"<one line>\" (his phone).\n  Or post in a room and @name him: his chat page shows it to him.".to_string()
        })
    }

    fn foreign_refusal(&self, seat: &str, foreign: Option<&Value>) -> Option<String> {
        foreign?;
        let allowed: Vec<String> =
            self.settings.words("chat.foreign_posters").iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        if allowed.iter().any(|n| recipient_matches(seat, n)) {
            return None;
        }
        let names = if allowed.is_empty() { "(none enrolled)".to_string() } else { allowed.join(", ") };
        Some(format!("fleet chat: {} may not write a row with a foreign source — that field says another system's words, never a seat's, and only the service identities {names} names may set it (setting chat.foreign_posters). Nothing was sent.\n  A seat's row needs no --foreign-* word: its own name and key are what every reader trusts.", seat_label(seat)))
    }

    /// posttime.destination: a retired product's room lands in the room that replaced it.
    fn destination(&self, room: &str) -> String {
        if self.settings.words("chat.retired_rooms").iter().any(|r| *r == slug(room)) {
            self.settings.text("chat.retired_room_target")
        } else {
            room.to_string()
        }
    }

    /// post.py _resolve_against: (canonical, display) or the refusal.
    fn resolve_against(to: &str, rows: &Map<String, Value>) -> Result<(String, String), String> {
        let shown = to.trim().trim_start_matches('@').to_string();
        let Some(canon) = canonical(to) else {
            return Err(format!("recipient {} must be 1-64 chars of [A-Za-z0-9._-] — the exact seat token", repr(&shown)));
        };
        let hits: Vec<&String> = rows.keys().filter(|k| recipient_matches(k, &canon)).collect();
        match hits.as_slice() {
            [one] => Ok((one.to_lowercase(), one.to_string())),
            [] => Ok((canon, shown)),
            _ => Err(format!("recipient {} is ambiguous by case", repr(&shown))),
        }
    }

    /// Both --require-recipient and machine pages need one unambiguous JOINED seat.
    pub(crate) fn require_joined(store: &ChatStore, raw: &str, rows: &Map<String, Value>, failed: bool) -> Result<String, String> {
        let cap = Self::recipient_capability(store, raw, rows, failed);
        let error = cap.get("error").and_then(Value::as_str);
        if let (None, Some("JOINED"), Some(name)) = (error, cap["membership"].as_str(), cap["canonical"].as_str()) {
            return Ok(name.to_owned());
        }
        let why = error.or_else(|| cap.get("evidence").and_then(Value::as_str)).unwrap_or("");
        Err(format!("fleet chat: recipient UNKNOWN ({why}); nothing was written"))
    }

    fn capability(&self, raw: &str, rows: &Map<String, Value>, failed: bool) -> Map<String, Value> {
        Self::recipient_capability(self.store, raw, rows, failed)
    }

    /// post.py recipient_capability.
    fn recipient_capability(store: &ChatStore, raw: &str, rows: &Map<String, Value>, failed: bool) -> Map<String, Value> {
        let empty = Map::new();
        let mut cap = Map::new();
        cap.insert("raw".into(), json!(raw));
        match Self::resolve_against(raw, if failed { &empty } else { rows }) {
            Err(error) => {
                cap.insert("canonical".into(), Value::Null);
                cap.insert("error".into(), json!(error));
                cap.insert("membership".into(), json!("UNKNOWN"));
                cap.insert("evidence".into(), json!("malformed"));
            }
            Ok((canon, _)) => {
                let (membership, evidence) = if failed {
                    ("UNKNOWN", "read-failed")
                } else if rows.is_empty() {
                    ("UNKNOWN", "empty")
                } else if rows.keys().any(|k| recipient_matches(&canon, k)) {
                    ("JOINED", "populated")
                } else if roster::register_record(store, &canon).is_some() {
                    ("REGISTERED", "populated")
                } else {
                    ("ABSENT", "populated")
                };
                cap.insert("canonical".into(), json!(canon));
                cap.insert("error".into(), Value::Null);
                cap.insert("membership".into(), json!(membership));
                cap.insert("evidence".into(), json!(evidence));
            }
        }
        cap
    }

    /// post.py addressee_capabilities.
    fn addressee_capabilities(&self, text: &str, rows: &Map<String, Value>, failed: bool) -> Vec<Value> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for token in address::addressee_tokens(&address::strip_code_spans(text)) {
            let raw = token.trim_end_matches('.').to_string();
            if raw.is_empty() || address::is_broadcast(&format!("@{raw}")) || !seen.insert(raw.to_lowercase()) {
                continue;
            }
            let parts = address::split(&raw);
            let mut cap = self.capability(parts.as_ref().map_or(raw.as_str(), |p| p.0.as_str()), rows, failed);
            if parts.is_some() {
                cap.insert("raw".into(), json!(raw));
                cap.insert("subaddress".into(), json!(raw));
            }
            out.push(Value::Object(cap));
        }
        out
    }

    fn keyed_service(&self, name: &str) -> bool {
        let folded = name.to_lowercase();
        self.store.load_keyring().values().any(|held| held.to_lowercase() == folded)
            && !fleetd_seats::record::record_exists(&self.store.global_dir, name)
    }

    /// post.py _unknown_addressee_refusal.
    fn unknown_addressee_refusal(&self, name: &str, rows: &Map<String, Value>, failed: bool) -> Option<String> {
        // A node front's roster holds only its own seats: with a rooms' writer named, the writer judges every other
        // addressee (gen3 post.py `_writer_holds_the_roster`).
        if failed || rows.is_empty() || crate::outbox::has_writer(&self.store.global_dir) {
            return None;
        }
        let canon = canonical(name)?;
        let display = name.trim().trim_start_matches('@').to_string();
        let known = roster::registered_names(rows, self.now());
        if known.iter().any(|n| n.to_lowercase() == canon) || self.owner_names().contains(&canon) || is_machine(&canon) {
            return None;
        }
        let shown = format!("@{}", launder(&display));
        if self.keyed_service(&canon) {
            return None;
        }
        if let Some(record) = roster::register_record(self.store, &canon) {
            return Some(format!("fleet chat: {shown} is a {} that has no roster row, so a chat row to it addresses nobody and would stay owed forever. Nothing was sent.\n  {}", registered_kind(&record), seat_door(&record, &shown[1..])));
        }
        let near = suggest(&canon, &known);
        if !near.is_empty() {
            return Some(format!("fleet chat: {shown} has no roster row, so a row addressed to it reaches nobody and would stay owed forever. Nothing was sent{near}\n  \u{60}fleet chat seats --all\u{60} lists every seat on the roster."));
        }
        Some(format!("fleet chat: {shown} has no roster row, so a row addressed to it reaches nobody and would stay owed forever. Nothing was sent, and no roster name is close to it.\n  \u{60}fleet chat seats --all\u{60} lists every seat on the roster."))
    }

    fn lead_addressee_refusal(&self, text: &str, rows: &Map<String, Value>, failed: bool) -> Option<String> {
        address::addressed_tokens(text)
            .iter()
            .filter(|t| !address::broadcast_token(&format!("@{t}")))
            .find_map(|t| self.unknown_addressee_refusal(t, rows, failed))
    }

    /// The room's rows, for a reply's parent (read.py resolve_ref).
    fn resolve_ref(&self, room: &str, reference: &str) -> Option<Row> {
        let reference = reference.trim();
        if reference.is_empty() {
            return None;
        }
        if let Ok(Some(found)) =
            crate::span_index::resolve_reply_ref_path(&self.store.room_path(room), reference)
        {
            return found;
        }
        let checked = read_checked(self.store, room);
        let msgs: Vec<&Row> = checked.rows.iter().filter(|m| !crate::render::truthy(m.get("react"))).collect();
        let mut seen: std::collections::BTreeMap<String, Vec<&Row>> = std::collections::BTreeMap::new();
        let mut ided: Vec<Row> = Vec::new();
        for m in &msgs {
            let Some(id) = m.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
            let held = seen.entry(id.to_string()).or_default();
            if held.is_empty() {
                held.push(m);
                ided.push((*m).clone());
            } else if !held.contains(m) {
                let mut n = held.len() + 1;
                held.push(m);
                while seen.contains_key(&format!("{id}~{n}")) {
                    n += 1;
                }
                let mut renamed = (*m).clone();
                renamed.insert("id".into(), json!(format!("{id}~{n}")));
                renamed.insert("id_collides".into(), json!(id));
                seen.entry(format!("{id}~{n}")).or_default().push(m);
                ided.push(renamed);
            }
        }
        let id_of = |m: &Row| m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let mut hit: Vec<&Row> = ided.iter().filter(|m| id_of(m) == reference).collect();
        if hit.is_empty() && reference.chars().count() >= 4 {
            hit = ided.iter().filter(|m| id_of(m).starts_with(reference)).collect();
        }
        match hit.len() {
            1 => return Some(hit[0].clone()),
            0 => {}
            _ => return None,
        }
        let digits = reference.trim_start_matches('-');
        if reference.chars().count() <= 7 && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let n: i64 = reference.parse().ok()?;
            let len = msgs.len() as i64;
            if n != 0 && -len <= n && n <= len {
                let at = if n > 0 { n - 1 } else { len + n };
                return Some(msgs[at as usize].clone());
            }
        }
        None
    }

    fn fields_of(parent: &Row) -> Map<String, Value> {
        let get = |k: &str| parent.get(k).filter(|v| crate::render::truthy(Some(v))).cloned().unwrap_or(json!(""));
        let mut out = Map::new();
        out.insert("reply_to".into(), get("id"));
        out.insert("rts".into(), get("ts"));
        out.insert("rfrom".into(), get("from"));
        if !crate::render::truthy(parent.get("id")) {
            out.insert("rtext".into(), get("text"));
        }
        out
    }

    /// post.py _reply_home: (room, parent fields, notes); a parent no room holds is refused.
    fn reply_home(&self, room: &str, reference: &str, named: bool, seat: &str) -> R<(String, Map<String, Value>, Vec<String>)> {
        if !slug(room).starts_with(DM_PREFIX) {
            if let Some(parent) = self.resolve_ref(room, reference) {
                return Ok((room.to_string(), Self::fields_of(&parent), Vec::new()));
            }
        }
        let reference = reference.trim();
        let digits = reference.trim_start_matches('-');
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && digits.len() < 8 {
            return Err(no(format!("fleet chat reply: #{} has no row {reference}. A row number counts one room's rows, so nothing was sent.\n  reply by the row's id (\u{60}fleet chat read --room <room>\u{60} prints it), or name its room:  --room <room>", slug(room))));
        }
        let located = crate::locate::locate_rows(self.store, &[reference.to_string()], "reply");
        let (rid, where_) = match located.into_iter().next() {
            Some(Ok((rid, where_))) => (rid, where_),
            Some(Err(err)) if err.contains("no row") || err.contains("no room holds") || err.contains("no message matches id") => {
                let cut = crate::rotate::rowhome_rooms_of(self.store, reference);
                if cut.len() > 1 {
                    return Err(no(format!("fleet chat reply: id {} is ambiguous \u{2014} use more of it", repr(reference))));
                }
                let Some((cut_rid, rooms)) = cut.into_iter().next() else {
                    return Err(no(format!("fleet chat reply: no room holds row {} — a typo, or a row its room's rotation cut before fleetd kept the rooms of cut rows. Nothing was sent: a reply goes in its parent's room, and this one has none to go to.\n  to say it anyway, post it to the room you mean:  fleet chat post --room <room> <text...>", repr(reference))));
                };
                if rooms.len() > 1 {
                    let list = rooms.iter().map(|r| format!("#{r}")).collect::<Vec<_>>().join(", ");
                    return Err(no(format!("fleet chat reply: row {cut_rid} was cut from {list}, so its room is not one; nothing was sent. Post it to the room you mean:  fleet chat post --room <room> <text...>")));
                }
                let cut_room = rooms.into_iter().next().unwrap_or_default();
                if !self.store.room_path(&cut_room).exists() {
                    return Err(no(format!("fleet chat reply: no room holds row {} — a typo, or a row its room's rotation cut before fleetd kept the rooms of cut rows. Nothing was sent: a reply goes in its parent's room, and this one has none to go to.\n  to say it anyway, post it to the room you mean:  fleet chat post --room <room> <text...>", repr(reference))));
                }
                (cut_rid, cut_room)
            }
            Some(Err(err)) => return Err(no(format!("fleet chat reply: {err}; nothing was sent"))),
            None => return Err(no(REPLY_USAGE)),
        };
        let parent = self.resolve_ref(&where_, &rid);
        if where_.starts_with(DM_PREFIX) {
            let aliases = roster::aliases_for(self.store, seat);
            let my_lanes: std::collections::BTreeSet<String> = aliases.iter().map(|n| dm_room(n)).collect();
            let is_sender = parent.as_ref().is_some_and(|row| crate::readop::is_dm_sender(&aliases, row));
            let is_party = is_sender || crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &where_);
            if !is_party {
                return Err(no(format!("fleet chat reply: row {rid} is a DM in a private lane, so a room reply would put it before readers it was never for. Nothing was sent.")));
            }
            let other = parent
                .as_ref()
                .and_then(|row| {
                    let key = if is_sender { "dm" } else { "from" };
                    row.get(key).and_then(Value::as_str).map(str::to_string)
                })
                .unwrap_or_else(|| "<seat>".into());
            return Err(no(format!("fleet chat reply: row {rid} is a DM in a private lane, so a room reply would put it before readers it was never for. Nothing was sent.\n  answer it in the lane:  fleet chat dm {} <text...>", crate::locate::py_quote(&other))));
        }
        let fields = parent.as_ref().map(Self::fields_of).unwrap_or_else(|| {
            let mut m = Map::new();
            if let Some(rot) = crate::rotate::find_rotated_reply_target(self.store, &where_, &rid) {
                m.insert("reply_to".into(), json!(rot.id.unwrap_or_else(|| rid.clone())));
                if !rot.ts.is_empty() {
                    m.insert("rts".into(), json!(rot.ts));
                }
                if !rot.from.is_empty() {
                    m.insert("rfrom".into(), json!(rot.from));
                }
            } else {
                m.insert("reply_to".into(), json!(rid));
            }
            m
        });
        let shown = fields.get("reply_to").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(reference).to_string();
        let where_ = self.destination(&where_);
        if named && slug(&where_) != slug(room) {
            let r = slug(room);
            return Err(no(format!("fleet chat reply: row {shown} is in #{where_}, and --room named #{r}; a reply goes in its parent's room, where the parent's readers are. Nothing was sent.\n  reply there:  drop --room, or give --room {where_}\n  or post it unlinked in #{where_}:  fleet chat post --room {where_} <text...>")));
        }
        let note = format!("fleet chat reply: row {shown} is in #{where_}, so the reply goes there");
        Ok((where_, fields, vec![note]))
    }

    /// posttime.display_from.
    fn display_from(&self, seat: &str, label: Option<&str>) -> Option<String> {
        let label = label?;
        if !crate::names::is_seat_token(seat) {
            return None;
        }
        let mut value = String::new();
        let mut gap = false;
        for c in label.chars() {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                if gap {
                    value.push('-');
                    gap = false;
                }
                value.push(c);
            } else {
                gap = true;
            }
        }
        if gap {
            value.push('-');
        }
        let cap = self.settings.usize("subaddress.label_cap");
        let value: String = value.trim_matches(|c| matches!(c, '.' | '_' | '-')).chars().take(cap).collect();
        let value = value.trim_end_matches(['.', '_', '-']).to_string();
        (!value.is_empty()).then(|| format!("{seat}/{value}"))
    }

    /// delivery.touch_seen: the seat's presence beat.
    pub(crate) fn touch_seen(&self, seat: &str) {
        let path = self.store.state_path("seen", &format!(".seen.{}", crate::store::seat_key(seat)));
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = OpenOptions::new().create(true).append(true).open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    }

    /// The text a row carries past the guards (post.py prepare and meld.py _seal): shortcodes expanded, then refused when it
    /// holds an environment dump or a secret's shape, or a padded short sha the client measured. -> (the text, warnings).
    pub(crate) fn door_text(&self, text: &str, client: Option<&Value>, prog: &str) -> R<(String, Vec<String>)> {
        let text = crate::emoji::expand(text);
        if let Some(bad) = crate::outboundguard::check(&text, prog, Some(self.settings)) {
            return Err(no(bad));
        }
        let (refused, warned) = crate::shaguard::judge(&text, client);
        if refused {
            return Err(no(warned.into_iter().chain([crate::shaguard::refusal()]).collect::<Vec<_>>().join("\n")));
        }
        Ok((text, warned))
    }

    /// meld.py _seal: one row the meld door builds and the client signs, with the fields a post's row has (`meld_marker`
    /// seals a turn the door's own rules marked, `tagged` the form the tag door sealed). -> {row, room, sign_hex[, note]}.
    pub(crate) fn seal(&self, room: &str, text: &str, client: Option<&Value>, marker: Option<&str>) -> R<Map<String, Value>> {
        let seat = self.me.name.clone();
        let (text, _warned) = self.door_text(text, client, "fleet chat meld")?;
        let text = text.as_str();
        // holdguard at the meld door (12-11): a SPLIT on a commit closes with an outcome block the client says to fleetd
        // (meld.block) BEFORE the row commits, so a verdict refused only at commit would leave its block heard and the room
        // reading SPLIT with no row. Refused here, nothing is handed out; commit still asks (a client that skipped the door).
        if let Some(hold_refusal) = crate::holdguard::refusal(text, None) {
            crate::holdguard::counted(self.store, self.settings, &seat);
            return Err(no(hold_refusal));
        }
        let (rows, failed) = roster::roster_checked(self.store);
        let mut row = Map::new();
        row.insert("ts".into(), json!(now_ts()));
        row.insert("from".into(), json!(seat));
        row.insert("text".into(), json!(text));
        if let Some(display) = self.display_from(&seat, client.and_then(|c| c.get("label")).and_then(Value::as_str)) {
            row.insert("display_from".into(), json!(display));
        }
        let caps = self.addressee_capabilities(text, &rows, failed);
        if !caps.is_empty() {
            row.insert("addressees".into(), Value::Array(caps));
        }
        if let Some(marker) = marker {
            row.insert("meld_marker".into(), json!(marker));
        }
        let (sealed, note) = crate::tags::door(text, &seat, Some(room), self);
        if let Some(field) = sealed {
            row.insert(crate::tags::FIELD.into(), field);
        }
        let id = crypto::random_bytes::<6>().map_err(|e| no(format!("fleet chat: no row id: {e}")))?;
        row.insert("id".into(), json!(crypto::hex_encode(&id)));
        let sign = canonical_row_bytes(&Value::Object(row.clone())).map_err(|e| no(format!("chat.post: {e}")))?;
        let mut out = Map::new();
        out.insert("row".into(), Value::Object(row));
        out.insert("room".into(), json!(room));
        out.insert("sign_hex".into(), json!(crypto::hex_encode(&sign)));
        if let Some(note) = note {
            out.insert("note".into(), json!(note));
        }
        Ok(out)
    }

    /// post.py resolve_seat: the roster seat `name` names (a live alias resolves to its seat), or the refusal a post to it
    /// would get. A name the post would still send to (a registered seat, an unread roster, the owner) passes as given.
    pub(crate) fn resolve_seat(&self, name: &str) -> Result<String, String> {
        let Some(canon) = canonical(name) else { return Ok(name.to_string()) };
        let (rows, failed) = roster::roster_checked(self.store);
        if let Some(key) = rows.keys().find(|k| k.to_lowercase() == canon) {
            return Ok(key.clone());
        }
        let now = self.now();
        if let Some(key) = rows.keys().find(|k| roster::alias_names(k, &rows, now).iter().any(|old| old.to_lowercase() == canon)) {
            return Ok(key.clone());
        }
        if roster::register_record(self.store, &canon).is_some() {
            return Ok(name.to_string());
        }
        match self.unknown_addressee_refusal(name, &rows, failed) {
            Some(refusal) => Err(refusal),
            None => Ok(name.to_string()),
        }
    }

    /// The roster membership of `seat` (post.py recipient_capability's `membership`): JOINED, REGISTERED, ABSENT or UNKNOWN.
    pub(crate) fn membership(&self, seat: &str) -> String {
        let (rows, failed) = roster::roster_checked(self.store);
        let cap = self.capability(seat, &rows, failed);
        cap.get("membership").and_then(Value::as_str).unwrap_or("UNKNOWN").to_string()
    }

    /// post.py prepare.
    pub fn prepare(&self, verb: &str, args: &[String], body: Option<&str>, room: &str, row_id: &str, client: Option<&Value>) -> R<Map<String, Value>> {
        let seat = self.me.name.clone();
        let got = self.parse(verb, args, body)?;
        if let Some(claimed) = got.seat.as_deref().filter(|s| !s.is_empty()) {
            if !recipient_matches(claimed, &seat) {
                return Err(no(format!("fleet chat: --seat {} is not the seat this key proves ({}), and a key posts only as its own seat; nothing was sent.", launder(claimed), seat_label(&seat))));
            }
        }
        let mut text = got.text.clone();
        let mut to = got.dm.clone();
        if let Some(t) = to.as_deref().filter(|t| t.contains('/')) {
            return Err(no1(format!("fleet chat: {} names a lane slot, and lane-slot addressing is not served by this resident yet; nothing was sent.", launder(t))));
        }
        let (rows, failed) = roster::roster_checked(self.store);
        if got.require_recipient {
            Self::require_joined(self.store, to.as_deref().unwrap_or(""), &rows, failed).map_err(no1)?;
        }
        let foreign = got.foreign.clone().map(Value::Object);
        if let Some(refusal) = self.foreign_refusal(&seat, foreign.as_ref()) {
            return Err(no(refusal));
        }
        let raw_room = got.room.as_deref().unwrap_or(room);
        if to.is_none() {
            validate_room_name(raw_room).map_err(no)?;
        }
        let mut room = self.destination(raw_room.strip_prefix('#').unwrap_or(raw_room));
        if to.is_none() {
            validate_room_name(&room).map_err(no)?;
        }
        if to.is_none()
            && address::broadcast(&text, self.settings.flag("wake.broadcast_lead_only"), false)
            && got.basis.is_none()
            && !self.settings.flag("chat.lean")
        {
            return Err(no("fleet chat: this post addresses EVERY seat, so it states its basis. Nothing was sent.\n  --measured   = you observed it yourself, this session\n  --inferred   = reasoned from code or output you read\n  --unverified = relayed or recalled, not checked\n  Put ONE before the body: fleet chat post --measured <text...>. The word is printed at the head of the row, so every reader sees how far to trust it before acting."));
        }
        if let Some(basis) = &got.basis {
            text = format!("[{}] {text}", basis.to_uppercase());
        }
        if let Some(refusal) = self.owner_route_refusal(to.as_deref()) {
            return Err(no(refusal));
        }
        if got.integrator {
            return Err(no("fleet chat: --to-integrator names the live integrator seat, which duty 2's seat register resolves (setting seats.integrator_seat); this resident does not serve it yet, so nothing was sent. Address the seat by name."));
        }
        if got.relay_owner.is_some() {
            return Err(no("fleet chat: --relay-owner reads the authenticated owner-directives record, which this resident does not serve yet; nothing was sent."));
        }
        let (expanded, mut warned) = self.door_text(&text, client, "fleet chat")?;
        text = expanded;
        // holdguard.refusal at the act (post.py:1195): a bare review HOLD with no cure sha and no
        // allowed reason is refused; the bare word must lead its row, so a row quoting it posts.
        if let Some(hold_refusal) = crate::holdguard::refusal(&text, got.hold_why.as_deref()) {
            crate::holdguard::counted(self.store, self.settings, &seat);
            return Err(no(hold_refusal));
        }
        let mut row = Map::new();
        row.insert("ts".into(), json!(now_ts()));
        row.insert("from".into(), json!(seat));
        if let Some(f) = foreign {
            row.insert("foreign".into(), f);
        }
        if let Some(h) = &got.hold_why {
            row.insert("hold_why".into(), json!(h));
        }
        let label = client.and_then(|c| c.get("label")).and_then(Value::as_str);
        if let Some(display) = self.display_from(&seat, label) {
            row.insert("display_from".into(), json!(display));
        }
        if let Some(target) = to.clone() {
            let (canon, display) = Self::resolve_against(&target, &rows).map_err(|e| no1(format!("fleet chat: {e}")))?;
            if recipient_matches(&seat, &canon) {
                return Err(no1("fleet chat: a DM to yourself would never deliver (own posts don't)"));
            }
            if let Some(refusal) = self.unknown_addressee_refusal(&canon, &rows, failed) {
                return Err(no1(refusal));
            }
            row.insert("dm".into(), json!(canon));
            row.insert("dm_display".into(), json!(display));
            room = dm_room(&canon);
            to = Some(canon);
        } else {
            let refusal = if notice_recipients(&text) { None } else { self.lead_addressee_refusal(&text, &rows, failed) };
            if let Some(refusal) = refusal {
                return Err(no1(refusal));
            }
            let mut caps = self.addressee_capabilities(&text, &rows, failed);
            self.route_rested(&mut caps, &rows, failed, epoch_now());
            if !caps.is_empty() {
                row.insert("addressees".into(), Value::Array(caps));
            }
        }
        row.insert("text".into(), json!(text));
        if let Some(reference) = got.reference.as_deref() {
            if to.is_some() {
                let target = self.store.resolve_dm_target(&room).unwrap_or_else(|_| room.clone());
                let aliases = roster::aliases_for(self.store, &seat);
                let my_lanes: std::collections::BTreeSet<String> = aliases.iter().map(|n| dm_room(n)).collect();
                let own_lane = crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &target);
                match self
                    .resolve_ref(&target, reference)
                    .filter(|p| own_lane || crate::readop::is_dm_sender(&aliases, p))
                {
                    Some(parent) => row.extend(Self::fields_of(&parent)),
                    None => {
                        row.insert("reply_to".into(), json!(reference));
                    }
                }
            } else {
                let (home, fields, notes) = self.reply_home(&room, reference, got.room.is_some(), &seat)?;
                room = home;
                row.extend(fields);
                warned.extend(notes);
            }
        }
        row.insert("id".into(), json!(row_id));
        let (sealed, tag_note) = crate::tags::door(&text, &seat, Some(&room), self);
        if let Some(field) = sealed {
            row.insert(crate::tags::FIELD.into(), field);
        }
        warned.extend(tag_note);
        self.touch_seen(&seat);
        let sign = canonical_row_bytes(&Value::Object(row.clone())).map_err(|e| no(format!("chat.post: {e}")))?;
        let mut answer = Map::new();
        answer.insert("row".into(), Value::Object(row));
        answer.insert("room".into(), json!(room));
        answer.insert("typed".into(), json!(false));
        answer.insert("to".into(), to.map_or(Value::Null, Value::String));
        answer.insert("sign_hex".into(), json!(crypto::hex_encode(&sign)));
        answer.insert("notes".into(), json!(warned));
        answer.insert("before".into(), json!([]));
        Ok(answer)
    }

    fn post_key_owner(&self) -> String {
        let who = self.me.principal_id.clone().filter(|p| !p.is_empty()).unwrap_or_else(|| self.me.public_key_hex.clone());
        let caller = serde_json::to_string(&json!([self.me.project_id, who])).unwrap_or_default();
        crypto::sha256_hex(caller.as_bytes())
    }

    fn post_key_path(&self, row_id: &str) -> PathBuf {
        self.store.global_dir.join("chat-post-keys").join(format!("{}-{row_id}.json", self.post_key_owner()))
    }

    fn post_key_lock(&self, path: &std::path::Path) -> R<fleetd_infra::fs::LockGuard> {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let lock = self.store.chat_dir.join("state").join("lock").join(format!("post-key-{name}.lock"));
        if let Some(parent) = lock.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let wait = fleetd_infra::time::safe_duration_secs(self.settings.number("chat.shared_lock_wait_s"));
        let poll = Duration::from_millis(self.settings.int("chat.lock_poll_ms").max(1) as u64);
        fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + wait, poll)
            .map_err(|_| no("chat.post: operation key stayed locked; retry the same key"))
    }

    fn read_post_key(path: &std::path::Path) -> R<Option<Map<String, Value>>> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        let raw = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
            Ok(f) => {
                if !f.metadata().is_ok_and(|m| m.is_file()) {
                    return Err(no("chat.post: operation key custody is unreadable; nothing was written"));
                }
                let mut buf = Vec::new();
                f.take(POST_KEY_BYTES as u64 + 1).read_to_end(&mut buf).map_err(|_| no("chat.post: operation key custody is unreadable; nothing was written"))?;
                buf
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(no("chat.post: operation key custody is unreadable; nothing was written")),
        };
        if raw.len() > POST_KEY_BYTES {
            return Err(no("chat.post: operation key custody exceeds its bound; nothing was written"));
        }
        let bad = || no("chat.post: operation key custody is unreadable; nothing was written");
        let got: Map<String, Value> = serde_json::from_slice::<Value>(&raw).ok().and_then(|v| v.as_object().cloned()).ok_or_else(bad)?;
        let hex64 = |k: &str| got.get(k).and_then(Value::as_str).is_some_and(|s| s.chars().count() == 64);
        let prepared = got.get("prepared").and_then(Value::as_object).ok_or_else(bad)?;
        let canon = |row: Option<&Value>| row.and_then(|r| canonical_row_bytes(r).ok());
        let sign_ok = canon(prepared.get("row")).map(|b| crypto::hex_encode(&b)) == prepared.get("sign_hex").and_then(Value::as_str).map(str::to_string);
        if !fleetd_infra::json::py_eq_int(got.get("v"), 1) || !hex64("key_hash") || !hex64("request_hash") || !prepared.get("room").is_some_and(Value::is_string) || !sign_ok {
            return Err(bad());
        }
        match got.get("committed") {
            Some(Value::Null) => {}
            Some(Value::Object(c)) => {
                if !c.get("room").is_some_and(Value::is_string) || canon(c.get("row")) != canon(prepared.get("row")) || canon(c.get("row")).is_none() {
                    return Err(bad());
                }
            }
            _ => return Err(bad()),
        }
        Ok(Some(got))
    }

    fn save_post_key(path: &std::path::Path, record: &Map<String, Value>) -> R<()> {
        let raw = serde_json::to_vec(record).map_err(|e| no(format!("chat.post: {e}")))?;
        if raw.len() > POST_KEY_BYTES {
            return Err(no("chat.post: operation key custody exceeds its bound; nothing was written"));
        }
        fleetd_infra::fs::replace_atomic(path, &raw, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| no(format!("chat.post: operation key custody was not written ({e:?}); nothing was written")))
    }

    /// post.py prepare_keyed: the key binds one original signed preparation.
    /// `place`: the room, and whether the caller named it (else it is the caller's home room).
    pub fn prepare_keyed(&self, verb: &str, args: &[String], body: Option<&str>, place: (&str, bool), key: &str, client: Option<&Value>) -> R<Map<String, Value>> {
        let (room, room_chosen) = place;
        let key_hash = crypto::sha256_hex(key.as_bytes());
        let row_id: String = crypto::sha256_hex(format!("chat.post\0{}\0{key_hash}", self.post_key_owner()).as_bytes()).chars().take(12).collect();
        let path = self.post_key_path(&row_id);
        let mut req = Map::new();
        req.insert("verb".into(), json!(verb));
        req.insert("args".into(), json!(args));
        req.insert("body".into(), body.map_or(Value::Null, |b| json!(b)));
        req.insert("room".into(), json!(room));
        req.insert("room_chosen".into(), json!(room_chosen));
        let request_hash = crypto::sha256_hex(serde_json::to_string(&req).unwrap_or_default().as_bytes());
        let _lock = self.post_key_lock(&path)?;
        if let Some(prior) = Self::read_post_key(&path)? {
            if prior.get("key_hash").and_then(Value::as_str) != Some(key_hash.as_str())
                || prior.get("request_hash").and_then(Value::as_str) != Some(request_hash.as_str())
            {
                return Err(no("chat.post: operation key was already used with another body or room; nothing was written"));
            }
            return Ok(prior.get("prepared").and_then(Value::as_object).cloned().unwrap_or_default());
        }
        let ready = self.prepare(verb, args, body, room, &row_id, client)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| no(format!("chat.post: operation key custody was not written ({e}); nothing was written")))?;
        }
        let mut record = Map::new();
        record.insert("v".into(), json!(1));
        record.insert("key_hash".into(), json!(key_hash));
        record.insert("request_hash".into(), json!(request_hash));
        record.insert("prepared".into(), Value::Object(ready.clone()));
        record.insert("committed".into(), Value::Null);
        Self::save_post_key(&path, &record)?;
        Ok(ready)
    }

    /// post.py _check_row: why this commit may not stand, or None.
    fn check_row(&self, row: &Value, room: &str, signature: Option<&str>, meld: bool) -> Option<String> {
        let Some(row) = row.as_object() else { return Some("chat.post: a row carries only what prepare wrote".into()) };
        if row.keys().any(|k| !ROW_FIELDS.contains(&k.as_str())) {
            return Some("chat.post: a row carries only what prepare wrote".into());
        }
        let caller = "chat.post: the row must be the caller's, with its text, time and id";
        let Some(text) = row.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) else { return Some(caller.into()) };
        if let Some(bad) = crate::outboundguard::check(text, "fleet chat", Some(self.settings)) {
            return Some(bad);
        }
        let id_ok = row.get("id").and_then(Value::as_str).is_some_and(valid_row_id);
        if row.get("from").and_then(Value::as_str) != Some(self.me.name.as_str()) || !row.get("ts").is_some_and(Value::is_string) || !id_ok {
            return Some(caller.into());
        }
        let verified = (|| {
            let pk: [u8; 32] = crypto::hex_decode_lower(&self.me.public_key_hex.to_lowercase())?.try_into().ok()?;
            let sig: [u8; 64] = crypto::hex_decode_lower(&signature?.to_lowercase())?.try_into().ok()?;
            let msg = canonical_row_bytes(&Value::Object(row.clone())).ok()?;
            Some(crypto::ed25519_verify(&pk, &msg, &sig))
        })();
        if verified != Some(true) {
            return Some("chat.post: the signature does not verify under this seat's key".into());
        }
        if let Some(display) = row.get("display_from").filter(|v| crate::render::truthy(Some(v))) {
            if !display.as_str().is_some_and(|d| d.starts_with(&format!("{}/", self.me.name))) {
                return Some("chat.post: a display label is the caller's".into());
            }
        }
        if let Some(marker) = row.get("meld_marker") {
            if sealed_marker(text).as_deref() != marker.as_str() {
                return Some("chat.post: a meld marker is the one its row's text ends with".into());
            }
        }
        if row.contains_key("rapid") {
            // A rapid meld's line: its seal names its lead, its length is the door's, and an OPEN carries the opener/room
            // policy and the bounds the door would have given it (rapid.py commit_check).
            if let Some(why) = crate::meld::rapid_commit_check(self.settings, &self.owner_names(), row, room) {
                return Some(why);
            }
        }
        if let Some(field) = row.get(crate::tags::FIELD) {
            if let Some(why) = crate::tags::commit_check(text, field, &self.me.name, Some(room), self) {
                return Some(why);
            }
        }
        if let Some(refusal) = self.foreign_refusal(&self.me.name, row.get("foreign")) {
            return Some(refusal);
        }
        if let Some(foreign) = row.get("foreign") {
            let fields: Vec<&str> = FOREIGN_FLAGS.iter().map(|(_, k)| *k).collect();
            let ok = foreign.as_object().is_some_and(|f| {
                f.len() == fields.len()
                    && fields.iter().all(|k| f.get(*k).and_then(Value::as_str).is_some_and(|v| !v.is_empty() && !v.starts_with('-')))
            });
            if !ok {
                return Some("chat.post: a foreign source is the four words prepare wrote".into());
            }
        }
        let dm = row.get("dm").filter(|v| crate::render::truthy(Some(v))).map(crate::render::py_str);
        if let Some(dm) = &dm {
            if room != dm_room(dm) {
                return Some("chat.post: a DM goes to its recipient's lane".into());
            }
        } else {
            if let Err(why) = validate_room_name(room) {
                return Some(why);
            }
            if room.starts_with(DM_PREFIX) || slug(room).starts_with(DM_PREFIX) {
                return Some("chat.post: a lane takes only a DM".into());
            }
        }
        if let Some(refusal) = self.owner_route_refusal(dm.as_deref()) {
            return Some(refusal);
        }
        if let Some(hold) = row.get("hold_why").filter(|v| !v.is_null()) {
            if !hold.as_str().is_some_and(|h| HOLD_REASONS.contains(&h)) {
                return Some(format!("chat.post: --hold-why is one of {}", HOLD_REASONS.join("|")));
            }
        }
        if row.contains_key("relay_owner") {
            return Some("chat.post: relay_owner must name an authenticated owner record id".into());
        }
        // holdguard.refusal asked of the row's own bytes (post.py:1366): a commit that skipped
        // prepare cannot post a bare HOLD verdict either.
        if let Some(hold_refusal) = crate::holdguard::refusal(text, row.get("hold_why").and_then(Value::as_str)) {
            crate::holdguard::counted(self.store, self.settings, &self.me.name);
            return Some(hold_refusal.to_string());
        }
        if meld {
            return None;
        }
        let (rows, failed) = roster::roster_checked(self.store);
        if is_machine(row.get("from").and_then(Value::as_str).unwrap_or("")) || notice_recipients(text) {
            return None;
        }
        if let Some(dm) = &dm {
            return self.unknown_addressee_refusal(dm, &rows, failed);
        }
        self.lead_addressee_refusal(text, &rows, failed)
    }

    /// post.py commit: (the row as stored, its room, written now?).
    pub fn commit(&self, row: &Value, room: &str, signature: Option<&str>, meld: bool) -> R<(Map<String, Value>, String, bool)> {
        if let Some(why) = self.check_row(row, room, signature, meld) {
            return Err(no(why));
        }
        let row = row.as_object().cloned().unwrap_or_default();
        let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let path = self.post_key_path(&id);
        if !path.exists() {
            return self.append(&row, room, signature.unwrap_or(""), false, &mut |_| Ok(()));
        }
        let _lock = self.post_key_lock(&path)?;
        let mut custody = Self::read_post_key(&path)?.ok_or_else(|| no("chat.post: operation key custody disappeared; nothing was written"))?;
        let ready = custody.get("prepared").and_then(Value::as_object).cloned().unwrap_or_default();
        let sign = canonical_row_bytes(&Value::Object(row.clone())).map(|b| crypto::hex_encode(&b)).unwrap_or_default();
        if ready.get("room").and_then(Value::as_str) != Some(room) || ready.get("sign_hex").and_then(Value::as_str) != Some(sign.as_str()) {
            return Err(no("chat.post: operation key commit differs from its prepared body or room; nothing was written"));
        }
        if let Some(saved) = custody.get("committed").and_then(Value::as_object) {
            let stored = saved.get("row").and_then(Value::as_object).cloned().unwrap_or_default();
            let at = saved.get("room").and_then(Value::as_str).unwrap_or(room).to_string();
            return Ok((stored, at, false));
        }
        let mut before = |file: &fs::File| -> R<()> {
            let meta = file.metadata().map_err(|e| no(format!("chat.post: {e}")))?;
            use std::os::unix::fs::MetadataExt;
            if let Some(prev) = custody.get("pending").and_then(Value::as_object) {
                let same = prev.get("dev") == Some(&json!(meta.dev())) && prev.get("ino") == Some(&json!(meta.ino()));
                if !same || meta.len() < prev.get("offset").and_then(Value::as_u64).unwrap_or(0) {
                    return Err(no("chat.post: interrupted operation key append is UNKNOWN after room replacement; nothing was written"));
                }
            } else {
                custody.insert("pending".into(), json!({"dev": meta.dev(), "ino": meta.ino(), "offset": meta.len()}));
                Self::save_post_key(&path, &custody)?;
            }
            Ok(())
        };
        let (stored, target, wrote) = self.append(&row, room, signature.unwrap_or(""), true, &mut before)?;
        let mut custody = Self::read_post_key(&path)?.unwrap_or_default();
        custody.insert("committed".into(), json!({"row": stored, "room": target}));
        Self::save_post_key(&path, &custody)?;
        Ok((stored, target, wrote))
    }

    /// post.py _commit_append: the signed append under the room lock; a row already there under this id is answered.
    fn append(&self, row: &Map<String, Value>, room: &str, signature: &str, durable: bool, before: &mut dyn FnMut(&fs::File) -> R<()>) -> R<(Map<String, Value>, String, bool)> {
        let mut stored = row.clone();
        stored.insert("ksig".into(), json!({"v": crate::store::KSIG_VERSION, "pk": self.me.public_key_hex.to_lowercase(), "sig": signature.to_lowercase()}));
        let dm = crate::render::truthy(row.get("dm"));
        let target = if dm {
            self.store.resolve_dm_target(room).unwrap_or_else(|_| room.to_string())
        } else {
            room.strip_prefix('#').unwrap_or(room).to_string()
        };
        let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let locked = self.store.room_lock(&target).map_err(|e| no(format!("chat.post: the room stayed locked and nothing was written; retry ({e})")))?;
        // The final encoded row, stamped under the lock, is checked against the room line bound before the room changes.
        if let Some(ksig) = stored.get_mut("ksig").and_then(Value::as_object_mut) {
            ksig.insert("at".into(), json!(commit_stamp()));
        }
        let mut line = serde_json::to_vec(&stored).map_err(|e| no(format!("chat.post: {e}")))?;
        line.push(b'\n');
        crate::store::ChatStore::check_row_line(&line).map_err(no)?;
        let path = self.store.room_path(&target);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| no(format!("chat.post: {e}")))?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).append(true);
        let mut file = fleetd_infra::fs::open_no_follow(&path, &mut opts, false)
            .map_err(|e| no(format!("chat.post: {e}")))?;
        let meta = file.metadata().map_err(|e| no(format!("chat.post: {e}")))?;
        if !meta.is_file() {
            return Err(no("chat.post: room log is not a regular file"));
        }
        let len = meta.len();
        if len > 0 {
            let mut last = [0u8; 1];
            if file.seek(SeekFrom::End(-1)).is_ok() && file.read_exact(&mut last).is_ok() && last[0] != b'\n' {
                file.write_all(b"\n").map_err(|e| no(format!("chat.post: {e}")))?;
            }
        }
        if let Some(prior) = crate::span_index::find_first_obj_by_id_path(&path, &id).ok().flatten() {
            if recipient_matches(prior.get("from").and_then(Value::as_str).unwrap_or(""), &self.me.name) {
                if durable {
                    let mut bare = prior.clone();
                    bare.remove("ksig");
                    if canonical_row_bytes(&Value::Object(bare)).ok() != canonical_row_bytes(&Value::Object(row.clone())).ok() {
                        return Err(no("chat.post: operation key row differs from its prepared body; nothing was written"));
                    }
                    let _ = file.sync_data();
                }
                drop(locked);
                return Ok((prior, target, false));
            }
            return Err(no(format!("chat.post: row id {id} is another seat's")));
        }
        before(&file)?;
        file.write_all(&line).map_err(|e| no(format!("chat.post: {e}")))?;
        if durable {
            file.sync_data().map_err(|e| no(format!("chat.post: {e}")))?;
        }
        drop(locked);
        self.touch_seen(&self.me.name);
        self.wake.notify_room(&target);
        Ok((stored, target, true))
    }

    /// posttime.notes: for each addressee, whether it has a wake path. gen3 asks `chatread/beacons.py` `wake_path`, the one
    /// registry reader; this port asks `crate::beacons::wake_path` over the same registry and names the addressee DEAF
    /// only on a real DEAF verdict (an unreadable registry or an unbound live-waiter reading claims no absence, so a
    /// COVERED/UNKNOWN verdict never produces this note). The in-process `wake` plane answers for a wait armed through this
    /// resident; old-release rows and the STOPPED/ended states come from the registry the reader owns.
    fn wake_notes(&self, row: &Map<String, Value>, room: Option<&str>) -> Vec<String> {
        let sender = row.get("from").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        let mut targets: Vec<String> = Vec::new();
        if crate::render::truthy(row.get("dm")) {
            let name = row.get("dm_display").filter(|v| crate::render::truthy(Some(v))).or(row.get("dm"));
            targets.push(name.map(crate::render::py_str).unwrap_or_default());
        } else {
            for cap in row.get("addressees").and_then(Value::as_array).into_iter().flatten() {
                if cap.get("error").is_some_and(|e| !e.is_null()) || cap.get("membership").and_then(Value::as_str) != Some("JOINED") {
                    continue;
                }
                let name = cap.get("canonical").filter(|v| crate::render::truthy(Some(v))).or(cap.get("raw"));
                targets.push(name.map(crate::render::py_str).unwrap_or_default());
            }
        }
        let now = epoch_now();
        let routed = routed_of(row);
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for name in targets {
            if !seen.insert(name.clone()) {
                continue;
            }
            // A rested addressee whose row the post routed to its lead: the sender is told where the row went.
            if let Some(to) = routed.get(&name.to_lowercase()) {
                if let Some(line) = self.routed_line(&name, to, now) {
                    out.push(line);
                    continue;
                }
            }
            // posttime.py:133-137: a rested addressee (or one whose rest will not read) is told first, sender or not.
            if let Some(line) = self.held_line(&name, now) {
                out.push(format!("{line} No pane wake typed."));
                continue;
            }
            if name.to_lowercase() == sender || address::declared_fyi(text) {
                continue;
            }
            match self.wake_verdict_in(&name, now, room) {
                Some((verdict, why)) if verdict == crate::beacons::DEAF => {
                    let diagnosis = why.strip_prefix("no live beacon").map(|s| s.trim_start_matches([':', ' '])).unwrap_or("");
                    let lead = if diagnosis.is_empty() { "has no live beacon".to_string() } else { format!("has no live beacon ({})", launder(diagnosis)) };
                    out.push(format!("fleet chat: {} {}; no wake typed: no eligible pane wake confirmed", launder(&name), lead));
                }
                Some((verdict, _)) if verdict == crate::beacons::PANE => out.push(self.pane_wake_note(&name, row, room)),
                _ => {}
            }
        }
        out
    }

    /// gen3 posttime.py:143-218 for a PANE addressee: the row's read typed into its idle pane by the bound waker
    /// (crate::beaconpass `Beacons::wake`), once per row in the ledger the beacon pass shares, never into a running turn and
    /// never over text in its input box (the `fleet seat type` door's guards); the sender is told what the writer did.
    fn pane_wake_note(&self, name: &str, row: &Map<String, Value>, room: Option<&str>) -> String {
        let lead = format!("fleet chat: {} wakes through its pane", launder(name));
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        let woke = match self.pane {
            Some((beacons, side)) if !id.is_empty() => {
                let dm = crate::render::truthy(row.get("dm"));
                let meld = row.get("text").and_then(Value::as_str).is_some_and(|t| t.contains("[MELD "));
                let offer = crate::beaconpass::Offer { id: id.to_owned(), dm, meld };
                beacons.wake(side, name, &offer, if dm { None } else { room })
            }
            _ => None,
        };
        let Some((status, detail)) = woke else {
            return format!("{lead}; no wake typed: no eligible pane wake confirmed");
        };
        if status == "sent" {
            return format!("{lead}; {}", launder(&detail));
        }
        let action = match status {
            "busy" => "no wake typed; pane is busy",
            "held" => "no wake typed; pane input is not safe",
            "held-seat" => "no wake typed; seat is held",
            "cooldown" => "no new wake typed; pane wake on cooldown",
            "deferred" => "no wake typed; pane wake deferred",
            "pending" => "no new wake typed; a pane write is pending",
            "queued" => "wake queued, not yet confirmed",
            "already" => "no duplicate wake typed",
            "no-pane" | "skipped" => "no wake typed",
            _ => "wake not confirmed",
        };
        format!("{lead}; {action} ({})", launder(&detail))
    }

    /// gen3 `seatwho.pane_woken` (fleetd/hooks/seatwho.py:83-94) at the post door: the addressee's register record names a
    /// family only its pane wakes (`harnesses.hookless`: a pane-driven family that does not both run fleet's hooks and wake
    /// itself, e.g. Devin). A self-waking family (agy, pi) is woken by its one-shot wait ending, never by this. Unknown with
    /// no census bound; a seat with no record reads false.
    fn pane_woken(&self, name: &str) -> crate::beacons::Reading<bool> {
        let Some(seats) = self.seats else { return crate::beacons::Reading::Unknown };
        let record = seats.record(name);
        crate::beacons::Reading::known(!record.is_empty() && seats.hookless(&record))
    }

    /// The wake census's `(verdict, why)` for `name`, or None when the plane reaches it (a wait parked here, or one that
    /// rang inside beacons.rearm_grace_s). The seat's turn is bound (`beacons::busy_hook`, gen3 beacons.py:609): a seat
    /// whose one-shot rang and exited and that is in a turn reads BUSY, reachable at its next hook, never DEAF. The post
    /// note and the meld invite's reach line both read this.
    ///
    /// The busy reading is vetoed by the program's liveness (gen3 beacons.py:600-609): a hook edge or a presence beat
    /// outlives a crashed program by up to `beacon_doorbell.busy_hook_s`, so a seat duty 2's census reads down is DEAF
    /// ("program down"), and one no census reads stays BUSY with the census named UNKNOWN in the why.
    pub(crate) fn wake_verdict(&self, name: &str, now: f64) -> Option<(String, String)> {
        self.wake_verdict_in(name, now, None)
    }

    /// [`Self::wake_verdict`] for a post to `room`, whose own rows are evidence of life (`Self::down_claim`).
    pub(crate) fn wake_verdict_in(&self, name: &str, now: f64, room: Option<&str>) -> Option<(String, String)> {
        use crate::beacons::Reading;
        // gen3 wake_path rule 1 comes before any wait: a seat only its pane wakes reads PANE even while a wait of its is parked.
        let pane_wakes = self.pane_woken(name);
        let pane = matches!(pane_wakes, Reading::Known(true));
        if !pane && (self.wake.parked(name) || self.wake.rang_within(name, now, self.settings.number("beacons.rearm_grace_s"))) {
            return None;
        }
        let down = match self.seats {
            None => Reading::Unknown,
            Some(_) => Reading::known(self.down_claim(name, room, now).map(|(state, _, _)| state)),
        };
        let readings = crate::beacons::Readings {
            pane_wakes,
            live_waiter: Reading::Unknown,
            busy: Reading::known(crate::beacons::busy_hook(self.store, name, now)),
            down,
            ..crate::beacons::Readings::default()
        };
        Some(crate::beacons::wake_path(name, &readings, now, std::path::Path::new("/proc"), self.settings, &self.store.global_dir))
    }

    /// `name`'s DOWN verdict from duty 2's census, read once per answer (`SeatSide::down_verdict`, which confirms a DOWN
    /// on a census walked now); None when no census is bound or it does not read the program down.
    pub(crate) fn down_of(&self, name: &str) -> Down {
        let seats = self.seats?;
        let mut seen = self.down_seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.entry(name.to_owned()).or_insert_with(|| seats.down_verdict(name)).clone()
    }

    /// The DOWN claim this answer makes about `name`, the one the wake note and the RECIPIENT DOWN line both read: duty 2's
    /// verdict ([`Self::down_of`]), refused by the seat's own evidence of life, whatever its record says: a presence beat
    /// younger than `chat.roster_fresh_s` (gen3 1a7b639d8a liveness.py:70 `beating`) or a row it posted in `room` inside
    /// `chat.recipient_posted_fresh_s` (12-09 ~12:00Z: "RECIPIENT DOWN: example-org-inc-codex Crashed" while it posted in that room).
    pub(crate) fn down_claim(&self, name: &str, room: Option<&str>, now: f64) -> Down {
        let down = self.down_of(name)?;
        if self.beating(name, now) {
            return None;
        }
        let posted_s = self.settings.number("chat.recipient_posted_fresh_s");
        let posted = room.filter(|_| posted_s > 0.0).and_then(|r| last_post_at(&self.store.room_path(r), name));
        if posted.is_some_and(|t| (-60.0..posted_s).contains(&(now - t))) {
            return None;
        }
        Some(down)
    }

    /// gen3 reader_for `beating`: the seat's newest presence beat is younger than `chat.roster_fresh_s`.
    pub(crate) fn beating(&self, name: &str, now: f64) -> bool {
        let fresh_s = match self.settings.number("chat.roster_fresh_s") { v if v > 0.0 => v, _ => 120.0 };
        let rows = roster::load_roster_doc(self.store);
        roster::last_seen(self.store, name, roster::seat_row(name, &rows)).is_some_and(|seen| (0.0..fresh_s).contains(&(now - seen)))
    }

    /// posttime.py `_held_line`: the sender's line for an addressee the owner has rested, read through the seat domain's
    /// one rest reader (`look::rest_record`: gen3 seats/rest.py read, at `seats.rest_dir` from chat's cached settings) and
    /// said in its one `phrase` (rest.py:126, the owner's words plain; laundered of control characters only, as every
    /// line chat prints). An unreadable record holds as resting and says UNKNOWN; an absent or ended rest says nothing.
    pub(crate) fn held_line(&self, name: &str, now: f64) -> Option<String> {
        use fleetd_seats::wake::{rest, Reader};
        let say = |s: &str, cap: usize| crate::names::clip(launder(s).replace('\t', " ").trim(), cap);
        match crate::look::rest_record(self.store, self.settings, name) {
            Reader::Absent => None,
            Reader::Unknown(why) => {
                let reason = format!(
                    "the owner-rest record for {seat} is UNREADABLE ({why}): every waker holds as if the seat were resting, and no surface calls it RESTING; \u{60}fleet seat rest {seat} --end\u{60} rewrites it",
                    seat = say(name, 64),
                    why = say(&why, 240)
                );
                Some(self.settings.text("chat.rest_unknown_sender_line").replace("{seat}", &launder(name)).replace("{reason}", &reason))
            }
            Reader::Read(rec) if rest::over(&rec, now) => None,
            Reader::Read(rec) => Some(self.settings.text("chat.rest_held_sender_line").replace("{seat}", &launder(name)).replace("{reason}", &launder(&rest::phrase(&rec)))),
        }
    }

    /// Where a row addressed to `seat` goes while `seat` rests: None when it is not resting (no rest record, or one
    /// past its `until`), when `seats.rest_rows_to` is `hold`, or when no one but the seat and the sender is named.
    /// An unreadable rest record routes too: every waker holds on it as a rest. The target is the first name of duty 2's
    /// paging order (`fleetd_seats::lead::candidates`: the seat's room project's lead, the outbox project's lead, then
    /// `seats.integrator_seat`, each through its stand-in when it rests), then `stack.lead_seat`; the seat itself and
    /// the sender are passed over, so a lead never gets its own row back.
    pub(crate) fn rest_route(&self, seat: &str, now: f64) -> Option<String> {
        use fleetd_seats::duty::{ROWS_TO_DEFAULT, ROWS_TO_KEY};
        let mode = self.settings.foreign(ROWS_TO_KEY).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| ROWS_TO_DEFAULT.into());
        if mode.trim() != "lead" || !crate::look::rest_of(self.store, seat, now).0 {
            return None;
        }
        let record = self.seats.map(|s| s.record(seat)).unwrap_or_default();
        let setting = |key: &str| self.settings.foreign(key);
        let lead = self.settings.foreign("stack.lead_seat").and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty());
        fleetd_seats::lead::candidates(self.store.settings_root(), Some(&self.store.chat_dir), &record, &setting, now)
            .into_iter()
            .chain(lead)
            // 12-12 (reach.rs row 57716352 measured the same hole on the review rerouter): a route target duty 2's
            // census reads down (Gone, Crashed) takes the row nowhere, exactly as unanswered as the rested seat it
            // left; the next live name in the paging order takes it instead. `down_of` is cached a candidate an answer.
            .find(|c| !recipient_matches(c, seat) && !recipient_matches(c, &self.me.name) && self.down_of(c).is_none())
    }

    /// Each JOINED addressee that rests gains its route target as a further addressee, stamped `routed_from` with the
    /// rested seat: the row is owed to the target at once and still to the rested seat when it returns (the text keeps its
    /// name). A target the row already addresses is not added twice.
    fn route_rested(&self, caps: &mut Vec<Value>, rows: &Map<String, Value>, failed: bool, now: f64) {
        let rested: Vec<String> = caps
            .iter()
            .filter(|c| c.get("error").is_none_or(Value::is_null) && c.get("membership").and_then(Value::as_str) == Some("JOINED"))
            .filter_map(|c| c.get("canonical").and_then(Value::as_str).map(str::to_owned))
            .collect();
        for seat in rested {
            let Some(to) = self.rest_route(&seat, now) else { continue };
            let named = |c: &Value| c.get("canonical").and_then(Value::as_str).is_some_and(|n| recipient_matches(n, &to));
            if caps.iter().any(named) {
                continue;
            }
            let mut cap = self.capability(&to, rows, failed);
            cap.insert("routed_from".into(), json!(seat));
            caps.push(Value::Object(cap));
        }
    }

    /// The sender's line for an addressee whose row the post routed to `to` (`chat.rest_routed_sender_line`): the
    /// rest's own phrase, and who holds the row now. None when the seat no longer reads resting.
    pub(crate) fn routed_line(&self, seat: &str, to: &str, now: f64) -> Option<String> {
        use fleetd_seats::wake::{rest, Reader};
        let reason = match crate::look::rest_record(self.store, self.settings, seat) {
            Reader::Absent => return None,
            Reader::Read(rec) if rest::over(&rec, now) => return None,
            Reader::Read(rec) => launder(&rest::phrase(&rec)),
            Reader::Unknown(why) => format!("UNREADABLE as a rest record ({}), which every waker holds as a rest", launder(&why)),
        };
        Some(self.settings.text("chat.rest_routed_sender_line").replace("{seat}", &launder(seat)).replace("{reason}", &reason).replace("{to}", &launder(to)))
    }

    /// post.py echo: (lines, notes) after the append.
    pub fn echo(&self, row: &Map<String, Value>, room: &str, typed: bool, to: Option<&str>, wrote: bool) -> (Vec<String>, Vec<String>) {
        let verifier = Verifier::new(self.store);
        let line = if wrote && !crate::render::truthy(row.get("react")) {
            let has_reply_to = crate::render::truthy(row.get("reply_to"));
            let has_rts = crate::render::truthy(row.get("rts"));
            if !has_reply_to && !has_rts {
                fmt(row, &verifier, None, None)
            } else if has_reply_to {
                let parent_id = crate::render::py_str(&row["reply_to"]);
                let parent = crate::span_index::find_last_obj_by_id_path(
                    &self.store.room_path(room),
                    &parent_id,
                )
                .ok()
                .flatten();
                match parent.as_ref() {
                    Some(p) if !crate::render::truthy(p.get("react")) => {
                        let refs = [p, row];
                        let index = Index::of(&refs);
                        fmt(row, &verifier, Some(&index), None)
                    }
                    None => {
                        let refs = [row];
                        let index = Index::of(&refs);
                        fmt(row, &verifier, Some(&index), None)
                    }
                    Some(_) => {
                        let checked = read_checked(self.store, room);
                        let refs = checked.refs();
                        let index = Index::of(&refs);
                        fmt(row, &verifier, Some(&index), None)
                    }
                }
            } else {
                let checked = read_checked(self.store, room);
                let refs = checked.refs();
                let index = Index::of(&refs);
                fmt(row, &verifier, Some(&index), None)
            }
        } else {
            let checked = read_checked(self.store, room);
            let refs = checked.refs();
            let index = Index::of(&refs);
            fmt(row, &verifier, Some(&index), None)
        };
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        if crate::render::truthy(row.get("dm")) {
            let mut notes = Vec::new();
            if typed {
                notes.push(format!("fleet chat dm: sent typed FYI by your explicit declaration; it does not wake {}. Leave an actionable DM untyped or declare [ACT]; absence of ask words is never an FYI type", to.unwrap_or("")));
            }
            if wrote {
                notes.extend(self.wake_notes(row, Some(room)));
            }
            return (vec![format!("fleet chat [dm] {line}"), format!("fleet chat: id {id}")], notes);
        }
        let mut lines = vec![format!("fleet chat [{room}] {line}")];
        lines.extend(disclosure(row));
        let mut notes = Vec::new();
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if !address::declared_fyi(text) && (crate::render::truthy(row.get("addressees")) || crate::render::truthy(row.get("rfrom"))) {
            if let Some(lead) = self.report_lead(text) {
                notes.push(REPORT_HINT.replace("%s", &lead));
            }
        }
        if wrote {
            notes.extend(self.wake_notes(row, Some(room)));
        }
        notes.extend(self.ghost_mention_notes(row));
        lines.push(format!("fleet chat: id {id}"));
        (lines, notes)
    }

    /// post.py report_lead: the report verb a row leads with, past its leading tokens.
    fn report_lead(&self, text: &str) -> Option<String> {
        if text.trim().is_empty() {
            return None;
        }
        let lead = address::lead_tokens(text);
        let low = text[lead.len()..].to_lowercase();
        for word in self.settings.words("chat.report_leads") {
            let w = word.to_lowercase();
            if let Some(after) = low.strip_prefix(w.as_str()) {
                if after.chars().next().is_none_or(|c| !crate::address::py_word(c)) {
                    return Some(word.clone());
                }
            }
        }
        None
    }

    /// post.py ghost_mention_notes.
    fn ghost_mention_notes(&self, row: &Map<String, Value>) -> Vec<String> {
        let (rows, failed) = roster::roster_checked(self.store);
        if failed || rows.is_empty() {
            return Vec::new();
        }
        let known = roster::registered_names(&rows, self.now());
        let folded: std::collections::BTreeSet<String> = known.iter().map(|n| n.to_lowercase()).collect();
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for cap in row.get("addressees").and_then(Value::as_array).into_iter().flatten() {
            let membership = cap.get("membership").and_then(Value::as_str).unwrap_or("");
            if cap.get("error").is_some_and(|e| !e.is_null()) || !matches!(membership, "ABSENT" | "REGISTERED") {
                continue;
            }
            let raw = cap.get("raw").and_then(Value::as_str).unwrap_or("").trim_end_matches('.').to_string();
            let parent = address::split(&raw).map(|p| p.0).unwrap_or_else(|| raw.clone());
            if raw.is_empty() || folded.contains(&parent.to_lowercase()) || !seen.insert(raw.to_lowercase()) {
                continue;
            }
            if let Some(record) = roster::register_record(self.store, &parent) {
                out.push(format!("fleet chat: @{} is a {} that has no roster row, so this row does not wake it; the row was still written. {}", launder(&raw), registered_kind(&record), seat_door(&record, &parent)));
                continue;
            }
            out.push(format!("fleet chat: @{} names no registered seat, so this row addresses nobody by it; the row was still written{}", launder(&raw), suggest(&raw, &known)));
        }
        out
    }
}

/// post.py _notice_recipients: two or more leading @tokens (past any [TAG]s) are a notice's recipient run.
pub fn notice_recipients(text: &str) -> bool {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() && tokens[i].starts_with('[') && tokens[i].ends_with(']') {
        i += 1;
    }
    let mut lead = 0;
    while i < tokens.len() && tokens[i].starts_with('@') && tokens[i].len() > 1 {
        lead += 1;
        i += 1;
    }
    lead >= 2
}

/// post.py _SEALED_MARKER: the [YIELD|HOLD|DONE|ABORT] a text ends with.
fn sealed_marker(text: &str) -> Option<String> {
    let t = text.trim_end();
    let inner = t.strip_suffix(']')?;
    let open = inner.rfind('[')?;
    let word = &inner[open + 1..];
    ["YIELD", "HOLD", "DONE", "ABORT"].contains(&word).then(|| word.to_string())
}

fn registered_kind(record: &Map<String, Value>) -> &'static str {
    if record.get("harness").and_then(Value::as_str) == Some("vendor-cli") { "known vendor-cli seat" } else { "registered seat" }
}

fn seat_door(record: &Map<String, Value>, seat: &str) -> String {
    if record.get("harness").and_then(Value::as_str) == Some("vendor-cli") {
        return format!("A vendor-cli seat reads its pane, not a chat lane: \u{60}fleet seat where {seat}\u{60} names the pane handle, and the pane host's own send types into it (the host contract's \u{60}send(handle, text, enter)\u{60}).");
    }
    format!("No chat waiter of it has joined, so nothing wakes it by chat: \u{60}fleet seat where {seat}\u{60} names its pane and its state.")
}

/// {rested seat (folded): the seat its row was routed to}, from the addressees the post stamped `routed_from`.
fn routed_of(row: &Map<String, Value>) -> std::collections::BTreeMap<String, String> {
    row.get("addressees").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| Some((c.get("routed_from")?.as_str()?.to_lowercase(), c.get("canonical")?.as_str()?.to_owned())))
        .collect()
}

/// post.py disclosure: what the post found of each address.
pub fn disclosure(row: &Map<String, Value>) -> Vec<String> {
    let mut lines = Vec::new();
    for cap in row.get("addressees").and_then(Value::as_array).into_iter().flatten() {
        let raw = cap.get("raw").map(crate::render::py_str).unwrap_or_default();
        let membership = cap.get("membership").and_then(Value::as_str).unwrap_or("");
        if let Some(from) = cap.get("routed_from").and_then(Value::as_str) {
            lines.push(format!("fleet chat: addressee @{} is {membership}, routed here for @{} while it rests; the post was written.", launder(&raw), launder(from)));
            continue;
        }
        if let Some(error) = cap.get("error").filter(|e| crate::render::truthy(Some(e))) {
            lines.push(format!("fleet chat: addressee @{raw} is MALFORMED — {}; the post was still written.", crate::render::py_str(error)));
        } else if crate::render::truthy(cap.get("subaddress")) {
            lines.push(format!("fleet chat: addressee @{} is a child subaddress — parent {membership}; addressed-only watcher is separate, parent delivery remains owed.", launder(&raw)));
        } else if membership == "JOINED" {
            let canon = cap.get("canonical").map(crate::render::py_str).unwrap_or_default();
            if !canon.is_empty() && canon != raw.to_lowercase() {
                lines.push(format!("fleet chat: addressee @{raw} is JOINED as {canon} — a rename alias still inside its window; the post was written."));
            } else {
                lines.push(format!("fleet chat: addressee @{raw} is JOINED — a current roster row exists; the post was written."));
            }
        } else if membership == "ABSENT" {
            lines.push(format!("fleet chat: addressee @{raw} is ABSENT — no current roster row; the post was still written."));
        } else if membership == "REGISTERED" {
            lines.push(format!("fleet chat: addressee @{raw} is REGISTERED — a seat register record and no chat roster row; the post was still written."));
        } else if cap.get("evidence").and_then(Value::as_str) == Some("empty") {
            lines.push(format!("fleet chat: addressee @{raw} is UNKNOWN — no seat has joined this box yet, so membership cannot be determined; the post was still written."));
        } else {
            lines.push(format!("fleet chat: addressee @{raw} is UNKNOWN — the roster could not be read, so membership cannot be determined; the post was still written."));
        }
    }
    lines
}

/// tags.LiveChecks: the records a tagged row's check reads. The roster and the rooms are this crate's; the task board, lanes
/// and trunk ancestry are the work source's (duty 8 and duty 4, ledger py_file:fleetd/lanesread.py), which no resident binds
/// here yet, so they answer UNKNOWN as gen3's do when `lanesread.bound()` is None.
impl crate::tags::Checks for Poster<'_> {
    fn task(&self, _reference: &str) -> (crate::tags::Answer, String) {
        (crate::tags::Answer::Unknown, crate::tags::NO_WORK_SOURCE.into())
    }
    fn task_closed(&self, reference: &str) -> (crate::tags::Answer, String) {
        self.task(reference)
    }
    fn lane(&self, reference: &str) -> (crate::tags::Answer, String) {
        self.task(reference)
    }
    fn landed(&self, reference: &str) -> (crate::tags::Answer, String) {
        self.task(reference)
    }
    fn seat(&self, name: &str) -> (crate::tags::Answer, String) {
        use crate::tags::Answer;
        let name = name.strip_prefix("seat:").unwrap_or(name);
        let (rows, failed) = roster::roster_checked(self.store);
        let now = self.now();
        let mut names: Vec<String> = rows.keys().cloned().collect();
        for key in rows.keys() {
            names.extend(roster::alias_names(key, &rows, now));
        }
        if crate::names::names_match(name, names.iter()) || crate::names::names_match(name, self.owner_names().iter()) {
            return (Answer::Yes, name.to_string());
        }
        if failed {
            (Answer::Unknown, "the roster did not read".into())
        } else {
            (Answer::No, format!("no seat {name} on the roster"))
        }
    }
    fn row(&self, reference: &str, room: Option<&str>) -> (crate::tags::Answer, String) {
        use crate::tags::Answer;
        if room.is_some_and(|r| self.resolve_ref(r, reference).is_some()) {
            return (Answer::Yes, reference.to_string());
        }
        match crate::locate::locate_rows(self.store, &[reference.to_string()], "verdict").pop() {
            Some(Ok(_)) => (Answer::Yes, reference.to_string()),
            Some(Err(why)) if why == format!("no message matches id {}", crate::locate::py_quote(reference.trim())) => (Answer::No, format!("no row {reference}")),
            Some(Err(why)) => (Answer::Unknown, why),
            None => (Answer::Unknown, "the rooms did not read".into()),
        }
    }
}

/// How far back from a room file's end `last_post_at` looks: a recent post sits in its tail, and a DOWN claim reads no more.
const POSTED_TAIL_BYTES: u64 = 512 * 1024;

/// The time of `seat`'s newest row in the room file `path` (its `from` and `ts`), read from the file's last
/// `POSTED_TAIL_BYTES`, else None. Unsigned evidence of life only: it can suppress a DOWN line, never make one.
pub(crate) fn last_post_at(path: &std::path::Path, seat: &str) -> Option<f64> {
    use std::io::{Read, Seek, SeekFrom};
    // fail-open-allow: an unreadable room file is no evidence of life, so the DOWN verdict stands (this read can only suppress).
    let mut fh = std::fs::File::open(path).ok()?;
    let len = fh.metadata().ok()?.len();
    let start = len.saturating_sub(POSTED_TAIL_BYTES);
    fh.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    fh.take(POSTED_TAIL_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    // A cut first line (start > 0) is no row; serde refuses it and the scan moves on.
    text.lines().rev().find_map(|line| {
        if !line.contains(seat) { return None; }
        let row: Value = serde_json::from_str(line).ok()?;
        (row.get("from").and_then(Value::as_str) == Some(seat)).then_some(())?;
        crate::readop::parse_ts_epoch(row.get("ts").and_then(Value::as_str)?).map(|t| t as f64)
    })
}

#[cfg(test)]
#[path = "postop_room_guard_tests.rs"]
mod room_name_guard_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn poster(dir: &std::path::Path) -> (ChatStore, Settings, WakePlane) {
        (ChatStore::new(dir.join("chat"), dir), Settings::new(dir), WakePlane::new())
    }

    /// post.py: `got["v"] != 1`, Python's equality, so a custody record of version 1.0 or true reads.
    #[test]
    fn a_post_key_record_whose_version_is_a_float_one_reads() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-postkey-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.json");
        let row = json!({"id": "r1", "text": "hi"});
        let sign_hex = crypto::hex_encode(&canonical_row_bytes(&row).unwrap());
        for (v, reads) in [(json!(1), true), (json!(1.0), true), (json!(true), true), (json!("1"), false)] {
            let record = json!({"v": v, "key_hash": "a".repeat(64), "request_hash": "b".repeat(64),
                                "prepared": {"room": "r", "row": row, "sign_hex": sign_hex}, "committed": null});
            std::fs::write(&path, record.to_string()).unwrap();
            assert_eq!(Poster::read_post_key(&path).is_ok(), reads, "v {v}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The held line reads the one rest record under `seats.rest_dir` from chat's cached settings, at the fleet global dir
    /// the front binds as chat's settings root (on 1f13f991a it read `<state root>/settings.json`, which the front does not
    /// have, so it looked in the default folder under the state root and said nothing), and a null `kind` is an owner pause.
    #[test]
    fn the_held_line_reads_the_rest_dir_setting_under_the_fleet_global() {
        let global = std::env::temp_dir().join(format!("fleetd-chat-rest-dir-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(global.join("rest-custom")).unwrap();
        std::fs::write(global.join("settings.json"), json!({"seats.rest_dir": "rest-custom"}).to_string()).unwrap();
        std::fs::write(global.join("rest-custom").join("napper.json"),
            json!({"v": 1, "seat": "napper", "by": "owner", "kind": null, "because": "back at \"noon\"", "at": 100}).to_string()).unwrap();
        let store = ChatStore::new(state_root.join("chat"), &state_root).with_settings_root(&global);
        let (settings, wake) = (store.settings(), WakePlane::new());
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        // The held line is now the sender's line only for a row the post did not route (a DM, `seats.rest_rows_to` hold, or
        // no lead but the sender, owner 12-12): a room row to a resting seat says `chat.rest_routed_sender_line` instead.
        let held = p.held_line("napper", 1000.0).expect("a standing rest under seats.rest_dir is held");
        assert!(held.contains("@napper is RESTING (owner pause since 1970-01-01T00:01:40Z: \"back at \"noon\"\"; recorded by owner)"), "{held}");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// The held line says the seat domain's one `phrase` (gen3 seats/rest.py:126): the owner's words plain, a quote, a tab
    /// and a trailing space kept as written. On 1f13f991a chat spelled its own phrase, turning the tab to a space and trimming.
    #[test]
    fn the_held_line_says_the_one_phrase_plain() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rest-phrase-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let rests = store.global_dir.join(".state").join("seat-rest");
        std::fs::create_dir_all(&rests).unwrap();
        let rec = json!({"v": 1, "seat": "napper", "by": "owner", "kind": null, "because": "back at \"noon\"\tafter lunch ", "at": 100, "until": 5000});
        std::fs::write(rests.join("napper.json"), rec.to_string()).unwrap();
        let want = fleetd_seats::wake::rest::phrase(&serde_json::from_value(rec).unwrap());
        assert_eq!(want, "RESTING (owner pause since 1970-01-01T00:01:40Z: \"back at \"noon\"\tafter lunch \"; recorded by owner; until 1970-01-01T01:23:20Z)");
        let held = p.held_line("napper", 1000.0).expect("a standing rest is held");
        assert!(held.contains(&format!("@napper is {want}")), "{held}");
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// Owner 12-12 (meta f27ad3cb, the generalize skill: "an arrested seat ... its rows are routed at once and a notice is
    /// left"): a room row to a resting seat gains the seat's lead as an addressee stamped `routed_from`, so the lead owes
    /// it now and the rested seat still owes it on its return, and the sender is told where it went. Red before: the row
    /// carried only @napper and the sender read "its deliveries are held". A row to a live seat is unchanged;
    /// `seats.rest_rows_to` hold keeps the old held line; a sender who is the only lead is never handed its own row.
    #[test]
    fn a_post_to_a_resting_seat_lands_with_its_lead_and_the_sender_is_told() {
        let setup = |tag: &str, settings: Value| {
            let dir = std::env::temp_dir().join(format!("fleetd-chat-route-{tag}-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
            std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
            std::fs::write(dir.join("chat").join(".roster.json"), json!({"napper": {}, "calm": {}, "lead-seat": {}, "a": {}}).to_string()).unwrap();
            std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
            let rests = dir.join(".state").join("seat-rest");
            std::fs::create_dir_all(&rests).unwrap();
            std::fs::write(rests.join("napper.json"), json!({"v": 1, "seat": "napper", "by": "owner",
                "because": "every agy account is at its weekly floor", "at": 100, "until": 4.0e9}).to_string()).unwrap();
            dir
        };
        let caller = |name: &str| Caller { name: name.into(), public_key_hex: String::new(), principal_id: None, project_id: None };
        let cap_of = |row: &Map<String, Value>, seat: &str| row.get("addressees").and_then(Value::as_array).into_iter().flatten()
            .find(|c| c.get("canonical").and_then(Value::as_str) == Some(seat)).cloned();
        let now = epoch_now();

        let dir = setup("lead", json!({"seats.integrator_seat": "lead-seat"}));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, caller("a"));
        let ready = p.prepare("post", &["@napper please run the gen3 driver".into()], None, "ops", "aa0000000001", None).unwrap();
        let row = ready["row"].as_object().unwrap().clone();
        let routed = cap_of(&row, "lead-seat").expect("the resting seat's lead is an addressee");
        assert_eq!(routed["routed_from"], json!("napper"), "{routed}");
        assert_eq!(routed["membership"], json!("JOINED"), "{routed}");
        assert!(crate::needs_act::addresses(&settings, &row, &["lead-seat".to_string()]), "the lead owes the row now");
        assert!(crate::needs_act::addresses(&settings, &row, &["napper".to_string()]), "the rested seat still owes it on its return");
        let notes = p.wake_notes(&row, Some("ops"));
        let line = notes.iter().find(|n| n.contains("@napper")).unwrap_or_else(|| panic!("{notes:?}"));
        assert!(line.contains("@napper is RESTING (") && line.contains("until ") && line.contains("routed to @lead-seat"), "{line}");
        assert!(!notes.iter().any(|n| n.contains("its deliveries are held")), "a routed row is not told held: {notes:?}");
        assert!(disclosure(&row).iter().any(|l| l.contains("@lead-seat is JOINED, routed here for @napper")), "{:?}", disclosure(&row));

        // A row to a live seat is unchanged: one addressee, nothing routed.
        let live = p.prepare("post", &["@calm look".into()], None, "ops", "aa0000000002", None).unwrap();
        let caps = live["row"]["addressees"].as_array().cloned().unwrap_or_default();
        assert!(caps.len() == 1 && caps[0].get("routed_from").is_none(), "{caps:?}");

        // The lead posting to the seat it covers is not handed its own row back: held, as before.
        let lead = Poster::new(&store, &settings, &wake, caller("lead-seat"));
        assert_eq!(lead.rest_route("napper", now), None);
        let own = lead.prepare("post", &["@napper look".into()], None, "ops", "aa0000000003", None).unwrap();
        assert!(cap_of(own["row"].as_object().unwrap(), "lead-seat").is_none(), "{own:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // seats.rest_rows_to hold: the rows wait for its resume and the sender reads held.
        let dir = setup("hold", json!({"seats.integrator_seat": "lead-seat", "seats.rest_rows_to": "hold"}));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, caller("a"));
        let held = p.prepare("post", &["@napper look".into()], None, "ops", "aa0000000004", None).unwrap();
        let row = held["row"].as_object().unwrap().clone();
        assert!(cap_of(&row, "lead-seat").is_none(), "{row:?}");
        assert!(p.wake_notes(&row, Some("ops")).iter().any(|n| n.contains("its deliveries are held")), "held under hold");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rested_addressee_is_told_held_and_an_unreadable_rest_unknown() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rest-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let rests = store.global_dir.join(".state").join("seat-rest");
        std::fs::create_dir_all(&rests).unwrap();
        assert_eq!(p.held_line("calm", 1000.0), None, "no rest record: nothing to say");
        std::fs::write(rests.join("napper.json"), br#"{"v":1,"seat":"napper","by":"owner","because":"lunch","at":100}"#).unwrap();
        // Held, not routed: this store names no lead (no project, no `seats.integrator_seat`, no `stack.lead_seat`), so the
        // post has nowhere to route a row and the sender is told it waits (owner 12-12: routed when a lead reads).
        assert_eq!(p.rest_route("napper", 1000.0), None, "no lead is named, so nothing routes");
        let held = p.held_line("napper", 1000.0).expect("a standing rest is held");
        assert!(held.contains("@napper is RESTING (owner pause since 1970-01-01T00:01:40Z: \"lunch\"; recorded by owner)"), "{held}");
        std::fs::write(rests.join("napper.json"), br#"{"v":1,"seat":"napper","by":"owner","because":"lunch","at":100,"until":500}"#).unwrap();
        assert_eq!(p.held_line("napper", 1000.0), None, "a rest past its until is over");
        std::fs::write(rests.join("broken.json"), b"{not json").unwrap();
        let unknown = p.held_line("broken", 1000.0).expect("an unreadable rest holds");
        assert!(unknown.contains("delivery hold is UNKNOWN") && unknown.contains("UNREADABLE"), "{unknown}");
        let notes = p.wake_notes(&{
            let mut m = Map::new();
            m.insert("from".into(), Value::String("a".into()));
            m.insert("text".into(), Value::String("@napper look".into()));
            m.insert("dm".into(), Value::String("broken".into()));
            m
        }, None);
        assert!(notes.len() == 1 && notes[0].ends_with("No pane wake typed."), "{notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DEAF addressee with no parked wait and no live registry row gets the "no live beacon" note; a COVERED one (a
    /// waiting row whose pid is running) gets none. This is the tooth on `wake_notes`'s use of the real census: the
    /// registry reader decides, not a bare "not parked here" guess.
    #[test]
    fn wake_notes_names_only_an_addressee_the_census_reads_deaf() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-wakenotes-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let row = |seat: &str| {
            let mut m = Map::new();
            m.insert("from".into(), Value::String("a".into()));
            m.insert("text".into(), Value::String(format!("@{seat} look")));
            let mut cap = Map::new();
            cap.insert("canonical".into(), Value::String(seat.into()));
            cap.insert("membership".into(), Value::String("JOINED".into()));
            m.insert("addressees".into(), Value::Array(vec![Value::Object(cap)]));
            m
        };
        // No registry, nothing parked: the addressee reads DEAF and gets the note.
        let deaf = p.wake_notes(&row("ghost"), None);
        assert_eq!(deaf.len(), 1, "{deaf:?}");
        assert!(deaf[0].contains("ghost") && deaf[0].contains("no live beacon"), "{deaf:?}");

        // A live registry row for "seat" (our own pid, waiting, ended null): the census reads COVERED, so no note.
        let beacons = crate::beacons::registry_dir(&store.global_dir);
        std::fs::create_dir_all(&beacons).unwrap();
        let pid = std::process::id();
        std::fs::write(beacons.join(format!("seat.{pid}.json")), br#"{"seat":"seat","phase":"waiting","ended":null}"#).unwrap();
        let covered = p.wake_notes(&row("seat"), None);
        assert!(covered.is_empty(), "a covered addressee is not reported deaf: {covered:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mention rings the addressee's one-shot wait, which then leaves the plane before the post's own echo asks whether the
    /// addressee can be woken. The ring is the wake: the addressee reads re-arming, never "no live beacon" (12-08 10:14 PT, a
    /// seat read that note as "seat dead" and nearly duplicated two live seats' work). Past beacons.rearm_grace_s with no
    /// re-arm it reads deaf again.
    #[test]
    fn a_seat_whose_one_shot_wait_the_post_just_rang_is_not_named_deaf() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rang-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let seed = [0x21u8; 32];
        let pk = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: pk, principal_id: None, project_id: None });
        let room = "ops";
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let req = crate::wait::WaitRequest {
                    seat: "xray".into(), session: None, primary: room.into(), ambient: false, follow: false,
                    kind: Some("once".into()), token: None, release: None, hold_ms: 20_000, pid: None, start: None, rings_max: 8,
                };
                wake.wait(&store, &req, Instant::now() + Duration::from_secs(30), None)
            });
            let t0 = Instant::now();
            while !wake.parked("xray") {
                assert!(t0.elapsed() < Duration::from_secs(20), "the wait never parked");
                std::thread::sleep(Duration::from_millis(5));
            }
            let row = json!({"ts": "2026-12-08T18:14:00Z", "from": "a", "text": "@xray look at this", "id": "0123456789abcdef",
                             "addressees": [{"raw": "xray", "canonical": "xray", "membership": "JOINED"}]});
            let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&row).unwrap()));
            let (stored, target, wrote) = p.commit(&row, room, Some(&sig), false).map_err(|r| r.text).expect("the post commits");
            let rang = waiter.join().expect("waiter thread").unwrap_or_else(|r| panic!("the wait answers: {:?} {:?}", r.reason, r.detail));
            assert!(rang.ring.is_some(), "the mention rings the one-shot wait: {rang:?}");
            assert!(!wake.parked("xray"), "a one-shot wait that rang has left the plane");
            let (_, notes) = p.echo(&stored, &target, false, None, wrote);
            assert!(!notes.iter().any(|n| n.contains("xray has no live beacon")), "the post's own ring is not deafness: {notes:?}");
            let grace = settings.number("beacons.rearm_grace_s");
            let later = crate::readop::now_epoch_f64() + grace + 1.0;
            assert!(deaf(&p, "xray", later).is_some_and(|w| w.starts_with("no live beacon")), "past the re-arm grace, never re-armed, it reads deaf again");
            wake.wait_down("xray", None);
            assert!(deaf(&p, "xray", crate::readop::now_epoch_f64()).is_some(), "an explicit stop forgets the ring: no grace after it");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wake census's DEAF why for `name`, or None when a wake reaches it (`Poster::wake_verdict` read as DEAF or not).
    fn deaf(p: &Poster<'_>, name: &str, now: f64) -> Option<String> {
        p.wake_verdict(name, now).filter(|(verdict, _)| verdict == crate::beacons::DEAF).map(|(_, why)| why)
    }

    /// Duty 2's seat side as the post door reads it: only `down_verdict` answers, per seat.
    type DownRow = (String, Option<bool>, Map<String, Value>);
    struct Census(std::collections::BTreeMap<&'static str, DownRow>);

    impl crate::beaconcensus::SeatSide for Census {
        fn procs(&self) -> crate::beaconcensus::Procs { Default::default() }
        fn record(&self, _seat: &str) -> Map<String, Value> { Map::new() }
        fn facts(&self, _seat: &str) -> crate::beaconcensus::SeatFacts { Default::default() }
        fn prove(&self, _pid: u64) -> Option<crate::beaconcensus::Proof> { None }
        fn alive(&self, _row: &Value) -> bool { false }
        fn rest(&self, _seat: &str, _now: f64) -> (&'static str, String) { ("", String::new()) }
        fn hookless(&self, _record: &Map<String, Value>) -> bool { false }
        fn last_turn(&self, _session: Option<&str>, _now: f64) -> Option<f64> { None }
        fn turn_opened(&self, _session: &str, _now: f64) -> Result<Option<f64>, String> { Err("unread".into()) }
        fn process_start(&self, _seat: &str, _record: &Map<String, Value>) -> Result<f64, String> { Err("unread".into()) }
        fn down_verdict(&self, seat: &str) -> Option<DownRow> { self.0.get(seat).cloned() }
    }

    /// One seat mid-turn by its hook record: its one-shot rang and exited long past the re-arm grace, and its hook record
    /// has a call after its last turn end, inside beacon_doorbell.busy_hook_s.
    fn mid_turn(store: &ChatStore, seat: &str, now: f64) {
        let beacons = crate::beacons::registry_dir(&store.global_dir);
        std::fs::create_dir_all(&beacons).unwrap();
        let body = json!({"seat": seat, "phase": "waiting", "armed": now - 4000.0, "ended": now - 3000.0, "ended_how": "once"});
        std::fs::write(beacons.join(format!("{seat}.999999999.json")), body.to_string()).unwrap();
        let path = store.chat_dir.join(".roster.json");
        std::fs::create_dir_all(&store.chat_dir).unwrap();
        let mut roster: Map<String, Value> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        roster.insert(seat.into(), json!({"seat": seat, "session": format!("s-{seat}")}));
        std::fs::write(&path, Value::Object(roster).to_string()).unwrap();
        let d = store.global_dir.join(".state").join("reflex-state").join(format!("s-{seat}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("counters.json"), json!({"call-at": now - 10.0, "turn-opened-at": now - 40.0, "turn-ended-at": now - 900.0}).to_string()).unwrap();
    }

    fn addressed(seat: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("from".into(), Value::String("a".into()));
        m.insert("text".into(), Value::String(format!("@{seat} look")));
        m.insert("addressees".into(), json!([{"canonical": seat, "membership": "JOINED"}]));
        m
    }

    fn me() -> Caller {
        Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None }
    }

    /// The liveness veto (gen3 chatread/beacons.py:600-609; rescued from lane/gen5-d2-beacon-liveness-1208 1200cf5c32). A
    /// crashed seat's last hook edge stays inside beacon_doorbell.busy_hook_s for up to 300 s; without this veto the post door
    /// reads it "mid-turn: hears it at its next hook", a wrong-allow, since no hook will ever fire. Duty 2's census reading
    /// it down makes it DEAF, "program down"; a census reading it not down keeps it BUSY and says so; no census bound keeps
    /// it BUSY naming the census UNKNOWN; a fresh presence beat beside a DOWN verdict is the verdict's blind spot.
    #[test]
    fn a_mid_turn_seat_reads_deaf_only_when_duty_2_reads_its_program_down() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-veto-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        for seat in ["crashed", "working", "blind", "vendor"] {
            mid_turn(&store, seat, now);
        }
        let down = |state: &str| (state.to_owned(), Some(true), Map::new());
        let census = Census([("crashed", down("Crashed")), ("vendor", down("Gone"))].into_iter().collect());
        let p = Poster::new(&store, &settings, &wake, me()).with_seats(Some(&census));
        let (verdict, why) = p.wake_verdict("crashed", now).expect("nothing is parked here");
        assert_eq!(verdict, crate::beacons::DEAF, "{why}");
        assert!(why.contains("program down (Crashed)") && !why.contains("mid-turn"), "{why}");
        let notes = p.wake_notes(&addressed("crashed"), None);
        assert!(notes.len() == 1 && notes[0].contains("crashed has no live beacon (program down (Crashed)"), "{notes:?}");
        let (verdict, why) = p.wake_verdict("working", now).expect("nothing is parked here");
        assert_eq!(verdict, crate::beacons::BUSY, "{why}");
        assert!(why.starts_with(crate::beacons::MID_TURN) && why.contains("duty 2's census does not read its program down"), "{why}");
        assert!(p.wake_notes(&addressed("working"), None).is_empty());
        // A DOWN verdict beside a presence beat younger than chat.roster_fresh_s: the seat's own client is calling now.
        let seen = store.state_path("seen", &format!(".seen.{}", crate::store::seat_key("vendor")));
        std::fs::create_dir_all(seen.parent().unwrap()).unwrap();
        std::fs::File::create(&seen).unwrap().set_modified(fleetd_infra::time::safe_system_time(now - 5.0)).unwrap();
        assert_eq!(p.wake_verdict("vendor", now).unwrap().0, crate::beacons::BUSY);
        // No census bound: the program is not ruled down, and the why says so.
        let unbound = Poster::new(&store, &settings, &wake, me());
        let (verdict, why) = unbound.wake_verdict("blind", now).expect("nothing is parked here");
        assert_eq!(verdict, crate::beacons::BUSY, "{why}");
        assert!(why.contains("duty 2's program census is UNKNOWN"), "{why}");
        assert_eq!(unbound.down_of("crashed"), None, "no census bound, no DOWN claim");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row the seat posted in this post's room inside chat.recipient_posted_fresh_s refuses a stale DOWN verdict for the
    /// wake note exactly as it does for the RECIPIENT DOWN line (12-09 ~12:00Z example-org-inc-codex): one claim, both lines.
    #[test]
    fn a_row_posted_in_the_room_refuses_a_stale_down_for_the_wake_note_too() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-posted-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        assert!(settings.number("chat.recipient_posted_fresh_s") > 120.0, "the shipped window");
        mid_turn(&store, "poster", now);
        let room = store.room_path("ops");
        std::fs::create_dir_all(room.parent().unwrap()).unwrap();
        let row = json!({"from": "poster", "ts": crate::readop::epoch_ts((now - 30.0) as i64), "text": "still here"});
        std::fs::write(&room, format!("{row}\n")).unwrap();
        let census = Census([("poster", ("Crashed".to_owned(), Some(true), Map::new()))].into_iter().collect());
        let p = Poster::new(&store, &settings, &wake, me()).with_seats(Some(&census));
        assert_eq!(p.down_claim("poster", Some("ops"), now), None, "its own row in this room is evidence of life");
        let (verdict, why) = p.wake_verdict_in("poster", now, Some("ops")).expect("nothing is parked here");
        assert_eq!(verdict, crate::beacons::BUSY, "{why}");
        assert!(why.contains("duty 2's census does not read its program down") && !why.contains("program down ("), "{why}");
        // Another room holds no row of its: the verdict stands there.
        assert!(p.down_claim("poster", Some("elsewhere"), now).is_some());
        assert_eq!(p.wake_verdict_in("poster", now, Some("elsewhere")).unwrap().0, crate::beacons::DEAF);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The one-shot reachability tooth (12-08 07:33Z: invites to fleet-codex, fleet-rebuild-neon and
    /// fleet-gen5-transition-expert read "no live beacon" while all three had posted inside the hour; rescued from
    /// lane/gen5-d2-beacon-liveness-1208 cf1c0ff047). A seat whose one-shot rang and exited long past the re-arm grace and
    /// that is now in a turn hears an addressed row at its next hook, so the post door reads it not deaf and says nothing;
    /// only a seat with no waiter AND no turn activity inside beacon_doorbell.busy_hook_s reads DEAF.
    #[test]
    fn a_one_shot_seat_mid_turn_is_reachable_and_only_a_quiet_one_reads_no_live_beacon() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-midturn-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let window = settings.number("beacon_doorbell.busy_hook_s");
        assert!(window > 60.0, "gen3's live-turn window: {window}");
        let row = |seat: &str| {
            let mut m = Map::new();
            m.insert("from".into(), Value::String("a".into()));
            m.insert("text".into(), Value::String(format!("@{seat} look")));
            m.insert("addressees".into(), json!([{"canonical": seat, "membership": "JOINED"}]));
            m
        };
        // Every seat's one-shot rang and exited long past the re-arm grace: no waiter, no WAKING.
        let beacons = crate::beacons::registry_dir(&store.global_dir);
        std::fs::create_dir_all(&beacons).unwrap();
        let mut roster = Map::new();
        for seat in ["busy", "quiet", "posted", "closed"] {
            let body = json!({"seat": seat, "phase": "waiting", "armed": now - 4000.0, "ended": now - 3000.0, "ended_how": "once"});
            std::fs::write(beacons.join(format!("{seat}.999999999.json")), body.to_string()).unwrap();
            roster.insert(seat.into(), json!({"seat": seat, "session": format!("s-{seat}")}));
        }
        std::fs::create_dir_all(&store.chat_dir).unwrap();
        std::fs::write(store.chat_dir.join(".roster.json"), Value::Object(roster).to_string()).unwrap();
        let counters = |seat: &str, doc: Value| {
            let d = store.global_dir.join(".state").join("reflex-state").join(format!("s-{seat}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("counters.json"), doc.to_string()).unwrap();
        };
        let beat = |seat: &str, at: f64| {
            let path = store.state_path("seen", &format!(".seen.{}", crate::store::seat_key(seat)));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let f = std::fs::File::create(&path).unwrap();
            f.set_modified(fleetd_infra::time::safe_system_time(at)).unwrap();
        };
        // (1) A hook turn in progress: a call after its last turn end, inside the window.
        counters("busy", json!({"call-at": now - 10.0, "turn-opened-at": now - 40.0, "turn-ended-at": now - 900.0}));
        assert_eq!(deaf(&p, "busy", now), None, "a mid-turn seat hears the row at its next hook");
        assert!(p.wake_notes(&row("busy"), None).is_empty(), "a mid-turn addressee is not reported deaf");
        // (2) No waiter and nothing inside the window: its last call and turn end are older than the window, no fresh beat.
        counters("quiet", json!({"call-at": now - window - 900.0, "turn-ended-at": now - window - 800.0}));
        beat("quiet", now - window - 700.0);
        let quiet = p.wake_notes(&row("quiet"), None);
        assert_eq!(quiet.len(), 1, "{quiet:?}");
        assert!(quiet[0].contains("quiet has no live beacon"), "{quiet:?}");
        // (2b) A stale hook record and a fresh presence beat: gen3 reads only the hook record, and prints "no live beacon"
        // for a seat whose only evidence is its own chat calls (chat_contract oracles), so a beat alone reads DEAF.
        counters("posted", json!({"call-at": now - 90_000.0, "turn-ended-at": now - 89_000.0}));
        beat("posted", now - 30.0);
        assert!(deaf(&p, "posted", now).is_some());
        // (2c) A call inside the window that a recorded turn end follows: the turn closed since, and it reads DEAF.
        counters("closed", json!({"call-at": now - 40.0, "turn-ended-at": now - 20.0}));
        assert!(deaf(&p, "closed", now).is_some());
        // (3) A live waiter reads covered (our own pid, waiting, ended null).
        let pid = std::process::id();
        std::fs::write(beacons.join(format!("quiet.{pid}.json")), br#"{"seat":"quiet","phase":"waiting","ended":null}"#).unwrap();
        assert_eq!(deaf(&p, "quiet", now), None);
        assert!(p.wake_notes(&row("quiet"), None).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_reads_gen3s_flags_and_keeps_a_body_flag_as_text() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-parse-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = p.parse("post", &w(&["--room", "ops", "use", "--room", "x", "here"]), None).unwrap();
        assert_eq!((got.room.as_deref(), got.text.as_str()), (Some("ops"), "use --room x here"));
        let got = p.parse("post", &w(&["hello", "--dm", "bob"]), None).unwrap();
        assert_eq!((got.dm.as_deref(), got.text.as_str()), (Some("bob"), "hello"));
        let got = p.parse("reply", &w(&["3", "--room", "ops", "on it"]), None).unwrap();
        assert_eq!((got.reference.as_deref(), got.text.as_str()), (Some("3"), "on it"));
        assert!(p.parse("post", &w(&["--measured", "--inferred", "x"]), None).unwrap_err().text.contains("ONE basis"));
        assert!(p.parse("post", &w(&["--subject", "x"]), None).unwrap_err().text.contains("no subject field"));
        let _ = fs::remove_dir_all(&dir);
    }
}
