//! The sender's door every row passes, a post's and the meld door's alike (`door_text`, `seal`): shortcodes expand
//! (emoji.rs), the outbound secret guard (outboundguard.rs) and the padded-sha guard (shaguard.rs) refuse, and the tag door
//! (tags.rs) seals a tagged row or sends it as speech with a note; the commit holds the outbound guard and the sealed field again.

use crate::address;
use crate::names::{canonical, recipient_matches, seat_label};
use fleetd_infra::argv::suggest;
use fleetd_infra::text::repr;
use fleetd_seats::record::Register;
use crate::render::{fmt, launder, Index, Row, Verifier};
use crate::roster;
use crate::rows::read_checked_render;
use crate::settings::Settings;
use crate::store::{canonical_row_bytes, commit_stamp, dm_room, is_machine, is_service_name, now_ts, slug, ChatStore, DM_PREFIX};
use crate::wait::WakePlane;
use fleetd_infra::crypto;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::Instant;

/// A post that does not go: its stderr text and exit code (post.py Refused, rc 2 unless named).
#[derive(Debug)]
pub struct Refused {
    pub text: String,
    pub rc: i64,
}

use fleetd_infra::time::now_epoch as epoch_now;

fn no(text: impl Into<String>) -> Refused {
    Refused { text: text.into(), rc: 2 }
}

pub(crate) use crate::needs_act::owner_names;

pub(crate) fn valid_row_id(id: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex_range(id, 12, 64)
}

/// Maximum length (in ASCII bytes) of a room name excluding an optional single leading `#`.
/// Canonical room slugs cap at 60 chars (`store::slug`); 64 matches `names::is_seat_token` and
/// refuses clobbered room dumps or prose before `store::slug` can silently truncate them.
pub const MAX_ROOM_NAME_LEN: usize = 64;

/// The address `fleet chat rooms` prints for a room of a joined home: `LINE:ID`, the line's name and the room's id over
/// there, each at most [`MAX_ROOM_NAME_LEN`] (`fleetd_line::far` `Far::lent` builds it). No room here bears a colon, so only
/// the post door takes it, and only to hand it to the line (`afar`): `store::slug` would make a room here of it.
fn joined_address(room: &str) -> bool {
    room.split_once(':').is_some_and(|(line, id)| !line.starts_with('#') && validate_room_name(line).is_ok() && !id.starts_with('#') && validate_room_name(id).is_ok())
}

/// What `--room` of a post may say: a room here, or the address of one of a joined home.
fn validate_post_room(raw: &str) -> Result<(), String> {
    if joined_address(raw.strip_prefix('#').unwrap_or(raw)) { Ok(()) } else { validate_room_name(raw) }
}

/// Validate a raw room name passed to `fleet chat post`/`reply` (`--room` or request `room`).
///
/// Accepts an optional single leading `#`, followed by `1..=64` ASCII chars in `[A-Za-z0-9._-]`
/// starting with `[A-Za-z0-9]`. Refuses empty strings, whitespace (spaces, tabs, CR, LF),
/// control characters, invalid punctuation (e.g. `[`, `]`, `/`, `:`, `##`), leading `.`/`_`/`-`,
/// and values over `MAX_ROOM_NAME_LEN` bytes so `store::slug` never silently turns a clobbered
/// variable or room-read dump into a truncated junk room.
pub fn validate_room_name(raw: &str) -> Result<(), String> {
    let body = raw.strip_prefix('#').unwrap_or(raw);
    let prefix = crate::names::clip(&crate::render::launder(raw), 64);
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

/// A complete local append is visible even if its durability barrier failed.
/// Keep that outcome until the room and operation-key locks are both free.
struct Appended {
    stored: Map<String, Value>,
    target: String,
    wrote: bool,
    local_ack: Option<R<()>>,
}

/// The caller as the front proved it.
#[derive(Clone)]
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
    down_seen: std::sync::Mutex<std::collections::BTreeMap<String, Down>>,
    /// The task record a row's `task/N` is read from ([`crate::whose`]); None where nothing binds it.
    rows: Option<&'a crate::whose::RowReader>,
    pane: Option<PaneWaker<'a>>,
    party: bool,
    read_any_lane: bool,
    helper: Option<String>,
    helper_to: Option<String>,
    /// Shared-room home owned by `ChatDuty` and shared with `Console` so local CLI posts bump the same `change` counter
    /// that open `/v1/stream` lines watch.
    shared: Option<&'a crate::fleets::Shared>,
    /// The names a shared-room post left out because the room holds nobody of them; taken by the next `echo`.
    shared_named: std::sync::Mutex<Vec<String>>,
    /// What waits for an answer of this seat; None where no line is bound.
    questions: Option<&'a Questions>,
    elsewhere: Option<&'a Elsewhere>,
}

/// A question that came to an agent here from a room over a line (fleetd-line) and has no answer yet.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    /// Our row that asks it.
    pub row: String,
    pub asker: String,
    /// It is the owner's own row ([`crate::post::his_row`]); every other asker is somebody elsewhere, whatever name he bears.
    pub his: bool,
    pub asked: String,
}
/// Those that stand in `room` for `seat`; None when what the lines keep does not read.
pub type Questions = std::sync::Arc<dyn Fn(&str, &str) -> Option<Vec<Question>> + Send + Sync>;

/// What the post door asks the lines about words of a seat (fleetd-line `say`).
pub struct Afar<'a> {
    /// The word of `--room`; None: only the way to who is named is asked for.
    pub room: Option<&'a str>,
    pub seat: &'a str,
    pub helper: Option<&'a str>,
    /// A room here has that name.
    pub known: bool,
    /// Whom the words address, and whether each is known to nobody here.
    pub names: &'a dyn Fn() -> Vec<(String, bool)>,
    /// For a commit the row's id and text.
    pub post: Option<(&'a str, &'a str)>,
}
/// The lines' word about it. None: it is for a room here. Ok: it goes to a room of another home, and what the sender hears.
pub type Elsewhere = std::sync::Arc<dyn Fn(&Afar) -> Option<Result<String, String>> + Send + Sync>;
/// The stamp of a row that goes to a room of another home, and is written in none here.
const ELSEWHERE: &str = "elsewhere";

/// The post door's pane waker: the beacon census whose waker types, and the pane side it types through.
pub type PaneWaker<'a> = (&'a crate::beaconcensus::Beacons, &'a (dyn crate::beaconpass::PaneSide + Send + Sync));

/// A recorded seat whose program duty 2's census reads gone: `(state, saved, record)` (`SeatSide::down_verdict`).
pub(crate) type Down = Option<(String, Option<bool>, Map<String, Value>)>;

impl<'a> Poster<'a> {
    pub fn new(store: &'a ChatStore, settings: &'a Settings, wake: &'a WakePlane, me: Caller) -> Self {
        Poster { store, settings, wake, me, seats: None, down_seen: Default::default(), rows: None, pane: None, party: true, read_any_lane: false, helper: None, helper_to: None, shared: None, shared_named: Default::default(), questions: None, elsewhere: None }
    }

    /// Bind the open questions of the lines ([`Questions`]).
    pub fn with_questions(mut self, questions: Option<&'a Questions>) -> Self {
        self.questions = questions;
        self
    }

    /// Bind the joined rooms of other homes ([`Elsewhere`]).
    pub fn with_elsewhere(mut self, elsewhere: Option<&'a Elsewhere>) -> Self {
        self.elsewhere = elsewhere;
        self
    }

    /// `id`: the row's, whose words go now; without it they are only asked about.
    fn afar(&self, room: &str, local: bool, text: &str, id: Option<&str>) -> Option<Result<String, String>> {
        let names = || {
            // Beside a rooms' writer nobody here can say who is unknown; and who asked by the line is answered here.
            let writer = crate::outbox::has_writer(&self.store.global_dir);
            address::addressed_tokens(text).iter().filter(|t| !address::broadcast_token(&format!("@{t}"))).map(|t| {
                let name = address::split(t).map_or_else(|| t.trim_end_matches('.').to_owned(), |parts| parts.0);
                let unknown = !writer && self.unknown_here(&name) && !self.asked_from_afar(room, &name);
                (name, unknown)
            }).collect()
        };
        self.elsewhere.and_then(|ask| ask(&Afar { room: Some(room), seat: &self.me.name, helper: self.helper.as_deref(), known: local, names: &names, post: id.map(|id| (id, text)) }))
    }

    fn stands_here(&self, room: &str) -> bool {
        crate::shared_rooms::project_for(self.settings, room).is_some() || crate::shared_rooms::effective_room_path(self.store, self.settings, room).exists()
    }

    /// The open questions of `room` that this seat was shown whole: one it never read is not what it answers. None: unknown.
    fn asked_here(&self, room: &str) -> Option<Vec<Question>> {
        let Some(questions) = self.questions else { return Some(Vec::new()) };
        let mut open = questions(room, &self.me.name)?;
        if !open.is_empty() {
            let mut shown = crate::delivery::whole_ids(self.store, &self.me.name)?;
            shown.extend(crate::delivery::handed_ids(self.store, &self.me.name));
            open.retain(|q| shown.contains(&q.row));
        }
        Some(open)
    }

    /// Whether `name`, written with an @, is that of who asked it, and whether it can mean nobody else: the owner is meant by his
    /// own question alone, and a name that somebody here bears is not surely somebody elsewhere.
    fn asker(&self, question: &Question, name: &str) -> (bool, bool) {
        let low = name.to_lowercase();
        let owner = low == "owner" || self.owner_names().contains(&low);
        let bare = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
        let named = [Some(question.asker.as_str()), question.asker.split_whitespace().next()].into_iter().flatten().any(|n| bare(n) == bare(name));
        if question.his { (owner, owner) } else { (named, named && !owner && self.unknown_here(name)) }
    }

    /// Bind the shared-room handle (`ChatDuty::shared`) so local CLI posts bump the same `change` counter as `/v1/stream`.
    pub fn with_shared(mut self, shared: Option<&'a crate::fleets::Shared>) -> Self {
        self.shared = shared;
        self
    }

    pub fn with_helper(mut self, helper: Option<String>) -> Self {
        self.helper = helper.filter(|h| crate::delivery::valid_helper_id(h));
        self
    }

    /// Whether the caller is a meld party (a proved seat identity, not a `seat_id: null` service/unit identity).
    pub fn with_party(mut self, party: bool) -> Self {
        self.party = party;
        self
    }

    pub(crate) fn is_party(&self) -> bool {
        self.party
    }

    pub fn with_pane(mut self, pane: Option<PaneWaker<'a>>) -> Self {
        self.pane = pane;
        self
    }

    pub fn with_rows(mut self, rows: Option<&'a crate::whose::RowReader>) -> Self {
        self.rows = rows;
        self
    }

    /// Whose the row's work is, where it hands an expert another seat's ([`crate::whose`]).
    fn whose_note(&self, row: &Map<String, Value>, dm: Option<&str>) -> Option<String> {
        let (global, chat_dir) = (self.store.settings_root(), self.store.chat_dir.as_path());
        let whose = crate::whose::Whose { global, state_root: &self.store.global_dir, chat_dir, settings: self.settings, rows: self.rows };
        whose.of_text(&self.me.name, dm, fleetd_infra::chat_lead::heard(row).unwrap_or(""))
    }

    /// The post door reading duty 2's process census for each addressee's program.
    pub fn with_seats(mut self, seats: Option<&'a dyn crate::beaconcensus::SeatSide>) -> Self {
        self.seats = seats;
        self
    }

    /// The caller proved `chat.read_any_lane`: every DM lane is its to read, private owner messages included.
    pub fn with_read_any_lane(mut self, read_any_lane: bool) -> Self {
        self.read_any_lane = read_any_lane;
        self
    }

    /// The role `seat`'s registry record names; None for no record, no role, or a door with no registry bound.
    pub(crate) fn seat_role(&self, seat: &str) -> Option<String> {
        self.seats?.record(seat).get("role").and_then(Value::as_str).filter(|r| !r.is_empty()).map(str::to_string)
    }

    /// Whether `seat`'s registry record marks a TEST seat/stand-in (`fleetd_seats::record::is_test_seat`).
    pub(crate) fn is_test_seat(&self, seat: &str) -> bool {
        self.seats.is_some_and(|s| fleetd_seats::record::is_test_seat(&s.record(seat)))
    }

    /// Whether duty 2's census is bound to this door.
    pub(crate) fn reads_seats(&self) -> bool {
        self.seats.is_some()
    }
}

const ROW_FIELDS: [&str; 29] = [ELSEWHERE,
    "ts", "from", "text", "id", "addressees", "dm", "dm_display", "slot", "reply_to", "rts", "rfrom", "rtext", "display_from",
    "meld_marker", "foreign", "tagged", "hold_why", "relay_owner", "routed_to", "helper", "helper_to", "ambient",
    crate::ownerproof::FIELD, crate::modelstamp::FIELD, crate::meld::MELD_UNTIL, fleetd_infra::outside::LABEL, fleetd_infra::outside::MEMBER_LABEL,
    fleetd_infra::outside::LET_IN,
];
const FOREIGN_FLAGS: [(&str, &str); 4] = [
    ("--foreign-service", "service"),
    ("--foreign-channel", "channel"),
    ("--foreign-author", "author"),
    ("--foreign-id", "remote_id"),
];
const ONLY_ROOMS: &str = "chat.only_rooms";
const BASES: [&str; 3] = ["measured", "inferred", "unverified"];

/// The four `--hold-why` words as the usage lines print them. They are read from `holdguard::REASONS`, the one list
/// the guard, the parser (`holdguard::hold_why_word`) and the commit's own re-ask read: the usage strings once
/// carried their own copy and printed three of the four, so a reader following the usage found `in-progress` refused
/// by the very line that told him the flag was there.
pub fn hold_why_usage() -> String {
    crate::holdguard::REASONS.join("|")
}
const FOREIGN_OWNER: &str = "--foreign-owner";
const BODY_VALUED: [&str; 12] = [
    "--room", "--seat", "--dm", "--reply-to", "--body-file", "--hold-why", "--relay-owner", "--foreign-service",
    "--foreign-channel", "--foreign-author", "--foreign-id", FOREIGN_OWNER,
];
const BODY_BARE: [&str; 8] = [crate::rowask::FLAG, "--to-integrator", "--stdin", "--clear", "--require-recipient", "--measured", "--inferred", "--unverified"];
const BODY_TAIL_VALUED: [&str; 10] = [
    "--room", "--seat", "--dm", "--reply-to", "--hold-why", "--relay-owner", "--foreign-service", "--foreign-channel",
    "--foreign-author", "--foreign-id",
];
const POST_KNOWN: [&str; 15] = [
    "--room", "--seat", "--dm", "--reply-to", "--to-integrator", "--body-file", "--stdin", "--require-recipient", "--hold-why",
    "--relay-owner", "--foreign-service", "--foreign-channel", "--foreign-author", "--foreign-id", FOREIGN_OWNER,
];
fn post_flag_usage() -> String {
    format!("<text...> [--room R] [--seat S] [--dm SEAT] [--reply-to <id|n>] [--to-integrator] [--body-file FILE] [--stdin] [--require-recipient] [--hold-why {}] [--relay-owner OWNER_RECORD_ID] [--foreign-service S --foreign-channel C --foreign-author A --foreign-id M [--foreign-owner ACCOUNT]]", hold_why_usage())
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
        let tail: Vec<&str> = BODY_TAIL_VALUED.iter().copied().chain([crate::rowask::FLAG]).collect();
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
        // An account is leading metadata only, never a flag lifted from the end of a message.
        if args.0[k].0 == FOREIGN_OWNER || spelled.contains(&args.0[k].0.as_str()) {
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

fn dash_refusal(label: &str) -> Refused {
    no(format!(
        "fleet chat {label}: the whole message is only {}, so it asks for standard input, and nothing was on it — nothing was sent.\
         \n  Give the text as arguments, pipe the body on stdin (`--stdin`), or use <<'EOF' with no text argument.",
        repr("-")
    ))
}

/// `room` is the room the positional word named, when it named one: the ONE case where a positional word beside a piped body is not a second body.
pub(crate) fn one_body(text: String, body: Option<&str>, label: &str, room: Option<&str>, stdin_named: bool) -> R<String> {
    let Some(body) = body else {
        if text == "-" {
            return Err(dash_refusal(label));
        }
        return Ok(text);
    };
    let room_named_it = stdin_named && room.is_some_and(|r| r == text.as_str());
    if !text.is_empty() && !room_named_it {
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
    pub stdin: bool,
    pub text: String,
}

fn pop_hold_why(args: &mut Words) -> R<Option<String>> {
    pop_hold_why_as(args, "post")
}

fn pop_hold_why_as(args: &mut Words, label: &str) -> R<Option<String>> {
    let Some(value) = args.pop_value("--hold-why") else { return Ok(None) };
    crate::holdguard::hold_why_word(value.as_deref(), &format!("fleet chat {label}")).map(Some).map_err(no)
}

pub(crate) fn take_hold_why(args: &mut Vec<String>, label: &str) -> R<Option<String>> {
    let mut words = Words(args.iter().map(|w| (w.clone(), false)).collect());
    let got = pop_hold_why_as(&mut words, label)?;
    *args = words.0.into_iter().map(|(w, _)| w).collect();
    Ok(got)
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
    if let Some(owner) = args.pop_value(FOREIGN_OWNER) {
        let Some(owner) = owner.filter(|v| !v.starts_with('-') && !args.has(FOREIGN_OWNER)) else {
            return Err(no("fleet chat post: --foreign-owner takes one account id"));
        };
        named.insert("owner".into(), Value::String(owner));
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
    fn positional_room(&self, word: Option<&str>, label: &str, room_named: bool, body_elsewhere: bool) -> R<Option<String>> {
        let Some(word) = word.filter(|w| !w.is_empty() && !w.starts_with('-')) else { return Ok(None) };
        let resolved = crate::roomname::key(self.settings, word);
        if !crate::shared_rooms::effective_room_path(self.store, self.settings, &resolved).exists() {
            return Ok(None);
        }
        if body_elsewhere && !room_named {
            return Ok(Some(resolved));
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
    pub fn parse(&mut self, verb: &str, args: &[String], body: Option<&str>) -> R<Parsed> {
        let mut args = Words(args.iter().map(|w| (w.clone(), false)).collect());
        protect(&mut args, if verb == "post" { 0 } else { 1 });
        let mut out = Parsed::default();
        let room_named = args.has("--room");
        if let Some(value) = args.pop_value("--room") {
            match value {
                Some(v) if !v.is_empty() && !v.starts_with('-') => {
                    validate_post_room(&v).map_err(no)?;
                    out.room = Some(crate::roomname::key(self.settings, v.strip_prefix('#').unwrap_or(&v)));
                }
                other => {
                    let got = other
                        .filter(|v| !v.is_empty())
                        .map(|v| {
                            let prefix = crate::names::clip(&crate::render::launder(&v), 64);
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
        if let Some(i) = args.find(crate::rowask::FLAG) {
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
            let text = one_body(args.joined(1).trim().to_string(), body, "dm", None, out.stdin)?;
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
        let body_elsewhere = args.has("--stdin") || args.has("--body-file") || args.is(1, &["--"])
            || (body.is_none() && args.0.len() == 2 && args.at(1).is_some_and(|w| w.trim().contains(char::is_whitespace)));
        if out.dm.is_none() && !args.is(0, &["--"]) {
            if let Some(word) = self.positional_room(args.at(0), verb, room_named, body_elsewhere)? {
                out.room = Some(word);
                args.0.remove(0);
            }
        }
        let escaped = args.at(0) == Some("--") && !args.0[0].1;
        let literal = escaped && args.has("--stdin");
        out.stdin = args.has("--stdin") && !literal;
        if !escaped {
            if let Some(i) = args.find("--stdin") {
                args.0.remove(i);
            }
        }
        // Before the body-flag check: an unknown leading flag starts the "body", and it is the fault to name.
        refuse_leading_flags(&mut args, 0, &POST_KNOWN, "post", &post_flag_usage(), true)?;
        if !escaped && !literal {
            // --body-file still refuses here: its value is a PATH, and a trailing path cannot be told from body text.
            for flag in ["--body-file", "--stdin"] {
                if args.has(flag) {
                    return Err(no(format!("fleet chat: {flag} appeared AFTER the body began, so it would either be sent as text or silently eaten — nothing was sent. Put options before the message, or write \u{60}--\u{60} before the body to send the token literally.")));
                }
            }
        }
        let positional = args.joined(0).trim().to_string();
        let text = one_body(positional, body, "post", out.room.as_deref().or(out.dm.as_deref()), out.stdin)?;
        if text.trim().is_empty() {
            return Err(no(post_usage()));
        }
        out.text = text;
        Ok(out)
    }

    fn now(&self) -> i64 {
        crate::readop::now_epoch()
    }

    /// machine.owner_names, of this door's settings.
    pub(crate) fn owner_names(&self) -> Vec<String> {
        owner_names(self.settings)
    }

    /// post.py owner_route_refusal: a DM to the owner has no lane.
    fn owner_route_refusal(&self, to: Option<&str>) -> Option<String> {
        let to = to?;
        let name = to.trim().trim_start_matches('@').to_lowercase();
        if name.starts_with('-') {
            return Some(format!("fleet chat: {} is read as a mistyped option, not a name: no name starts with a dash. Nothing was sent.\n  Send it as: fleet dm NAME -- 'text'", repr(&launder(to.trim()))));
        }
        self.owner_names().contains(&name).then(|| {
            "fleet chat: a DM addressed to the owner reaches nobody — he is not a seat, and a lane for him never delivers. Nothing was sent.\n  To reach him: fleet seat shout --need \"<one line>\" (his phone).\n  Or post in a room and @name him: his chat page shows it to him.".to_string()
        })
    }

    fn owner_lane_open(&self, seat: &str) -> bool {
        let names = self.owner_names();
        let lane = dm_room(seat);
        let target = self.store.resolve_dm_target(&lane).unwrap_or(lane);
        read_checked_render(self.store, &target).rows.iter().any(|row| {
            row.get("from")
                .and_then(Value::as_str)
                .is_some_and(|from| names.contains(&from.trim().trim_start_matches('@').to_lowercase()))
        })
    }

    /// The names under which the person of `lane` wrote in it, each with that row's id, the last one first. That he did opens the lane for this agent's
    /// answer, as the owner's own row opens its lane with him.
    fn person_of(&self, lane: &str) -> Vec<(String, String)> {
        if !crate::store::is_person_lane(lane) { return Vec::new(); }
        read_checked_render(self.store, lane).rows.iter().rev()
            .filter(|row| row.get("foreign").is_some_and(|f| f["person"]["id"].is_string()))
            .filter_map(|row| Some((row.get("from")?.as_str()?.to_owned(), row.get("id")?.as_str()?.to_owned()))).collect()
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

    /// A seat `chat.only_rooms` holds to its rooms (one on trial) posts nowhere else, by any verb.
    fn room_refusal(&self, room: &str) -> Option<String> {
        let words = self.settings.words(ONLY_ROOMS);
        let mine: Vec<&str> = words.iter().filter_map(|w| w.split_once('=')).filter(|(seat, _)| recipient_matches(&self.me.name, seat.trim()))
            .map(|(_, r)| r.trim().trim_start_matches('#')).collect();
        let here = slug(room.trim_start_matches('#'));
        if mine.is_empty() || mine.iter().any(|r| slug(r) == here) {
            return None;
        }
        Some(format!("fleet chat: {} posts only in #{} for now (setting {ONLY_ROOMS}), not in {room}. Nothing was sent.\n  Say it there: fleet chat post --room {} <text...>", seat_label(&self.me.name), mine.join(", #"), mine[0]))
    }

    /// Why this seat may not write `row` to `room`: the rooms it is held to, or an order passed on as the owner's with no record.
    fn send_refusal(&self, row: &Map<String, Value>, room: &str) -> Option<String> {
        self.room_refusal(room).or_else(|| crate::ownerproof::relay_refusal(self.store, self.settings, &self.me.name, row, room))
    }

    /// posttime.destination: a retired product's room lands in the room that replaced it.
    fn destination(&self, room: &str) -> String {
        /// Retired product room names redirected to the replacement room.
        const RETIRED_ROOMS: &[&str] = &["helm"];
        /// Target room for messages addressed to a retired product room.
        const RETIRED_ROOM_TARGET: &str = "fleet";
        if RETIRED_ROOMS.iter().any(|r| *r == slug(room)) {
            RETIRED_ROOM_TARGET.to_string()
        } else {
            room.to_string()
        }
    }

    /// post.py _resolve_against: (canonical, display) or the refusal.
    /// A former name of a seat is that seat: a word sent to it goes to today's name.
    fn resolve_against(store: &ChatStore, to: &str, rows: &Map<String, Value>) -> Result<(String, String), String> {
        let shown = to.trim().trim_start_matches('@').to_string();
        let Some(canon) = canonical(to) else {
            return Err(format!("recipient {} must be 1-64 chars of [A-Za-z0-9._-] — the exact seat token", repr(&shown)));
        };
        let hits: Vec<&String> = rows.keys().filter(|k| recipient_matches(k, &canon)).collect();
        match hits.as_slice() {
            [one] => Ok((one.to_lowercase(), one.to_string())),
            [] => Ok(match roster::renamed(store.fleet_global(), Some(rows)).get(&canon) {
                Some(now) => (now.to_lowercase(), now.clone()),
                None => (canon, shown),
            }),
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
    pub(crate) fn recipient_capability(store: &ChatStore, raw: &str, rows: &Map<String, Value>, failed: bool) -> Map<String, Value> {
        let empty = Map::new();
        let mut cap = Map::new();
        cap.insert("raw".into(), json!(raw));
        match Self::resolve_against(store, raw, if failed { &empty } else { rows }) {
            Err(error) => {
                cap.insert("canonical".into(), Value::Null);
                cap.insert("error".into(), json!(error));
                cap.insert("membership".into(), json!("UNKNOWN"));
                cap.insert("evidence".into(), json!("malformed"));
            }
            Ok((canon, _)) => {
                let (membership, evidence) = if failed {
                    ("UNKNOWN", "read-failed")
                } else if rows.keys().any(|k| recipient_matches(&canon, k)) {
                    ("JOINED", "populated")
                } else if roster::register_record(store, &canon).is_some() {
                    ("REGISTERED", if rows.is_empty() { "empty" } else { "populated" })
                } else if rows.is_empty() {
                    ("UNKNOWN", "empty")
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
    /// The addressee capabilities of `text`'s @-tokens, then of each name in `also` the text does not name (a store
    /// reply's parent sender): the stamp the signed post writes and the store writer's route (`restroute::stamp`) reads.
    pub(crate) fn addressee_caps(store: &ChatStore, text: &str, also: &[String], rows: &Map<String, Value>, failed: bool) -> Vec<Value> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for token in address::addressee_tokens(&address::strip_code_spans(text)).into_iter().chain(also.iter().cloned()) {
            let raw = token.trim_end_matches('.').to_string();
            if raw.is_empty() || address::is_broadcast(&format!("@{raw}")) || !seen.insert(raw.to_lowercase()) {
                continue;
            }
            let parts = address::split(&raw);
            let mut cap = Self::recipient_capability(store, parts.as_ref().map_or(raw.as_str(), |p| p.0.as_str()), rows, failed);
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
        if failed || crate::outbox::has_writer(&self.store.global_dir) {
            return None;
        }
        let canon = canonical(name)?;
        let display = name.trim().trim_start_matches('@').to_string();
        let mut known = roster::registered_names(rows, self.now());
        if rows.is_empty() {
            // Before the first join the seat records name who there is; where they name nobody either, that is doubt.
            let records = self.store.global_dir.join("seats");
            known = Register::new(&records, &records).own_names().unwrap_or_default();
            if known.is_empty() {
                return None;
            }
        }
        if known.iter().any(|n| n.to_lowercase() == canon) || self.owner_names().contains(&canon) || is_service_name(self.settings, &canon) {
            return None;
        }
        let shown = format!("@{}", launder(&display));
        if self.keyed_service(&canon) {
            return None;
        }
        let record = roster::register_record(self.store, &canon);
        if record.is_some() && matches!(self.pane_woken(&canon), crate::beacons::Reading::Known(true)) {
            return None;
        }
        // An answer to what a person said to this agent alone must not end in a room for want of the way back.
        if let Some((_, row)) = crate::viewer::people_lanes(self.store, &self.me.name).iter().flat_map(|lane| self.person_of(lane)).find(|(name, _)| name.eq_ignore_ascii_case(&display)) {
            return Some(format!("fleet chat: {shown} is a person, not an agent, so no name of theirs is an address. Nothing was sent.\n  \u{60}fleet chat reply {row} 'TEXT'\u{60} answers what they wrote to you alone, and only they read it: never answer that in a room. In a room, write the name without the @."));
        }
        // A seat held to named rooms (`chat.only_rooms`) and a guest learn no name from outside them.
        if let Some(rooms) = self.held_to(rows) {
            let shares = |n: &&String| roster::seat_row(n, rows).is_some_and(|r| {
                r.get("home_room").into_iter().chain(r.get("rooms").and_then(Value::as_array).into_iter().flatten())
                    .filter_map(Value::as_str).any(|room| rooms.contains(&slug(room)))
            });
            let visible: Vec<String> = known.iter().filter(shares).cloned().collect();
            return Some(format!("fleet chat: nobody you may write to bears {shown}. Nothing was sent{}", suggest(&canon, &visible)));
        }
        if let Some(record) = record {
            return Some(format!("fleet chat: {shown} is a {} that has no roster row, so a chat row to it addresses nobody and would stay owed forever. Nothing was sent.\n  {}", registered_kind(&record), seat_door(&record, &shown[1..])));
        }
        let key = crate::roomname::key(self.settings, &canon);
        if self.store.room_path(&key).is_file() {
            let name = crate::roomname::shown(self.settings, &key);
            return Some(format!("fleet chat: {shown} is a room, not a seat. Nothing was sent.\n  `fleet chat post --room {name} 'TEXT'` writes there."));
        }
        // An agent of a home that a line joined: the way there is named.
        let names = || vec![(display.clone(), true)];
        if let Some(Err(way)) = self.elsewhere.and_then(|ask| ask(&Afar { room: None, seat: &self.me.name, helper: self.helper.as_deref(), known: false, names: &names, post: None })) {
            return Some(way);
        }
        let near = suggest(&canon, &known);
        if !near.is_empty() {
            return Some(format!("fleet chat: {shown} has no roster row, so a row addressed to it reaches nobody and would stay owed forever. Is it code? Put it between backticks, a diff in a fence of three, and it is no address. Nothing was sent{near}\n  \u{60}fleet chat seats --all\u{60} lists every seat on the roster."));
        }
        Some(format!("fleet chat: {shown} has no roster row, so a row addressed to it reaches nobody and would stay owed forever. Is it code? Put it between backticks, a diff in a fence of three, and it is no address. Nothing was sent, and no roster name is close to it.\n  \u{60}fleet chat seats --all\u{60} lists every seat on the roster."))
    }

    /// The rooms this seat is held to: its `chat.only_rooms` words, else a guest's own rooms; None for any other seat.
    fn held_to(&self, rows: &Map<String, Value>) -> Option<Vec<String>> {
        let words = self.settings.words(ONLY_ROOMS);
        let named: Vec<String> = words.iter().filter_map(|w| w.split_once('=')).filter(|(seat, _)| recipient_matches(&self.me.name, seat.trim()))
            .map(|(_, r)| slug(r.trim().trim_start_matches('#'))).collect();
        if !named.is_empty() {
            return Some(named);
        }
        self.seats.is_some_and(|s| s.guest(&self.me.name)).then(|| {
            let row = roster::seat_row(&self.me.name, rows);
            row.and_then(|r| r.get("rooms")).and_then(Value::as_array).into_iter().flatten()
                .chain(row.and_then(|r| r.get("home_room"))).filter_map(Value::as_str).map(slug).collect()
        })
    }

    /// No seat of this front's own roster, record or service list bears `name`: only a rooms' writer can say who does.
    pub(crate) fn unknown_here(&self, name: &str) -> bool {
        let (rows, failed) = roster::roster_checked(self.store);
        !failed && canonical(name).is_some_and(|c| {
            !rows.keys().any(|k| recipient_matches(k, &c)) && !self.owner_names().contains(&c) && !is_service_name(self.settings, &c)
                && !self.keyed_service(&c) && roster::register_record(self.store, &c).is_none()
        })
    }

    fn lead_addressee_refusal(&self, room: &str, text: &str, rows: &Map<String, Value>, failed: bool) -> Option<String> {
        // A room row before the first join is written and discloses what it found of each address.
        if rows.is_empty() {
            return None;
        }
        // Who can be called in a shared room its project says, agents of every Fleet among them, and never our roster.
        let held = match crate::shared_rooms::room_status(self.settings, room) {
            crate::shared_rooms::RoomStatus::Shared(project) => Some(crate::shared_rooms::Held::kept(self.store, &project)),
            _ => None,
        };
        address::addressed_tokens(text)
            .iter()
            .filter(|t| !address::broadcast_token(&format!("@{t}")))
            .find_map(|t| match &held {
                Some(held) => self.nobody_there_refusal(room, t, held),
                None => self.unknown_addressee_refusal(t, rows, failed).filter(|_| !self.asked_from_afar(room, t)),
            })
    }

    /// Refuses a row to somebody who is not among `held`, the names of its shared room; it says who is.
    fn nobody_there_refusal(&self, room: &str, name: &str, held: &crate::shared_rooms::Held) -> Option<String> {
        let name = address::split(name).map_or_else(|| name.to_owned(), |parts| parts.0);
        let mut there: Vec<String> = held.words().iter().map(|word| format!("@{}", launder(word))).collect();
        let his = name.eq_ignore_ascii_case(fleetd_infra::outside::ADMIN_NAME) || self.owner_names().contains(&name.to_lowercase());
        if his || there.is_empty() || held.stands_for(&name).is_some() {
            return None;
        }
        there.sort();
        let more = there.len().saturating_sub(20);
        there.truncate(20);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        Some(format!("fleet chat: nobody in the shared room #{} bears @{}, so a row addressed to it reaches nobody. Is it code? Put it between backticks, a diff in a fence of three, and it is no address. Nothing was sent.\n  In the room are {}{more}.", slug(room), launder(&name), there.join(", ")))
    }

    /// Whether `name` asked this seat something in `room` over a line, or may have: he is known to nobody here, and is reached.
    fn asked_from_afar(&self, room: &str, name: &str) -> bool {
        self.asked_here(room).is_none_or(|open| open.iter().any(|q| self.asker(q, name).0))
    }

    /// The room's rows, for a reply's parent (read.py resolve_ref).
    fn resolve_ref(&self, room: &str, reference: &str) -> Option<Row> {
        let reference = reference.trim();
        if reference.is_empty() {
            return None;
        }
        let shared_project = crate::shared_rooms::project_for(self.settings, room);
        let checked = if let Some(project) = shared_project {
            crate::shared_rooms::SharedRooms::for_store(self.store).read_checked_room(&project, room)
        } else {
            let room_path = self.store.room_path(room);
            if let Ok(Some(found)) =
                crate::span_index::resolve_reply_ref_path(&room_path, reference)
            {
                return found;
            }
            crate::rows::read_checked_path_render(self.store, &room_path)
        };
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

    /// What a room elsewhere asked in `room` ([`crate::post::from_a_room_elsewhere`]), where `row` is a reply to it.
    fn asked_afar(&self, room: &str, row: &Map<String, Value>) -> Option<Row> {
        let asked = row.get("reply_to").and_then(Value::as_str).and_then(|id| self.resolve_ref(room, id));
        asked.filter(crate::post::from_a_room_elsewhere)
    }

    /// Refuses `seat` an answer to a question that was put to somebody else here: the line carries the asked agent's
    /// own answer alone (fleetd-line `rows::answers`), so this one reached nobody.
    fn anothers_question(&self, asked: &Row, seat: &str) -> Option<String> {
        let whose: Vec<&str> = asked.get("to").and_then(Value::as_array)?.iter().filter_map(Value::as_str).collect();
        let mine = roster::aliases_for(self.store, seat);
        if !self.party || whose.is_empty() || whose.iter().any(|name| recipient_matches(name, seat) || mine.iter().any(|own| recipient_matches(name, own))) { return None; }
        let (whose, id) = (launder(&whose.join(", ")), launder(asked.get("id").and_then(Value::as_str).unwrap_or("?")));
        Some(format!("fleet chat: row {id} asks {whose}, not you, and only the answer of {whose} goes out to who asked. Nothing was sent: leave it to {whose}. To say something about it in this room, post it without --reply-to."))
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
        let located = crate::locate::locate_rows_for_seat(self.store, &[reference.to_string()], "reply", seat);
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
            let own_lane = crate::readop::dm_lane_allowed_for(self.store, &my_lanes, &where_);
            let is_party = is_sender || own_lane;
            if !is_party {
                return Err(no(format!("fleet chat reply: row {rid} is a DM in a private lane, so a room reply would put it before readers it was never for. Nothing was sent.")));
            }
            if let (true, Some(row), Some((name, _))) = (own_lane, parent.as_ref(), self.person_of(&where_).into_iter().next()) {
                let mut fields = Self::fields_of(row);
                fields.insert("dm".into(), json!(name));
                fields.insert("dm_display".into(), json!(name));
                let lane = self.store.resolve_dm_target(&where_).map_err(|e| no(format!("fleet chat reply: {e}; nothing was sent")))?;
                return Ok((lane, fields, vec![format!("fleet chat reply: row {rid} is in your lane with {name}, so the reply goes there")]));
            }
            if own_lane {
                if let Some(row) = parent.as_ref() {
                    let owner = row.get("from").and_then(Value::as_str).and_then(|from| {
                        let n = from.trim().trim_start_matches('@').to_lowercase();
                        self.owner_names().contains(&n).then(|| (n, from.trim().trim_start_matches('@').to_string()))
                    });
                    if let Some((owner, display)) = owner {
                        let mut fields = Self::fields_of(row);
                        fields.insert("dm".into(), json!(owner));
                        fields.insert("dm_display".into(), json!(display));
                        let shown = fields.get("reply_to").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(reference).to_string();
                        let note = format!("fleet chat reply: row {shown} is in {where_}, so the reply goes there");
                        return Ok((where_, fields, vec![note]));
                    }
                }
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
        let note = if let Some(parent_row) = parent.as_ref() {
            let aliases: Vec<String> = roster::aliases_for(self.store, seat).into_iter().collect();
            if crate::pending::is_ask(parent_row, &aliases) {
                format!("fleet chat reply: row {shown} is in #{where_}, and this reply closes it")
            } else {
                format!("fleet chat reply: row {shown} is in #{where_}, so the reply goes there")
            }
        } else {
            format!("fleet chat reply: row {shown} is in #{where_}, so the reply goes there")
        };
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
        const SUBADDRESS_LABEL_CAP: usize = 48;
        let value: String = value.trim_matches(|c| matches!(c, '.' | '_' | '-')).chars().take(SUBADDRESS_LABEL_CAP).collect();
        let value = value.trim_end_matches(['.', '_', '-']).to_string();
        (!value.is_empty()).then(|| format!("{seat}/{value}"))
    }

    /// delivery.touch_seen: the seat's presence beat.
    pub(crate) fn touch_seen(&self, seat: &str) {
        let path = self.store.state_path("seen", &format!(".seen.{}", crate::store::seat_key(seat)));
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        let _ = fleetd_infra::fs::open_no_follow(&path, &mut opts, true)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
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

    /// `Err` the refusal; `Ok` the note of a check the owner turned down (`judge.guard_modes`).
    fn hand_back(&self, text: &str, prog: &str, owner_reply: bool, counted: bool) -> Result<Option<String>, String> {
        use fleetd_store::settings::products::{fleet_at, guard_modes};
        if owner_reply || is_machine(&self.me.name) {
            return Ok(None);
        }
        let owners = self.owner_names();
        if owners.iter().any(|n| n.eq_ignore_ascii_case(&self.me.name)) {
            return Ok(None);
        }
        let global = self.store.fleet_global();
        fleetd_infra::owner_wait::hand_back_at(text, &owners, prog, || guard_modes(&fleet_at(global)), global, &self.me.name, counted)
    }

    /// meld.py _seal: one row the meld door builds and the client signs, with the fields a post's row has (`meld_marker`
    /// seals a turn the door's own rules marked, `tagged` the form the tag door sealed). -> {row, room, sign_hex[, note]}.
    pub(crate) fn seal(&self, room: &str, text: &str, client: Option<&Value>, marker: Option<&str>) -> R<Map<String, Value>> {
        self.seal_hold_why(room, text, client, marker, None)
    }

    pub(crate) fn seal_hold_why(&self, room: &str, text: &str, client: Option<&Value>, marker: Option<&str>, hold_why: Option<String>) -> R<Map<String, Value>> {
        match crate::shared_rooms::room_status(self.settings, room) {
            crate::shared_rooms::RoomStatus::Bad(why) => return Err(no(why)),
            crate::shared_rooms::RoomStatus::Shared(_) => {
                return Err(no(format!("fleet chat: #{} is a shared room; meld rows are not allowed in shared rooms — use plain post or reply.", slug(room))));
            }
            crate::shared_rooms::RoomStatus::Ordinary => {}
        }
        let seat = self.me.name.clone();
        let (text, _warned) = self.door_text(text, client, "fleet chat meld")?;
        let text = text.as_str();
        let handed_back = self.hand_back(text, "fleet chat meld", false, false).map_err(no)?;
        // holdguard at the meld door: a SPLIT on a commit closes with an outcome block the client says to fleetd
        // (meld.block) BEFORE the row commits, so a verdict refused only at commit would leave its block heard and the
        // room reading SPLIT with no row. Refused here, nothing is handed out; commit still asks (a client that skipped
        // the door).
        let mut notes = crate::holdguard::judge(self.store, self.settings, &seat, text, hold_why.as_deref(), crate::holdguard::Door::Meld, false).map_err(no)?;
        notes.extend(handed_back);
        let (rows, failed) = roster::roster_checked(self.store);
        let mut row = Map::new();
        row.insert("ts".into(), json!(now_ts()));
        row.insert("from".into(), json!(seat));
        row.insert("text".into(), json!(text));
        if let Some(why) = hold_why {
            row.insert("hold_why".into(), json!(why));
        }
        if let Some(display) = self.display_from(&seat, client.and_then(|c| c.get("label")).and_then(Value::as_str)) {
            row.insert("display_from".into(), json!(display));
        }
        let mut caps = Self::addressee_caps(self.store, text, &[], &rows, failed);
        self.route_rested(&mut caps, room, &rows, failed, epoch_now());
        self.stamp_shared_membership(&mut caps, room);
        if !caps.is_empty() {
            row.insert("addressees".into(), Value::Array(caps));
        }
        if let Some(marker) = marker {
            row.insert("meld_marker".into(), json!(marker));
        }
        if let Some(refusal) = self.send_refusal(&row, room) {
            return Err(no(refusal));
        }
        if let Some(stamp) = crate::modelstamp::owed(self.store, &seat, text) {
            row.insert(crate::modelstamp::FIELD.into(), stamp);
        }
        let (sealed, note) = crate::tags::door(text, &seat, Some(room), self);
        if let Some(field) = sealed {
            row.insert(crate::tags::FIELD.into(), field);
        }
        if let Some(resend) = self.resend_refusal(&row, room) {
            return Err(no1(resend));
        }
        let id = crypto::random_bytes::<6>().map_err(|e| no(format!("fleet chat: no row id: {e}")))?;
        row.insert("id".into(), json!(crypto::hex_encode(&id)));
        let sign = canonical_row_bytes(&Value::Object(row.clone())).map_err(|e| no(format!("chat.post: {e}")))?;
        let mut out = Map::new();
        out.insert("row".into(), Value::Object(row));
        out.insert("room".into(), json!(room));
        out.insert("sign_hex".into(), json!(crypto::hex_encode(&sign)));
        notes.extend(note);
        if !notes.is_empty() {
            out.insert("note".into(), json!(notes.join("\n")));
        }
        Ok(out)
    }

    /// Words of the owner passed on, the row quoting the same prompt of his ([`crate::ownerproof::FIELD`]), are held
    /// for [`RELAYED_WINDOW_S`]: his front door had sent one, told him "Not sent yet, shall I?", and his yes sent it
    /// again. Typed anew by him it is another prompt, and it goes.
    ///
    /// A row the exact words pass is then asked about by `chat.row_ask` (rowask.rs): near-equal once, or overlong (asked
    /// once more if a rewritten answer is still over the limit, at most two asks).
    fn resend_refusal(&self, row: &Map<String, Value>, room: &str) -> Option<String> {
        let target = if crate::render::truthy(row.get("dm")) {
            self.store.resolve_dm_target(room).unwrap_or_else(|_| room.to_string())
        } else {
            room.strip_prefix('#').unwrap_or(room).to_string()
        };
        self.same_words_refusal(row, &target).or_else(|| crate::rowask::ask(self, row, &target))
    }

    fn same_words_refusal(&self, row: &Map<String, Value>, target: &str) -> Option<String> {
        let window = self.store.dup_send_window_s;
        if window <= 0.0 {
            return None;
        }
        let text = row.get("text").and_then(Value::as_str)?;
        let now = epoch_now();
        let relays = row.get(crate::ownerproof::FIELD);
        let (id, at) = sent_since(&crate::shared_rooms::effective_room_path(self.store, self.settings, target), &self.me.name, text, row.get("reply_to"), relays, now - window, now)?;
        let place = row.get("dm").and_then(Value::as_str).map_or_else(|| format!("#{target}"), |to| format!("@{to}"));
        Some(format!(
            "fleet chat: already sent as {id} {}s ago to {place}: it went out at {}. The same words to the same place are a resend, so nothing more was sent and nothing more is needed. If a note found the first one wrong, send ONE new row that says what it corrects.",
            (now - at).max(0.0) as i64,
            crate::ownerclock::OwnerClock::of(self.settings).when_epoch(at as i64),
        ))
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

    /// post.py prepare with `place = (room, room_chosen)`: `(room, false)` is an implicit home room; when `room_chosen`
    /// is true, the caller explicitly named the room so an `@peer` ask stays there instead of moving into the pair's
    /// standing room.
    pub fn prepare_in(&mut self, verb: &str, args: &[String], body: Option<&str>, place: (&str, bool), row_id: &str, client: Option<&Value>) -> R<Map<String, Value>> {
        let (room, room_chosen) = place;
        if let ("post", [flag, id], None) = (verb, args, body) {
            if flag == crate::sendcheck::FLAG {
                let (row, room) = crate::sendcheck::again(self.store, &self.me.name, id, !self.post_key_path(id).exists()).map_err(no1)?;
                let to = row.get("dm").and_then(Value::as_str).map(str::to_string);
                return Self::ready(row, &room, to, Vec::new(), Vec::new());
            }
        }
        let seat = self.me.name.clone();
        let got = self.parse(verb, args, body)?;
        if let Some(claimed) = got.seat.as_deref().filter(|s| !s.is_empty()) {
            if !recipient_matches(claimed, &seat) {
                return Err(no(format!("fleet chat: --seat {} is not the seat this key proves ({}), and a key posts only as its own seat; nothing was sent.", launder(claimed), seat_label(&seat))));
            }
        }
        let mut text = got.text.clone();
        let mut to = got.dm.clone();
        if let Some((addr_seat, addr_id)) = to.as_deref().filter(|t| t.contains('/')).and_then(crate::render::helper_address) {
            if !self.helper.as_deref().is_some_and(|_| crate::names::recipient_matches(&addr_seat, &self.me.name)) {
                return Err(no1(format!(
                    "fleet chat: {} names the helper {} of {}, and this resident addresses no helper: nothing was sent. Tell {}, its parent passes it on by SendMessage to {}.",
                    launder(&addr_seat), launder(&addr_id), launder(&addr_seat), launder(&addr_seat), launder(&addr_id))));
            }
            let addressed = format!("@{addr_seat}/helper/{addr_id}");
            if !text.trim_start().starts_with('@') {
                text = format!("{addressed} {text}");
            }
            self.helper_to = Some(addr_id);
            to = Some(addr_seat);
        } else if let Some(t) = to.as_deref().filter(|t| t.contains('/')) {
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
            validate_post_room(raw_room).map_err(no)?;
        }
        let mut room = self.destination(raw_room.strip_prefix('#').unwrap_or(raw_room));
        let turned = if to.is_none() && !failed { fleetd_infra::pair_room::turned(&room, rows.keys()) } else { None }.map(|right| {
            let note = format!("fleet chat: sent to {right}, the room of these two; {room} names them the other way round");
            room = right;
            note
        });
        if to.is_none() {
            validate_post_room(&room).map_err(no)?;
        }
        // A room that was named and is one of a joined home: the row goes there and is written in none here.
        let mut afar = false;
        if to.is_none() && got.room.is_some() && got.reference.is_none() && got.foreign.is_none() {
            match room.strip_suffix(".here").filter(|base| self.afar(base, true, &text, None).is_some()) {
                Some(base) => room = base.to_string(),
                None => match self.afar(&room, self.stands_here(&room), &text, None) {
                    Some(said) => {
                        said.map_err(no)?;
                        afar = true;
                    }
                    None => {}
                },
            }
        }
        if !afar && joined_address(&room) {
            return Err(no(format!("fleet chat: {room} is the address of a room over a joined home, and no line of this Fleet is bound to send it; nothing was sent. --reply-to, --foreign and .here do not go with such an address: write it without them.")));
        }
        let target_is_shared = if to.is_none() {
            match crate::shared_rooms::room_status(self.settings, &room) {
                crate::shared_rooms::RoomStatus::Bad(why) => return Err(no(why)),
                crate::shared_rooms::RoomStatus::Shared(_) => true,
                crate::shared_rooms::RoomStatus::Ordinary => false,
            }
        } else {
            false
        };
        if target_is_shared && is_machine(&seat) {
            return Err(no(format!("fleet chat: #{} is a shared room; machine rows are not allowed in shared rooms.", slug(&room))));
        }
        if to.is_none() && !afar
            && address::broadcast(if foreign.is_some() { fleetd_infra::chat_lead::foreign_lead(&text) } else { &text }, self.settings.flag("wake.broadcast_lead_only"), false)
            && got.basis.is_none()
            && !self.settings.flag("chat.lean")
        {
            return Err(no("fleet chat: this post addresses EVERY seat, so it states its basis. Nothing was sent.\n  --measured   = you observed it yourself, this session\n  --inferred   = reasoned from code or output you read\n  --unverified = relayed or recalled, not checked\n  Put ONE before the body: fleet chat post --measured <text...>. The word is printed at the head of the row, so every reader sees how far to trust it before acting."));
        }
        if let Some(basis) = got.basis.as_ref().filter(|_| foreign.is_none()) {
            text = format!("[{}] {text}", basis.to_uppercase());
        }
        let owner_reply = to.as_deref().is_some_and(|t| {
            let n = t.trim().trim_start_matches('@').to_lowercase();
            self.owner_names().contains(&n) && self.owner_lane_open(&seat)
        });
        if !owner_reply {
            if let Some(refusal) = self.owner_route_refusal(to.as_deref()) {
                return Err(no(refusal));
            }
        }
        if got.integrator {
            return Err(no("fleet chat: --to-integrator names the live integrator seat, which duty 2's seat register resolves (setting seats.integrator_seat); this resident does not serve it yet, so nothing was sent. Address the seat by name."));
        }
        let is_foreign = foreign.is_some();
        let (expanded, mut warned) = self.door_text(&text, client, "fleet chat")?;
        if !is_foreign {
            text = expanded;
        }
        // What of the text may speak: read again after a move below, which rewrites a seat's row.
        let said = |text: &str| if is_foreign { fleetd_infra::chat_lead::foreign_lead(text).to_string() } else { text.to_string() };
        warned.extend(turned);
        warned.extend(self.hand_back(&said(&text), "fleet chat", owner_reply, false).map_err(no)?);
        warned.extend(crate::holdguard::judge(self.store, self.settings, &seat, &said(&text), got.hold_why.as_deref(), crate::holdguard::Door::Post, false).map_err(no)?);
        let mut before_rows: Vec<Value> = Vec::new();
        // A question over a line ends with a reply to its row and with nothing else. An agent that answers who asked, and has
        // one question open here, means that one; with more, or with nobody named, it is asked which.
        let (mut reference, mut askers) = (got.reference.clone(), Vec::new());
        if to.is_none() && !target_is_shared && !is_foreign && !afar {
            let named = crate::post::extract_mentions(&text);
            match self.asked_here(&room) {
                Some(open) if !open.is_empty() => {
                    askers = named.iter().filter(|n| open.iter().any(|q| self.asker(q, n).0)).cloned().collect();
                    // Named beside somebody here, or by a name that is known here too, it may not be meant for a room of
                    // others: then it is asked.
                    if reference.is_none() && (named.is_empty() || !askers.is_empty()) {
                        if let ([one], true) = (&open[..], !named.is_empty() && open.iter().all(|q| named.iter().all(|n| self.asker(q, n).1))) {
                            warned.push(format!("fleet chat: this goes as your answer to {} (row {}), your one open question in #{room}", launder(&one.asker), one.row));
                            reference = Some(one.row.clone());
                        } else {
                            let each: Vec<String> = open.iter().map(|q| format!("{} from {} (\"{}\")", q.row, launder(&q.asker), launder(&crate::render::snip(&q.asked)))).collect();
                            warned.push(format!("fleet chat: this row answers no question, and in #{room} there wait for you: {}. Which one do you answer? fleet chat post --room {room} --reply-to ID 'your answer'", each.join(", ")));
                        }
                    }
                }
                None if reference.is_none() => warned.push(format!("fleet chat: open questions unknown, so this row is not tied to one; an answer to one says which: fleet chat post --room {room} --reply-to ID 'your answer'")),
                _ => {}
            }
        }
        if !target_is_shared && !afar && reference.is_none() && !got.integrator && !is_foreign {
            if let Some(peer) = self.asked_seat(&seat, &text, to.as_deref(), room_chosen || got.room.is_some(), &rows, failed, epoch_now()) {
                if let Some((moved_room, moved_text, before, note)) = self.move_into_room(&seat, &peer, &text, client, &rows, failed) {
                    room = moved_room;
                    text = moved_text;
                    before_rows = before;
                    to = None;
                    warned.push(note);
                }
            }
        }
        let said = said(&text);
        let mut parent = Map::new();
        if let (None, Some(reference)) = (&to, reference.as_deref()) {
            let (home, fields, notes) = self.reply_home(&room, reference, got.room.is_some(), &seat)?;
            (room, parent) = (home, fields);
            warned.extend(notes);
        }
        let asked_afar = if to.is_none() { self.asked_afar(&room, &parent) } else { None };
        if let Some(refusal) = asked_afar.as_ref().and_then(|asked| self.anothers_question(asked, &seat)) { return Err(no(refusal)); }
        let answers_afar = asked_afar.is_some();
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
            let (canon, display) = Self::resolve_against(self.store, &target, &rows).map_err(|e| no1(format!("fleet chat: {e}")))?;
            let helper_to_helper = if recipient_matches(&seat, &canon) {
                let Some(helper_id) = self.helper.as_deref().filter(|s| crate::delivery::valid_helper_id(s)) else {
                    return Err(no1("fleet chat: a DM to yourself would never deliver (own posts don't); a helper reports to its own agent in its final answer"));
                };
                row.insert("helper".into(), json!(helper_id));
                self.helper_to.as_deref().filter(|s| crate::delivery::valid_helper_id(s))
            } else {
                None
            };
            if helper_to_helper.is_none() {
                if let Some(refusal) = self.unknown_addressee_refusal(&canon, &rows, failed) {
                    return Err(no1(refusal));
                }
            }
            row.insert("dm".into(), json!(canon));
            row.insert("dm_display".into(), json!(display));
            let mut for_the_neighbour = false;
            if let Some(helper_to) = helper_to_helper {
                row.insert("helper_to".into(), json!(helper_to));
                for_the_neighbour = self.helper_proven_running(&canon, helper_to);
                if for_the_neighbour {
                    row.insert("ambient".into(), json!(true));
                }
            }
            // A DM to a resting seat is copied to its route target's own lane once it is in (`restroute::deliver`); the
            // stamp is signed with the row, so the sender is told where it went and the copy is written once.
            if let Some(lead) = self.rest_route(&canon, epoch_now()).filter(|_| !for_the_neighbour) {
                row.insert(crate::restroute::ROUTED_TO.into(), json!(lead));
            }
            room = if owner_reply { dm_room(&seat) } else { dm_room(&canon) };
            to = Some(canon);
        } else {
            let refusal = if notice_recipients(&said) || answers_afar || afar { None } else { self.lead_addressee_refusal(&room, &said, &rows, failed) };
            if let Some(refusal) = refusal {
                return Err(no1(refusal));
            }
            let mut caps = Self::addressee_caps(self.store, &said, &[], &rows, failed);
            // Who asked from elsewhere has no roster row, and is reached all the same.
            // Nor does anybody of a shared room owe one.
            caps.retain(|cap| cap["membership"] != "ABSENT" || !(target_is_shared || cap["raw"].as_str().is_some_and(|raw| askers.contains(&raw.to_lowercase()))));
            if afar {
                // Its names are of there, and the rules of that room say whom it calls.
                row.insert(ELSEWHERE.into(), json!(true));
                row.insert("ambient".into(), json!(true));
                caps.clear();
            }
            if answers_afar {
                // The room it goes to decides whom its @ calls, by its own rules. Told here as well, a call refused there went on
                // here, and two agents of one Fleet played on without end.
                row.insert("ambient".into(), json!(true));
                if caps.iter().any(|cap| cap["membership"] == "JOINED") {
                    warned.push("fleet chat: this answer goes to the room that asked, and an @ in it calls there, by that room's rules; it wakes nobody here".into());
                }
                caps.clear();
            }
            self.route_rested(&mut caps, &room, &rows, failed, epoch_now());
            self.stamp_shared_membership(&mut caps, &room);
            if !caps.is_empty() {
                row.insert("addressees".into(), Value::Array(caps));
            }
        }
        row.insert("text".into(), json!(text));
        if let Some(reference) = reference.as_deref() {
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
                        let located = crate::locate::locate_rows_for_seat(self.store, &[reference.to_string()], "dm reply", &seat);
                        let whole = match located.into_iter().next() {
                            Some(Ok((rid, _))) if !rid.is_empty() => Some(rid),
                            _ => None,
                        };
                        match whole {
                            Some(rid) => {
                                row.insert("reply_to".into(), json!(rid));
                            }
                            None => {
                                row.insert("reply_to".into(), json!(reference));
                                warned.push(format!("fleet chat: {reference} names no one row, so the word stands as it is; the ask it meant may stay open"));
                            }
                        }
                    }
                }
            } else {
                row.extend(parent);
            }
        }
        row.insert("id".into(), json!(row_id));
        if let Some(word) = got.relay_owner.as_deref() {
            let record = crate::ackop::owner_record_path(self.store, self.settings);
            let has_recipients = row.get("dm").is_some_and(|v| crate::render::truthy(Some(v)))
                || row.get("addressees").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
            if !has_recipients {
                return Err(no("fleet chat: --relay-owner requires a --dm recipient or explicit @seat addressee; nothing was sent."));
            }
            match crate::ownerrelay::resolve_owner_source(&record, word, Some(&seat)) {
                Ok((ident, _)) => {
                    row.insert("relay_owner".into(), json!(ident));
                }
                Err(exc) => return Err(no(format!("fleet chat: --relay-owner refused ({exc}); nothing was sent."))),
            }
        }
        if let Some(refusal) = self.send_refusal(&row, &room) {
            return Err(no(refusal));
        }
        let words = crate::ownerproof::links(self.store, self.settings, &seat, row.get("ts").and_then(Value::as_str).unwrap_or(""), &text, self.read_any_lane);
        if !words.is_empty() {
            row.insert(crate::ownerproof::FIELD.into(), json!(words));
        }
        let (sealed, tag_note) = crate::tags::door(&said, &seat, Some(&room), self);
        if let Some(field) = sealed {
            row.insert(crate::tags::FIELD.into(), field);
        }
        warned.extend(tag_note);
        if let Some(resend) = self.resend_refusal(&row, &room) {
            return Err(no1(resend));
        }
        if let Some(wish) = fleetd_infra::outside::writes_for(self.store.fleet_global(), &seat, self.helper.as_deref()) {
            if let Some(why) = Self::order_for(&text, &wish) { return Err(no1(why)); }
            let (field, who) = wish.label();
            row.insert(field.into(), who);
            // A teammate it calls works for him only as long as the owner lets him ask ([`crate::members::let_in`]).
            if let Some(word) = wish.let_in { row.insert(fleetd_infra::outside::LET_IN.into(), word.into()); }
        }
        self.touch_seen(&seat);
        Self::ready(row, &room, to, warned, before_rows)
    }

    /// Why a row written for somebody outside is no order to an agent, whatever program sent it: the check before a tool call reads
    /// only what a command line shows. What the owner made of that check eases this one no more than a landing (fleetd-front server.rs).
    fn order_for(text: &str, wish: &fleetd_infra::outside::Wish) -> Option<String> {
        let who = &wish.who;
        if wish.member || !fleetd_infra::outside::orders(text) { return None; }
        Some(format!("fleet chat: {who}, who is not of this Fleet, asked in this turn, and a turn with such a row may not give another agent an order ([ACT]); nothing was sent. Say it as a plain sentence, or let somebody of this Fleet ask for it."))
    }

    /// A row to be signed, as `prepare` answers it.
    fn ready(row: Map<String, Value>, room: &str, to: Option<String>, notes: Vec<String>, before: Vec<Value>) -> R<Map<String, Value>> {
        let sign = canonical_row_bytes(&Value::Object(row.clone())).map_err(|e| no(format!("chat.post: {e}")))?;
        let mut answer = Map::new();
        answer.insert("row".into(), Value::Object(row));
        answer.insert("room".into(), json!(room));
        answer.insert("typed".into(), json!(false));
        answer.insert("to".into(), to.map_or(Value::Null, Value::String));
        answer.insert("sign_hex".into(), json!(crypto::hex_encode(&sign)));
        answer.insert("notes".into(), json!(notes));
        answer.insert("before".into(), Value::Array(before));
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
        let poll = crate::settings::LOCK_POLL;
        fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + wait, poll)
            .map_err(|e| no(fleetd_infra::fs::lock_refusal(&lock, &e, "chat.post: operation key stayed locked; retry the same key")))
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
    pub fn prepare_keyed(&mut self, verb: &str, args: &[String], body: Option<&str>, place: (&str, bool), key: &str, client: Option<&Value>) -> R<Map<String, Value>> {
        if verb == "post" && args.first().is_some_and(|a| a == crate::sendcheck::FLAG) {
            return Err(no(format!(
                "fleet chat: {} cannot be combined with --idempotency-key — a draft already keeps its own id; send it with `fleet chat post {} <id>`. Nothing was sent.",
                crate::sendcheck::FLAG,
                crate::sendcheck::FLAG,
            )));
        }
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
        let ready = self.prepare_in(verb, args, body, place, &row_id, client)?;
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
        let stamped = || row.contains_key(ELSEWHERE) || (row.contains_key("helper") && row.contains_key("helper_to")) || (!row.contains_key("dm") && self.asked_afar(room, row).is_some());
        if row.get("ambient").is_some_and(|a| a.as_bool() != Some(true) || !stamped()) {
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
        if let Some(hours) = row.get(crate::meld::MELD_UNTIL) {
            if !meld || !hours.as_array().is_some_and(|h| h.iter().all(Value::is_i64)) {
                return Some("chat.post: only a meeting row names the hours it goes on at (fleet chat meld say --until)".into());
            }
        }
        if let Some(why) = row.get(crate::modelstamp::FIELD).and_then(|f| crate::modelstamp::commit_check(self.store, &self.me.name, text, f)) {
            return Some(why);
        }
        if let Some(field) = row.get(crate::tags::FIELD) {
            if let Some(why) = crate::tags::commit_check(text, field, &self.me.name, Some(room), self) {
                return Some(why);
            }
        }
        if let Some(refusal) = self.foreign_refusal(&self.me.name, row.get("foreign")) {
            return Some(refusal);
        }
        if [fleetd_infra::outside::LABEL, fleetd_infra::outside::MEMBER_LABEL].iter().filter_map(|field| row.get(*field)).any(|who| who.as_str().is_none_or(|w| w.trim().is_empty() || w != fleetd_infra::outside::plain_name(w))) {
            return Some("chat.post: who asked from outside is the name prepare wrote".into());
        }
        if let Some(wish) = fleetd_infra::outside::writes_for(self.store.fleet_global(), &self.me.name, self.helper.as_deref()) {
            if let Some(why) = Self::order_for(text, &wish) { return Some(why); }
            if row.get(wish.label().0).is_none() || row.get(fleetd_infra::outside::LET_IN).and_then(Value::as_str) != wish.let_in.as_deref() { return Some("chat.post: somebody from outside asks in this turn, and the row does not say so; nothing was sent, post it again".into()); }
        }
        if let Some(foreign) = row.get("foreign") {
            let ok = foreign.as_object().is_some_and(|f| {
                f.len() == FOREIGN_FLAGS.len() + usize::from(f.contains_key("owner"))
                    && f.get("owner").is_none_or(|v| v.as_str().is_some_and(|s| !s.starts_with('-')))
                    && FOREIGN_FLAGS.iter().all(|(_, k)| f.get(*k).and_then(Value::as_str).is_some_and(|v| !v.is_empty() && !v.starts_with('-')))
            });
            if !ok {
                return Some("chat.post: a foreign source is the four words and optional account prepare wrote".into());
            }
        }
        let dm = row.get("dm").filter(|v| crate::render::truthy(Some(v))).map(crate::render::py_str);
        let helper_field = row.get("helper").filter(|v| !v.is_null());
        if let Some(h) = helper_field {
            let ok = h.as_str().is_some_and(|s| {
                crate::delivery::valid_helper_id(s) && self.helper.as_deref() == Some(s)
            });
            if !ok {
                return Some("chat.post: helper provenance must match the calling helper".into());
            }
            if !dm.as_deref().is_some_and(|d| recipient_matches(&self.me.name, d)) {
                return Some("chat.post: helper mark applies only to a helper's DM to its own seat".into());
            }
        }
        let owner_reply = dm.as_deref().is_some_and(|d| {
            self.owner_names().contains(&d.trim().trim_start_matches('@').to_lowercase())
                && room == dm_room(&self.me.name)
                && self.owner_lane_open(&self.me.name)
        });
        // The same for a person: only into the lane it keeps with him, and only under a name he wrote there with.
        let person_reply = dm.as_deref().is_some_and(|d| {
            crate::store::is_lane_of(room, &self.me.name) && self.person_of(room).iter().any(|(name, _)| name.eq_ignore_ascii_case(d.trim()))
        });
        if let Some(dm) = &dm {
            if recipient_matches(&self.me.name, dm) && helper_field.is_none() {
                return Some("fleet chat: a DM to yourself would never deliver (own posts don't); a helper reports to its own agent in its final answer".into());
            }
            if room != dm_room(dm) && !owner_reply && !person_reply {
                return Some("chat.post: a DM goes to its recipient's lane".into());
            }
        } else {
            let named = if row.contains_key(ELSEWHERE) { validate_post_room(room) } else { validate_room_name(room) };
            if let Err(why) = named {
                return Some(why);
            }
            if room.starts_with(DM_PREFIX) || slug(room).starts_with(DM_PREFIX) {
                return Some("chat.post: a lane takes only a DM".into());
            }
        }
        if !owner_reply {
            if let Some(refusal) = self.owner_route_refusal(dm.as_deref()) {
                return Some(refusal);
            }
        }
        if let Some(hold) = row.get("hold_why").filter(|v| !v.is_null()) {
            if !hold.as_str().is_some_and(|h| crate::holdguard::REASONS.contains(&h)) {
                return Some(format!("chat.post: --hold-why is one of {}", crate::holdguard::REASONS.join("|")));
            }
        }
        if let Some(word) = row.get("relay_owner").and_then(Value::as_str) {
            let record = crate::ackop::owner_record_path(self.store, self.settings);
            let has_recipients = row.get("dm").is_some_and(|v| crate::render::truthy(Some(v)))
                || row.get("addressees").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
            if !has_recipients {
                return Some("chat.post: relay_owner requires a --dm recipient or explicit @seat addressee".into());
            }
            match crate::ownerrelay::resolve_owner_source(&record, word, Some(&self.me.name)) {
                Ok((ident, _)) if ident == word => {}
                Ok(_) => return Some("chat.post: relay_owner must be the resolved owner record id".into()),
                Err(exc) => return Some(format!("chat.post: relay_owner refused ({exc})")),
            }
        } else if row.contains_key("relay_owner") {
            return Some("chat.post: relay_owner must name an authenticated owner record id".into());
        }
        if let Some(why) = row.get(crate::ownerproof::FIELD).and_then(|f| {
            crate::ownerproof::refusal(self.store, self.settings, f, &self.me.name, row.get("ts").and_then(Value::as_str).unwrap_or(""), text)
        }) {
            return Some(why);
        }
        if let Some(refusal) = self.send_refusal(row, room) {
            return Some(refusal);
        }
        if row.contains_key(ELSEWHERE) {
            match self.afar(room, self.stands_here(room), text, None).filter(|_| dm.is_none() && !meld) {
                Some(Ok(_)) => {}
                Some(Err(why)) => return Some(why),
                None => return Some(format!("fleet chat: #{room} is no room of a joined home now; nothing was sent.")),
            }
        }
        if dm.is_none() {
            match crate::shared_rooms::room_status(self.settings, room) {
                crate::shared_rooms::RoomStatus::Bad(why) => return Some(why),
                crate::shared_rooms::RoomStatus::Shared(_) => {
                    if meld || row.contains_key("meld_marker") || row.contains_key(crate::meld::MELD_UNTIL) {
                        return Some(format!("fleet chat: #{} is a shared room; meld rows are not allowed in shared rooms — use plain post or reply.", slug(room)));
                    }
                    if is_machine(row.get("from").and_then(Value::as_str).unwrap_or("")) {
                        return Some(format!("fleet chat: #{} is a shared room; machine rows are not allowed in shared rooms.", slug(room)));
                    }
                }
                crate::shared_rooms::RoomStatus::Ordinary => {}
            }
        }
        let door = if meld { crate::holdguard::Door::Meld } else { crate::holdguard::Door::Post };
        if let Err(refusal) = self.hand_back(text, if meld { "fleet chat meld" } else { "fleet chat" }, owner_reply, true) {
            return Some(refusal);
        }
        if let Err(hold_refusal) = crate::holdguard::judge(self.store, self.settings, &self.me.name, text, row.get("hold_why").and_then(Value::as_str), door, true) {
            return Some(hold_refusal);
        }
        if meld {
            return None;
        }
        let (rows, failed) = roster::roster_checked(self.store);
        let text = fleetd_infra::chat_lead::heard(row).unwrap_or(text);
        if is_machine(row.get("from").and_then(Value::as_str).unwrap_or("")) || notice_recipients(text) {
            return None;
        }
        if let Some(dm) = &dm {
            return if person_reply { None } else { self.unknown_addressee_refusal(dm, &rows, failed) };
        }
        if row.contains_key("ambient") {
            // An answer to a room elsewhere, as the stamp above was proven: its names are of there.
            return None;
        }
        self.lead_addressee_refusal(room, text, &rows, failed)
    }

    /// post.py commit: (the row as stored, its room, written now?).
    pub fn commit(&self, row: &Value, room: &str, signature: Option<&str>, meld: bool) -> R<(Map<String, Value>, String, bool)> {
        self.commit_after(row, room, signature, meld, &mut || Ok(()))
    }

    /// [`Self::commit`], with `ask` heard after every refusal of this front's own and before the row is written.
    pub(crate) fn commit_after(&self, row: &Value, room: &str, signature: Option<&str>, meld: bool, ask: &mut dyn FnMut() -> R<()>) -> R<(Map<String, Value>, String, bool)> {
        if let Some(why) = self.check_row(row, room, signature, meld) {
            return Err(no(why));
        }
        let row = row.as_object().cloned().unwrap_or_default();
        if let Some(held) = crate::sendcheck::held(self, &row, room) {
            return Err(no1(held));
        }
        ask()?;
        let got = self.write(row, room, signature)?;
        crate::sendcheck::sent(self.store, &self.me.name, &got.0, room);
        Ok(got)
    }

    /// The checked row, written once.
    fn write(&self, row: Map<String, Value>, room: &str, signature: Option<&str>) -> R<(Map<String, Value>, String, bool)> {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let path = self.post_key_path(&id);
        if !path.exists() {
            let appended = self.append(&row, room, signature.unwrap_or(""), false, &mut |_| Ok(()))?;
            return self.after_append(appended, Ok(()));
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
            // A pre-barrier receipt is not proof of a durable local journal.
            // Never copy a shared row or a stale (e.g. redacted) receipt into it.
            if !stored.contains_key(ELSEWHERE) && stored.get("ksig").and_then(|k| k.get("rc")).is_none() {
                let saved: crate::types::ChatRow = serde_json::from_value(Value::Object(stored.clone()))
                    .map_err(|e| no(format!("chat.post: {e}")))?;
                if saved.immediate_ack(self.settings) {
                    let _locked = self.store.room_lock(&at).map_err(|e| no(format!("chat.post: {e}")))?;
                    let actual = crate::span_index::find_first_obj_by_id_fast(self.store, &at, &id)
                        .map_err(|e| no(format!("chat.post: {e}")))?;
                    if actual.as_ref() != Some(&stored) {
                        return Err(no("chat.post: cannot confirm the original room row for this operation key"));
                    }
                    crate::rotate_flush::journal_replayed(self.store, &at, &saved).map_err(|e| no(format!("chat.post: {e}")))?;
                }
            }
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
        let appended = self.append(&row, room, signature.unwrap_or(""), true, &mut before)?;
        let receipt = (|| {
            if matches!(appended.local_ack, Some(Err(_))) { return Ok(()); }
            let mut custody = Self::read_post_key(&path)?.unwrap_or_default();
            custody.insert("committed".into(), json!({"row": appended.stored, "room": appended.target}));
            Self::save_post_key(&path, &custody)
        })();
        drop(_lock);
        self.after_append(appended, receipt)
    }

    fn after_append(&self, appended: Appended, receipt: R<()>) -> R<(Map<String, Value>, String, bool)> {
        let Appended { stored, target, wrote, local_ack } = appended;
        let ack = if let Some(sync) = local_ack {
            self.touch_seen(&self.me.name);
            self.wake.notify_room(&target);
            // Only non-helper rows were stamped with shown_answers under the room lock.
            if let Some(shown) = stored.get("ksig").and_then(|k| k.get("shown_answers")) {
                crate::delivery::retire_whole(self.store, &self.me.name, Some(shown));
            }
            sync.and(receipt)
        } else {
            receipt?;
            Ok(())
        };
        if ack.is_ok() { self.record_relays(&stored); }
        if wrote {
            if let Some(Err(e)) = crate::restroute::deliver(self.store, &target, &stored) {
                eprintln!("fleet chat: the copy of this row for its resting addressee's lead was not written: {e}");
            }
            // A refusal bypasses op_post's echo, and replay will have wrote=false.
            // Ring the same pane readers here without announcing success or repeating an order.
            if ack.is_err() && !crate::render::truthy(stored.get("ambient")) && !crate::render::truthy(stored.get("react")) {
                self.wake_notes(&stored, Some(&target));
            }
            if ack.is_ok() { crate::meld::mirror_row(self.store, self.settings, &target, &stored); }
        }
        ack?;
        Ok((stored, target, wrote))
    }

    fn record_relays(&self, stored: &Map<String, Value>) {
        if !stored.contains_key("relay_owner") {
            return;
        }
        let record = crate::ackop::owner_record_path(self.store, self.settings);
        for result in crate::ownerrelay::relay_from_committed_row(&record, stored) {
            if let Err(e) = result {
                eprintln!("fleet chat: relayed owner directive was not recorded: {e}");
            }
        }
    }

    /// post.py _commit_append: the signed append under the room lock; a row already there under this id is answered.
    fn append(&self, row: &Map<String, Value>, room: &str, signature: &str, durable: bool, before: &mut dyn FnMut(&fs::File) -> R<()>) -> R<Appended> {
        let mut stored = row.clone();
        stored.insert("ksig".into(), json!({"v": crate::store::KSIG_VERSION, "pk": self.me.public_key_hex.to_lowercase(), "sig": signature.to_lowercase()}));
        let dm = crate::render::truthy(row.get("dm"));
        let mut target = if dm {
            self.store.resolve_dm_target(room).unwrap_or_else(|_| room.to_string())
        } else {
            room.strip_prefix('#').unwrap_or(room).to_string()
        };
        if dm && row.get("helper").and_then(Value::as_str).is_some_and(|h| !h.trim().is_empty()) {
            if let (Some(helper_to), Some(from)) = (
                row.get("helper_to").and_then(Value::as_str).filter(|s| !s.trim().is_empty()),
                row.get("from").and_then(Value::as_str).filter(|s| !s.trim().is_empty()),
            ) {
                if !self.helper_to_alive(from, helper_to) {
                    target = dm_room(from);
                }
            }
        }
        if row.contains_key(ELSEWHERE) {
            let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
            let said = self.afar(&target, self.stands_here(&target), text("text"), Some(text("id")));
            let said = said.unwrap_or_else(|| Err(format!("fleet chat: #{target} is no room of a joined home now; nothing was sent."))).map_err(no)?;
            self.touch_seen(&self.me.name);
            self.shared_named.lock().unwrap_or_else(|e| e.into_inner()).push(said);
            return Ok(Appended { stored, target, wrote: true, local_ack: None });
        }
        if !dm {
            match crate::shared_rooms::room_status(self.settings, &target) {
                crate::shared_rooms::RoomStatus::Bad(why) => return Err(no(why)),
                crate::shared_rooms::RoomStatus::Shared(project) => {
                    let (named, stored, wrote) = if let Some(shared) = self.shared {
                        match shared.home.post_signed_row_for_room(&target, &stored, &self.me).map_err(no)? {
                            Some(three) => three,
                            None => crate::shared_rooms::SharedRooms::for_store(self.store)
                                .post_signed_row(&project, &target, &stored, &self.me)
                                .map_err(|e| no(e.to_string()))?,
                        }
                    } else {
                        crate::shared_rooms::SharedRooms::for_store(self.store)
                            .post_signed_row(&project, &target, &stored, &self.me)
                            .map_err(|e| no(e.to_string()))?
                    };
                    self.touch_seen(&self.me.name);
                    self.wake.notify_room(&target);
                    *self.shared_named.lock().unwrap_or_else(|e| e.into_inner()) = named;
                    return Ok(Appended { stored, target, wrote, local_ack: None });
                }
                crate::shared_rooms::RoomStatus::Ordinary => {}
            }
        }
        let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let locked = self.store.room_lock(&target).map_err(|e| no(format!("chat.post: the room stayed locked and nothing was written; retry ({e})")))?;
        // The final encoded row, stamped under the lock, is checked against the room line bound before the room changes.
        let is_helper_row = stored.get("helper").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
        let shown = if is_helper_row { None } else { crate::delivery::shown_answers(self.store, &target, &stored) };
        if let Some(ksig) = stored.get_mut("ksig").and_then(Value::as_object_mut) {
            ksig.insert("at".into(), json!(commit_stamp()));
            if let Some(ids) = &shown { ksig.insert("shown_answers".into(), ids.clone()); }
        }
        let mut line = serde_json::to_vec(&stored).map_err(|e| no(format!("chat.post: {e}")))?;
        line.push(b'\n');
        crate::store::ChatStore::check_row_line(&line).map_err(no)?;
        let said: crate::types::ChatRow = serde_json::from_slice(&line).map_err(|e| no(format!("chat.post: {e}")))?;
        let immediate = said.immediate_ack(self.settings);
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
        if let Some(prior) = crate::span_index::find_first_obj_by_id_fast(self.store, &target, &id).map_err(|e| no(format!("chat.post: {e}")))? {
            if recipient_matches(prior.get("from").and_then(Value::as_str).unwrap_or(""), &self.me.name) {
                let existing: crate::types::ChatRow = serde_json::from_value(Value::Object(prior.clone()))
                    .map_err(|e| no(format!("chat.post: {e}")))?;
                let replay = immediate || existing.immediate_ack(self.settings);
                if durable || replay {
                    let mut bare = prior.clone();
                    bare.remove("ksig");
                    if canonical_row_bytes(&Value::Object(bare)).ok() != canonical_row_bytes(&Value::Object(row.clone())).ok() {
                        return Err(no("chat.post: operation key row differs from its prepared body; nothing was written"));
                    }
                    file.sync_data().map_err(|e| no(format!("chat.post: {e}")))?;
                }
                if replay {
                    crate::rotate_flush::journal_replayed(self.store, &target, &existing).map_err(|e| no(format!("chat.post: {e}")))?;
                }
                drop(locked);
                return Ok(Appended { stored: prior, target, wrote: false, local_ack: None });
            }
            return Err(no(format!("chat.post: row id {id} is another seat's")));
        }
        before(&file)?;
        file.write_all(&line).map_err(|e| no(format!("chat.post: {e}")))?;
        let ack = (|| {
            if durable || immediate {
                file.sync_data().map_err(|e| no(format!("chat.post: {e}")))?;
            }
            crate::rotate_flush::journal_posted(self.store, &target, &said, immediate)
                .map_err(|e| no(format!("chat.post: {e}")))
        })();
        drop(locked);
        Ok(Appended { stored, target, wrote: true, local_ack: Some(ack) })
    }

    /// posttime.notes: for each addressee, whether it has a wake path.
    pub(crate) fn wake_notes(&self, row: &Map<String, Value>, room: Option<&str>) -> Vec<String> {
        // A shared room calls its agents over a line, our own too (fleetd-line): told here as well, they answer twice.
        if room.is_some_and(|room| matches!(crate::shared_rooms::room_status(self.settings, room), crate::shared_rooms::RoomStatus::Shared(_))) {
            return Vec::new();
        }
        let sender = row.get("from").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let text = fleetd_infra::chat_lead::heard(row).unwrap_or("");
        let mut targets: Vec<(String, bool)> = Vec::new();
        if crate::render::truthy(row.get("dm")) {
            let name = row.get("dm_display").filter(|v| crate::render::truthy(Some(v))).or(row.get("dm"));
            targets.push((name.map(crate::render::py_str).unwrap_or_default(), true));
        } else {
            for cap in row.get("addressees").and_then(Value::as_array).into_iter().flatten() {
                if cap.get("error").is_some_and(|e| !e.is_null()) {
                    continue;
                }
                let is_joined = match cap.get("membership").and_then(Value::as_str) {
                    Some("JOINED") => true,
                    Some("REGISTERED") => false,
                    _ => continue,
                };
                let name = cap.get("canonical").filter(|v| crate::render::truthy(Some(v))).or(cap.get("raw"));
                targets.push((name.map(crate::render::py_str).unwrap_or_default(), is_joined));
            }
        }
        let now = epoch_now();
        let routed = routed_of(row);
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for (name, is_joined) in targets {
            if !seen.insert(name.clone()) {
                continue;
            }
            if self.owner_names().contains(&name.trim().trim_start_matches('@').to_lowercase()) {
                continue;
            }
            if let Some(line) = self.sleeping_expert_line(&name, now) {
                out.push(line);
                continue;
            }
            if !is_joined && !matches!(self.pane_woken(&name), crate::beacons::Reading::Known(true)) {
                continue;
            }
            // A rested addressee whose row the post routed to its lead: the sender is told where the row went.
            if let Some(to) = routed.get(&name.to_lowercase()) {
                if let Some(line) = self.routed_line(&name, to, now) {
                    out.push(line);
                    continue;
                }
            }
            if let Some(to) = crate::look::moving(self.store, &name) {
                if name.to_lowercase() != sender && !crate::look::passes_restart(self.store, self.settings, &name, row, now) {
                    out.push(format!("fleet chat: @{} is moving to {}: this message waits for the move and reaches it once it has started there; the post was written.", launder(&name), launder(&to)));
                    continue;
                }
            }
            if let Some(line) = self.held_line(&name, now) {
                // A windowless one is owed a turn when its rest ends: nothing else starts it then.
                if self.seats.is_some_and(|s| fleetd_seats::recipe::headless(&s.record(&name))) {
                    let _ = self.pane_wake_note(String::new(), &name, row, room);
                }
                out.push(format!("{line} No pane wake typed."));
                continue;
            }
            if (name.to_lowercase() == sender && !crate::deliverable::is_helper_dm(row))
                || address::declared_fyi_for(text, std::slice::from_ref(&name))
            {
                continue;
            }
            let id = row.get("id").and_then(Value::as_str);
            match self.wake_verdict_for(&name, now, room, id) {
                None => {
                    out.push(format!("fleet chat: {}: delivered", launder(&name)));
                }
                Some((verdict, why)) if verdict == crate::beacons::COVERED => {
                    if !why.contains("could not be listed") {
                        out.push(format!("fleet chat: {}: delivered", launder(&name)));
                    }
                }
                Some((verdict, _)) if verdict == crate::beacons::WAKING || verdict == crate::beacons::BUSY => {
                    out.push(format!("fleet chat: {}: held until its next step", launder(&name)));
                }
                Some((verdict, why)) if verdict == crate::beacons::DEAF => {
                    let diagnosis = why.strip_prefix("no live beacon").map(|s| s.trim_start_matches([':', ' '])).unwrap_or("");
                    let lead = if diagnosis.is_empty() {
                        "has no live beacon — nobody there".to_string()
                    } else {
                        format!("has no live beacon ({}) — nobody there", launder(diagnosis))
                    };
                    let lead = format!("fleet chat: {} {lead}", launder(&name));
                    if self.down_claim(&name, room, now).is_some() {
                        out.push(format!("{lead}; no wake typed: no eligible pane wake confirmed"));
                    } else {
                        out.push(self.pane_wake_note(lead, &name, row, room));
                    }
                }
                Some((verdict, _)) if verdict == crate::beacons::PANE => {
                    let how = if self.seats.is_some_and(|s| fleetd_seats::recipe::headless(&s.record(&name))) { "has no window" } else { "wakes through its pane" };
                    out.push(self.pane_wake_note(format!("fleet chat: {} {how}", launder(&name)), &name, row, room))
                }
                _ => {}
            }
        }
        out
    }

    fn pane_wake_note(&self, lead: String, name: &str, row: &Map<String, Value>, room: Option<&str>) -> String {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        if self.pane.is_some_and(|(beacons, _)| beacons.guest_reads_itself(name)) {
            return format!("fleet chat: {} runs on another computer and reads its messages itself: this one waits in its inbox", launder(name));
        }
        if self.pane.is_some_and(|(beacons, _)| beacons.guest_keeps(name, row, room, None)) {
            return format!("fleet chat: {} is a guest on its own machine: a seat or lead of its project can start it in the project's room. On our key a verified flagged read ask from auto-land there or a fleet ready line can too. This one waits in its inbox for its next session", launder(name));
        }
        let woke = match self.pane {
            Some((beacons, side)) if !id.is_empty() => {
                let dm = crate::render::truthy(row.get("dm"));
                let target_room = if dm { None } else { room };
                let offer = crate::beaconpass::Offer::from_row(self.settings, name, row, target_room);
                offer.and_then(|offer| beacons.wake(side, name, &offer, target_room))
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
            "held" | "held-seat" => "kept, goes in by itself",
            "cooldown" => "no second wake typed",
            "already" => "no duplicate wake typed",
            "skipped" => "no wake typed",
            _ => "wake not confirmed",
        };
        format!("{lead}; {action} ({})", launder(&detail))
    }

    fn pane_woken(&self, name: &str) -> crate::beacons::Reading<bool> {
        let Some(seats) = self.seats else { return crate::beacons::Reading::Unknown };
        let record = seats.record(name);
        crate::beacons::Reading::known(!record.is_empty() && (seats.guest(name) || seats.hookless(&record)))
    }

    /// Whether `beacons::wake_path` reads `name` as `COVERED` right now (a live waiter parked on this resident or
    /// a live non-ended registry row; never `WAKING`/re-arming, `BUSY`, `PANE`, or `DEAF`).
    pub(crate) fn peer_covered(&self, name: &str, now: f64) -> bool {
        use crate::beacons::{Reading, Readings};
        let pane_wakes = self.pane_woken(name);
        if matches!(pane_wakes, Reading::Known(true)) {
            return false;
        }
        if self.wake.parked(name) {
            return true;
        }
        if self.wake.rang_within(name, now, crate::beacons::REARM_GRACE_S) {
            return false;
        }
        let down = match self.seats {
            None => Reading::Unknown,
            Some(_) => Reading::known(self.down_claim(name, None, now).map(|(state, _, _)| state)),
        };
        let readings = Readings {
            pane_wakes,
            live_waiter: Reading::Unknown,
            busy: Reading::known(crate::beacons::busy_hook(self.store, name, now)),
            down,
            ..Readings::default()
        };
        let (verdict, _) = crate::beacons::wake_path(
            name,
            &readings,
            now,
            std::path::Path::new("/proc"),
            self.settings,
            &self.store.global_dir,
            self.store,
        );
        verdict == crate::beacons::COVERED
    }

    /// The wake census's `(verdict, why)` for `name`, or None when the plane reaches it (a wait parked here, or one that rang inside beacons.rearm_grace_s).
    pub(crate) fn wake_verdict(&self, name: &str, now: f64) -> Option<(String, String)> {
        self.wake_verdict_in(name, now, None)
    }

    /// [`Self::wake_verdict`] for a post to `room`, whose own rows are evidence of life (`Self::down_claim`).
    pub(crate) fn wake_verdict_in(&self, name: &str, now: f64, room: Option<&str>) -> Option<(String, String)> {
        self.wake_verdict_for(name, now, room, None)
    }

    fn wake_verdict_for(&self, name: &str, now: f64, room: Option<&str>, id: Option<&str>) -> Option<(String, String)> {
        use crate::beacons::Reading;
        let live = roster::resolve_live_seat(self.store, name, now as i64);
        let target = live.as_deref().unwrap_or(name);
        let pane_wakes = self.pane_woken(target);
        let pane = matches!(pane_wakes, Reading::Known(true));
        let grace = crate::beacons::REARM_GRACE_S;
        let key = id.map(|_| room.map(slug).unwrap_or_else(|| dm_room(name)));
        let post = key.as_deref().zip(id);
        let awake = |s: &str| self.wake.parked(s) || self.wake.rang_for(s, now, grace, post);
        if !pane && (awake(target) || (target != name && awake(name))) {
            return None;
        }
        let down = match self.seats {
            None => Reading::Unknown,
            Some(_) => Reading::known(self.down_claim(target, room, now).map(|(state, _, _)| state)),
        };
        let readings = crate::beacons::Readings {
            pane_wakes,
            live_waiter: Reading::Unknown,
            busy: Reading::known(crate::beacons::busy_hook(self.store, target, now)),
            unoffered_post: post.is_some(),
            down,
            ..crate::beacons::Readings::default()
        };
        Some(crate::beacons::wake_path(target, &readings, now, std::path::Path::new("/proc"), self.settings, &self.store.global_dir, self.store))
    }

    /// `name`'s DOWN verdict from duty 2's census, read once per answer (`SeatSide::down_verdict`, which confirms a DOWN
    /// on a census walked now); None when no census is bound or it does not read the program down.
    pub(crate) fn down_of(&self, name: &str) -> Down {
        let seats = self.seats?;
        let mut seen = self.down_seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.entry(name.to_owned()).or_insert_with(|| seats.down_verdict(name)).clone()
    }

    pub(crate) fn down_claim(&self, name: &str, room: Option<&str>, now: f64) -> Down {
        let down = self.down_of(name)?;
        if self.beating(name, now) {
            return None;
        }
        /// Seconds a recipient's recent room post overrules a stale DOWN verdict.
        const RECIPIENT_POSTED_FRESH_S: f64 = 1_800.0;
        let posted_s = RECIPIENT_POSTED_FRESH_S;
        let posted = room.filter(|_| posted_s > 0.0).and_then(|r| last_post_at(&self.store.room_path(r), name));
        if posted.is_some_and(|t| (-60.0..posted_s).contains(&(now - t))) {
            return None;
        }
        Some(down)
    }

    pub(crate) fn beating(&self, name: &str, now: f64) -> bool {
        const ROSTER_FRESH_S: f64 = 120.0;
        let fresh_s = ROSTER_FRESH_S;
        let rows = roster::load_roster_shared(self.store);
        roster::last_seen(self.store, name, roster::seat_row(name, &rows)).is_some_and(|seen| (0.0..fresh_s).contains(&(now - seen)))
    }

    pub(crate) fn sleeping_expert_line(&self, name: &str, now: f64) -> Option<String> {
        let live = roster::resolve_live_seat(self.store, name, now as i64);
        let target = live.as_deref().unwrap_or(name);
        let record = self.seats.map_or_else(|| crate::restroute::record_of(self.store, target), |s| s.record(target));
        let (topic, ended) = fleetd_seats::wake::rest::sleeping_expert(&record, now)?;
        let say = |s: &str, cap: usize| crate::names::clip(launder(s).replace('\t', " ").trim(), cap);
        /// Notice returned to senders addressing a sleeping expert seat.
        const ASLEEP_EXPERT_SENDER_LINE: &str = "fleet chat: addressee @{seat} is ASLEEP with its goal ended at {ended}; no post, pane or wait of its own opens it. Ask it with `fleet expert ask {topic}`. The post was written and its row waits in {seat}'s inbox.";
        Some(ASLEEP_EXPERT_SENDER_LINE.replace("{seat}", &launder(target))
            .replace("{topic}", &launder(&topic)).replace("{ended}", &launder(&ended))
            .replace("{seat_quoted}", &say(target, 64)).replace("{topic_quoted}", &say(&topic, 64)))
    }

    pub(crate) fn held_line(&self, name: &str, now: f64) -> Option<String> {
        use fleetd_seats::wake::{rest, Reader};
        let live = roster::resolve_live_seat(self.store, name, now as i64);
        let target = live.as_deref().unwrap_or(name);
        let say = |s: &str, cap: usize| crate::names::clip(launder(s).replace('\t', " ").trim(), cap);
        match crate::look::rest_record(self.store, self.settings, target) {
            Reader::Absent => None,
            Reader::Unknown(why) => {
                let reason = format!(
                    "the owner-rest record for {seat} is UNREADABLE ({why}): every waker holds as if the seat were resting, and no surface calls it RESTING; \u{60}fleet seat rest {seat} --end\u{60} rewrites it",
                    seat = say(target, 64),
                    why = say(&why, 240)
                );
                /// Notice returned to senders when addressee delivery hold status is unknown.
                const REST_UNKNOWN_SENDER_LINE: &str = "fleet chat: addressee @{seat} delivery hold is UNKNOWN ({reason}), so whether its wait rings is unknown; the post was still written.";
                Some(REST_UNKNOWN_SENDER_LINE.replace("{seat}", &launder(target)).replace("{reason}", &reason))
            }
            Reader::Read(rec) if rest::over(&rec, now) || rest::any_word(&rec) => None,
            Reader::Read(rec) if rest::answers_only(&rec) => rest::answers_words(&rec).map(|words| format!("fleet chat: addressee @{}: {words}. A row that names a commit or asks a question reaches it now, any other waits until then; the post was written.", launder(target))),
            Reader::Read(rec) if rec.rest.contains_key(fleetd_seats::fleetdrain::STOP_REST_FIELD) => {
                /// Notice returned to senders when the addressee was stopped by a person (`fleet stop`).
                const STOPPED_SENDER_LINE: &str = "fleet chat: addressee @{seat} is {words} since {since}: your message is kept and waits, and nothing acts on it until \u{60}fleet start {seat}\u{60}.";
                Some(STOPPED_SENDER_LINE.replace("{seat}", &launder(target)).replace("{words}", &launder(&rec.because)).replace("{since}", &rest::epoch_ts(rec.at)))
            }
            Reader::Read(rec) => {
                /// Notice returned to senders when addressee deliveries are held by rest.
                const REST_HELD_SENDER_LINE: &str = "fleet chat: addressee @{seat} is {reason}: its deliveries are held and its wait will not ring until `fleet seat rest {seat} --end`; the post was still written.";
                Some(REST_HELD_SENDER_LINE.replace("{seat}", &launder(target)).replace("{reason}", &launder(&rest::phrase_named(&rec, &rest::owner_names(self.store.settings_root())))))
            }
        }
    }

    /// Whether `seat` is known to be resting (an active whole rest record or a `desired_down` seat record; never a
    /// pace-only rest, an ended rest, or an unreadable rest file).
    pub(crate) fn rests_known(&self, seat: &str, now: f64) -> bool {
        use fleetd_seats::wake::{rest, Reader};
        let live = roster::resolve_live_seat(self.store, seat, now as i64);
        let target = live.as_deref().unwrap_or(seat);
        let record = self.seats.map_or_else(|| crate::restroute::record_of(self.store, target), |s| s.record(target));
        if rest::down_of(&record).is_some() {
            return true;
        }
        matches!(crate::look::rest_record(self.store, self.settings, target), Reader::Read(rec) if !rest::over(&rec, now) && !rest::answers_only(&rec))
    }

    /// Whether `seat` stands at a rest that no invite or ask reaches it through: any but a rest for pace, which answers asks.
    pub(crate) fn rests_whole(&self, seat: &str, now: f64) -> bool {
        let live = roster::resolve_live_seat(self.store, seat, now as i64);
        let target = live.as_deref().unwrap_or(seat);
        self.rests_known(seat, now) || (!crate::look::answers_only(self.store, self.settings, target, now) && self.held_line(seat, now).is_some())
    }

    /// Where a row this caller addresses to `seat` goes while `seat` rests (`restroute::target`): the seat side's record of it (the store's register read where none is bound), and duty 2's DOWN reading, cached a candidate an answer.
    fn helper_to_alive(&self, seat: &str, id: &str) -> bool {
        let Ok(Some(record)) = fleetd_seats::record::record_read(&self.store.global_dir, seat) else { return true };
        let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return true };
        let Some(dirs) = fleetd_seats::helperdoor::folders(&record, session, f64::MIN) else { return true };
        let (flow, child) = match id.split_once('/') {
            Some((flow, child)) => (Some(flow), child),
            None => (None, id),
        };
        let leaf = format!("agent-{child}");
        dirs.iter().any(|dir| {
            let dir = flow.map_or_else(|| dir.clone(), |f| dir.join("workflows").join(f));
            fleetd_seats::helperdoor::stands_in(&dir, &format!("{leaf}.meta.json")) || fleetd_seats::helperdoor::stands_in(&dir, &format!("{leaf}.jsonl"))
        })
    }

    fn helper_proven_running(&self, seat: &str, addr: &str) -> bool {
        use fleetd_seats::helperdoor;
        let Ok(Some(record)) = fleetd_seats::record::record_read(&self.store.global_dir, seat) else { return false };
        let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return false };
        let Some(dir) = helperdoor::helpers_dir(&record, session) else { return false };
        let Ok(listed) = fs::read_dir(&dir) else { return false };
        let mut fits = std::collections::BTreeMap::new();
        for entry in listed {
            let Ok(entry) = entry else { return false };
            let path = fleetd_infra::transcript::plain_name(&entry.path());
            let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("agent-")?.strip_suffix(".jsonl")) else { continue };
            if id.eq_ignore_ascii_case(addr) || crate::render::helper_short_id(seat, id).eq_ignore_ascii_case(addr) {
                fits.insert(id.to_string(), entry.path());
            }
        }
        let mut fits = fits.into_iter();
        let (Some((id, path)), None) = (fits.next(), fits.next()) else { return false };
        let stop = helperdoor::StopSettings::default();
        // fail-open-allow: an age that does not read is no proof, and the row reaches the parent
        let fresh = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age.as_secs_f64() < stop.live_max_age_s);
        let others = crate::boundary::lane_helper_ids(&self.store.room_path(&dm_room(seat)));
        let deadline = helperdoor::budget_deadline(std::time::Instant::now(), stop.count_budget_s);
        fresh && crate::boundary::helper_addressed_to(addr, seat, &id, &others) && helperdoor::claude_helper_running_with(&dir, &id, &path, &stop, Some(deadline)) == Some(true)
    }

    pub(crate) fn rest_route(&self, seat: &str, now: f64) -> Option<String> {
        let record = || self.seats.map_or_else(|| crate::restroute::record_of(self.store, seat), |s| s.record(seat));
        crate::restroute::target(self.store, self.settings, seat, &self.me.name, now, &record, &|c| self.down_of(c).is_some())
    }

    /// Each JOINED addressee that rests gains its route target as a further addressee, stamped `routed_from` with the
    /// rested seat (`restroute::route_caps`, the one routing every writer of an addressed row applies).
    /// `room` is where the row goes: in a pair's standing room the other of the pair is owed it unnamed.
    fn route_rested(&self, caps: &mut Vec<Value>, room: &str, rows: &Map<String, Value>, failed: bool, now: f64) {
        let partner = crate::restroute::pair_partner(self.store, self.settings, room, &self.me.name);
        crate::restroute::route_caps(caps, partner.as_deref(), &|seat| self.rest_route(seat, now), &|to| self.capability(to, rows, failed));
    }

    fn stamp_shared_membership(&self, caps: &mut Vec<Value>, room: &str) {
        let project = match crate::shared_rooms::room_status(self.settings, room) {
            crate::shared_rooms::RoomStatus::Shared(project) => project,
            _ => return,
        };
        let held = crate::shared_rooms::Held::kept(self.store, &project);
        for cap in caps.iter_mut() {
            let name = cap.get("raw").and_then(Value::as_str).unwrap_or("").to_string();
            if name.is_empty() || !held.holds_agent(&name) {
                continue;
            }
            if let Some(map) = cap.as_object_mut() {
                map.insert("membership".into(), json!("JOINED"));
                map.insert("evidence".into(), json!("shared-room"));
                map.insert("canonical".into(), json!(map.get("canonical").and_then(Value::as_str).unwrap_or(name.as_str()).to_string()));
            }
        }
    }

    /// The sender's line for an addressee whose row the post routed to `to` (`chat.rest_routed_sender_line`): the
    /// rest's own phrase, and who holds the row now. None when the seat no longer reads resting.
    pub(crate) fn routed_line(&self, seat: &str, to: &str, now: f64) -> Option<String> {
        use fleetd_seats::wake::{rest, Reader};
        // A seat resting by its record's desired-down mark alone (no standing rest record) says that mark.
        let down = || {
            let record = self.seats.map_or_else(|| crate::restroute::record_of(self.store, seat), |s| s.record(seat));
            rest::down_of(&record).map(|d| launder(&rest::describe_down(&d)))
        };
        let reason = match crate::look::rest_record(self.store, self.settings, seat) {
            Reader::Absent => down()?,
            Reader::Read(rec) if rest::over(&rec, now) => down()?,
            Reader::Read(rec) => launder(&rest::phrase_named(&rec, &rest::owner_names(self.store.settings_root()))),
            Reader::Unknown(why) => format!("UNREADABLE as a rest record ({}), which every waker holds as a rest", launder(&why)),
        };
        const REST_ROUTED_SENDER_LINE: &str = "fleet chat: addressee @{seat} is {reason}; routed to @{to}, who owes this row now (seats.rest_rows_to is lead); it still reaches @{seat} when its rest ends.";
        Some(REST_ROUTED_SENDER_LINE.replace("{seat}", &launder(seat)).replace("{reason}", &reason).replace("{to}", &launder(to)))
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
                let parent = if let Some(project) = crate::shared_rooms::project_for(self.settings, room) {
                    crate::shared_rooms::SharedRooms::for_store(self.store)
                        .read_checked_room(&project, room)
                        .rows
                        .iter()
                        .rev()
                        .find(|r| r.get("id").and_then(Value::as_str) == Some(parent_id.as_str()))
                        .cloned()
                } else {
                    crate::span_index::find_last_obj_by_id_path(
                        &self.store.room_path(room),
                        &parent_id,
                    )
                    .ok()
                    .flatten()
                };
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
                        let checked = read_checked_render(self.store, room);
                        let refs = checked.refs();
                        let index = Index::of(&refs);
                        fmt(row, &verifier, Some(&index), None)
                    }
                }
            } else {
                let checked = read_checked_render(self.store, room);
                let refs = checked.refs();
                let index = Index::of(&refs);
                fmt(row, &verifier, Some(&index), None)
            }
        } else {
            let checked = read_checked_render(self.store, room);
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
            if let Some(neighbour) = row.get("helper_to").and_then(Value::as_str).filter(|_| crate::render::truthy(row.get("ambient"))) {
                // Nothing runs for this row when a helper stops (`chat_delivery.ts` answers PostToolUse alone), so the sender
                // is told what is left behind. No wake note: the parent is not woken for it, by a typed pane line either.
                notes.push(format!(
                    "fleet chat: helper {} is told at its next tool call. If it ends first, the row stays unread in {}'s lane: {id}",
                    launder(neighbour), launder(row.get("dm").and_then(Value::as_str).unwrap_or(""))
                ));
            } else if wrote {
                notes.extend(self.wake_notes(row, Some(room)));
                notes.extend(self.whose_note(row, to));
            }
            return (vec![format!("fleet chat [dm] {line}"), format!("fleet chat: id {id}")], notes);
        }
        let mut lines = vec![format!("fleet chat [{}] {line}", crate::roomname::shown(self.settings, room))];
        lines.extend(disclosure(row));
        let mut notes = Vec::new();
        let text = fleetd_infra::chat_lead::heard(row).unwrap_or("");
        if !address::declared_fyi(text) && (crate::render::truthy(row.get("addressees")) || crate::render::truthy(row.get("rfrom"))) {
            if let Some(lead) = self.report_lead(text) {
                notes.push(REPORT_HINT.replace("%s", &lead));
            }
        }
        if wrote {
            notes.extend(self.wake_notes(row, Some(room)));
            if !crate::render::truthy(row.get("react")) {
                notes.extend(self.whose_note(row, None));
            }
        }
        // In a shared room its own names count, and the home has said which of them nobody bears.
        if !row.contains_key(ELSEWHERE) && !matches!(crate::shared_rooms::room_status(self.settings, room), crate::shared_rooms::RoomStatus::Shared(_)) {
            notes.extend(self.ghost_mention_notes(row));
        }
        notes.extend(self.shared_named.lock().unwrap_or_else(|e| e.into_inner()).drain(..));
        lines.push(format!("fleet chat: id {id}"));
        lines.extend(crate::shared_rooms::not_called(row, self.settings).into_iter().map(|why| format!("fleet chat: {why}")));
        (lines, notes)
    }

    /// post.py report_lead: the report verb a row leads with, past its leading tokens.
    pub(crate) fn report_lead(&self, text: &str) -> Option<String> {
        if text.trim().is_empty() {
            return None;
        }
        let lead = address::lead_tokens(text);
        let low = text[lead.len()..].to_lowercase();
        for word in crate::needs_act::REPORT_LEADS {
            let w = word.to_lowercase();
            if let Some(after) = low.strip_prefix(w.as_str()) {
                if after.chars().next().is_none_or(|c| !crate::address::py_word(c)) {
                    return Some((*word).to_string());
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
            // A service has no roster row: an answer to a row of the voice reaches it by that row.
            let answers = crate::render::truthy(row.get("reply_to")) && is_service_name(self.settings, &parent);
            if raw.is_empty() || answers || folded.contains(&parent.to_lowercase()) || !seen.insert(raw.to_lowercase()) {
                continue;
            }
            if let Some(record) = roster::register_record(self.store, &parent) {
                if matches!(self.pane_woken(&parent), crate::beacons::Reading::Known(true)) {
                    continue;
                }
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
pub(crate) fn sealed_marker(text: &str) -> Option<String> {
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
/// A DM stamped `routed_to` names its own seat's route the same way.
fn routed_of(row: &Map<String, Value>) -> std::collections::BTreeMap<String, String> {
    let dm = row.get("dm").and_then(Value::as_str).zip(row.get(crate::restroute::ROUTED_TO).and_then(Value::as_str))
        .map(|(seat, to)| (seat.to_lowercase(), to.to_owned()));
    row.get("addressees").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| Some((c.get("routed_from")?.as_str()?.to_lowercase(), c.get("canonical")?.as_str()?.to_owned())))
        .chain(dm)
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

/// Whether a task row reads closed, mirroring `fleetd_tasks::record::closed` (this crate cannot name that crate: it
/// depends on this one). A native row is closed by its `state` (done or abandoned); a ledger row with no `state` is
/// closed once its `status` is neither empty, open nor in_progress.
fn task_row_closed(row: &Value) -> bool {
    match row.get("state").and_then(Value::as_str).unwrap_or("") {
        "" => !matches!(row.get("status").and_then(Value::as_str).unwrap_or(""), "" | "open" | "in_progress"),
        state => matches!(state, "done" | "abandoned"),
    }
}

/// tags.LiveChecks: the records a tagged row's check reads.
impl crate::tags::Checks for Poster<'_> {
    fn task(&self, reference: &str) -> (crate::tags::Answer, String) {
        use crate::tags::Answer;
        let Some(rows) = self.rows else {
            return (Answer::Unknown, crate::tags::NO_TASK_BOARD.into());
        };
        match rows(reference) {
            Some(_) => (Answer::Yes, format!("{reference} stands on the task board")),
            None => (Answer::No, format!("no {reference} on the task board")),
        }
    }
    fn task_closed(&self, reference: &str) -> (crate::tags::Answer, String) {
        use crate::tags::Answer;
        let Some(rows) = self.rows else {
            return (Answer::Unknown, crate::tags::NO_TASK_BOARD.into());
        };
        match rows(reference).map(|row| task_row_closed(&row)) {
            Some(true) => (Answer::Yes, format!("{reference} is closed on the task board")),
            Some(false) => (Answer::No, format!("{reference} is not closed on the task board")),
            None => (Answer::No, format!("no {reference} on the task board")),
        }
    }
    fn lane(&self, name: &str) -> (crate::tags::Answer, String) {
        use crate::tags::Answer;
        let named = (1..=200).contains(&name.len()) && !name.contains("..")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b));
        if !named {
            return (Answer::No, format!("{} is not a lane name", crate::render::py_repr(&json!(name))));
        }
        match crate::landing::holds_lane(&self.store.global_dir, self.settings, name) {
            Ok(true) => (Answer::Yes, format!("lane/{name}")),
            Ok(false) => (Answer::No, format!("no lane/{name} in the registered projects' clones here")),
            Err(why) => (Answer::Unknown, why),
        }
    }
    fn landed(&self, sha: &str) -> (crate::tags::Answer, String) {
        use crate::{landing::Landing, tags::Answer};
        if !fleetd_infra::crypto::is_lower_hex_range(sha, 7, 64) {
            return (Answer::No, format!("{} is not a commit", crate::render::py_repr(&json!(sha))));
        }
        match crate::landing::of_tip(&self.store.global_dir, self.settings, sha) {
            Landing::Landed(by) => (Answer::Yes, by),
            Landing::Unlanded => (Answer::No, format!("no registered project's trunk reaches {sha}")),
            Landing::Unknown(why) => (Answer::Unknown, why),
        }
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
            Some(Err(why)) if why.starts_with(&format!("no message matches id {}", crate::locate::py_quote(reference.trim()))) => (Answer::No, format!("no row {reference}")),
            Some(Err(why)) => (Answer::Unknown, why),
            None => (Answer::Unknown, "the rooms did not read".into()),
        }
    }
}

/// How far back from a room file's end `last_post_at` looks: a recent post sits in its tail, and a DOWN claim reads no more.
const POSTED_TAIL_BYTES: u64 = 512 * 1024;

/// How far back from a room file's end `sent_since` looks: a resend inside `chat.dup_send_window_s` sits in the last rows,
/// and a post's prepare reads O(delta), never the room (chat_span_reads.rs holds 4 prepares on a 3 MiB room under 1 MiB). A
/// room that took more than this in the window reads no resend, and the send goes on.
const RESEND_TAIL_BYTES: u64 = 64 * 1024;

/// How long words of the owner a seat passed on are not passed on to the same place again: as long as he may take to answer.
const RELAYED_WINDOW_S: f64 = 1800.0;

/// `seat`'s rows in the room file `path`, newest first, each with its time, read from the file's last `bytes`.
/// An unreadable file reads as no rows. A cut first line (start > 0) is no row; serde refuses it and the scan moves on.
pub(crate) fn rows_from(path: &std::path::Path, seat: &str, bytes: u64) -> Vec<(Value, f64)> {
    let tail = crate::delivery::read_last_bytes(path, bytes)
        .map(|buf| String::from_utf8_lossy(&buf).into_owned())
        .unwrap_or_default();
    tail.lines()
        .rev()
        .filter(|line| line.contains(seat))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row.get("from").and_then(Value::as_str) == Some(seat))
        .filter_map(|row| {
            let at = crate::readop::parse_ts_epoch(row.get("ts").and_then(Value::as_str)?)? as f64;
            Some((row, at))
        })
        .collect()
}

/// The time of `seat`'s newest row in the room file `path` (its `from` and `ts`), else None. Unsigned evidence of life
/// only: it can suppress a DOWN line, never make one.
pub(crate) fn last_post_at(path: &std::path::Path, seat: &str) -> Option<f64> {
    // fail-open-allow: an unreadable room file is no evidence of life, so the DOWN verdict stands (this read can only suppress).
    rows_from(path, seat, POSTED_TAIL_BYTES).first().map(|(_, at)| *at)
}

/// The id and time of `seat`'s newest row in the room file `path` from `since` on that says `text` (whitespace aside) under
/// the parent `reply_to`, else None. A row that `relays` the same prompts of the owner counts from [`RELAYED_WINDOW_S`] before `now`.
fn sent_since(path: &std::path::Path, seat: &str, text: &str, reply_to: Option<&Value>, relays: Option<&Value>, since: f64, now: f64) -> Option<(String, f64)> {
    // fail-open-allow: an unreadable room is no proof of a resend, so the send goes on (this read can only refuse).
    let words = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
    let want = words(text);
    let tail = if relays.is_some() { POSTED_TAIL_BYTES } else { RESEND_TAIL_BYTES };
    rows_from(path, seat, tail).into_iter().find_map(|(row, at)| {
        let same = (at >= since || at >= now - RELAYED_WINDOW_S && relays.is_some() && row.get(crate::ownerproof::FIELD) == relays)
            && row.get("reply_to").filter(|v| crate::render::truthy(Some(v))) == reply_to.filter(|v| crate::render::truthy(Some(v)))
            && row.get("text").and_then(Value::as_str).is_some_and(|t| words(t) == want);
        same.then(|| (row.get("id").and_then(Value::as_str).unwrap_or("?").to_string(), at))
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

    #[test]
    fn the_wake_command_the_pages_print_reaches_the_seat() {
        fn shell_words(line: &str) -> Vec<String> {
            let mut words = Vec::new();
            let mut word = String::new();
            let mut quoted = false;
            let mut started = false;
            for c in line.chars() {
                if quoted {
                    if c == '"' { quoted = false; } else { word.push(c); }
                } else if c == '"' {
                    quoted = true;
                    started = true;
                } else if c.is_whitespace() {
                    if started {
                        words.push(std::mem::take(&mut word));
                        started = false;
                    }
                } else {
                    word.push(c);
                    started = true;
                }
            }
            if started {
                words.push(word);
            }
            words
        }
        /// The `fleet chat post|reply|dm` and `fleet dm` spellings, as (verb, args); every other printed command is another
        /// door's and stays unread here.
        fn chat_door(words: &[String]) -> Option<(&'static str, Vec<String>)> {
            let flat: Vec<&str> = words.iter().map(String::as_str).collect();
            let (verb, rest) = match flat.as_slice() {
                ["fleet", "dm", rest @ ..] | ["fleet", "chat", "dm", rest @ ..] => ("dm", rest),
                ["fleet", "chat", "post", rest @ ..] => ("post", rest),
                ["fleet", "chat", "reply", rest @ ..] => ("reply", rest),
                _ => return None,
            };
            Some((verb, rest.iter().map(|w| w.to_string()).collect()))
        }
        /// The `...`-spans of a printed line, each a command as printed.
        fn backticked(text: &str) -> Vec<String> {
            text.split('`').skip(1).step_by(2).map(str::to_owned).collect()
        }

        let dir = std::env::temp_dir().join(format!("fleetd-chat-wake-command-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::write(dir.join("chat").join("alpha.jsonl"), "").unwrap();
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, Caller { name: "lead".into(), public_key_hex: "0".repeat(64), principal_id: None, project_id: None });

        let mut printed = vec![
            fleetd_bones::seat_passes::health::seathealth_page_text("alpha", "api", "3 consecutive failed request(s)", 900_000_000, "its rescuer", "", None, Some(0)),
            fleetd_bones::seat_passes::health::seathealth_page_text("alpha", "api", "its last turn ended on an API error at 02:10Z and nothing has run in its session since (5 min): \"Connection lost mid-response\"; fleet has no remedy for this error", 900_000_000, "its rescuer", "", None, Some(0)),
        ];
        printed.push(
            fleetd_seats::seatwords::MOVED
                .iter()
                .find(|(w, _)| *w == "wake")
                .map(|(_, text)| (*text).to_owned())
                .expect("the wake word's moved text"),
        );

        let mut ran = 0;
        for line in &printed {
            for command in backticked(line) {
                let command = command.replace("<seat>", "alpha");
                let Some((verb, args)) = chat_door(&shell_words(&command)) else { continue };
                ran += 1;
                p.prepare_in(verb, &args, None, ("ops", false), &format!("aa0000009{ran:02}"), None)
                    .unwrap_or_else(|e| panic!("the printed command `{command}` was refused: {}", e.text));
            }
        }
        assert_eq!(ran, 3, "each of the three places printed one wake command: {printed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dm_to_a_name_nobody_bears_is_refused_and_a_seats_goes() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-nobody-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: "0".repeat(64), principal_id: None, project_id: None });
        let mut n = 0;
        let mut dm = |to: &str| {
            n += 1;
            p.prepare_in("dm", &[to.to_string(), "hello".to_string()], None, ("ops", false), &format!("aa00000015{n:02}"), None).map(|_| ()).map_err(|e| e.text)
        };
        // No register at hand is doubt, and doubt sends.
        assert_eq!(dm("no-such-seat"), Ok(()), "an empty register judges no name");
        // Seat records and no roster row yet: the register names who there is.
        let records = dir.join("seats");
        std::fs::create_dir_all(&records).unwrap();
        fleetd_seats::record::put_map(&Register::new(&records, &records), "napper", &mut Map::new()).unwrap();
        for roster in [None, Some(json!({"a": {}, "napper": {}}))] {
            if let Some(rows) = roster {
                std::fs::write(dir.join("chat").join(".roster.json"), rows.to_string()).unwrap();
            }
            let gone = dm("no-such-seat").expect_err("nobody bears it");
            assert!(gone.contains("Nothing was sent"), "{gone}");
            assert!(gone.contains("Is it code? Put it between backticks, a diff in a fence of three, and it is no address."), "{gone}");
            let flag = dm("--napper").expect_err("a mistyped option is no name");
            assert!(flag.contains("Nothing was sent") && flag.contains("fleet dm NAME -- 'text'"), "{flag}");
            let near = dm("napperr").expect_err("a near miss");
            assert!(near.contains("did you mean 'napper'"), "{near}");
            assert!(near.contains("Is it code? Put it between backticks, a diff in a fence of three, and it is no address."), "{near}");
            assert_eq!(dm("napper"), Ok(()), "a seat that sleeps");
        }
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn the_held_line_reads_the_rest_dir_setting_under_the_fleet_global() {
        let global = std::env::temp_dir().join(format!("fleetd-chat-rest-dir-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(global.join(".state").join("seat-rest")).unwrap();
        std::fs::write(global.join(".state").join("seat-rest").join("napper.json"),
            json!({"v": 1, "seat": "napper", "by": "owner", "kind": null, "because": "back at \"noon\"", "at": 100}).to_string()).unwrap();
        let store = ChatStore::new(state_root.join("chat"), &state_root).with_settings_root(&global);
        let (settings, wake) = (store.settings(), WakePlane::new());
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let held = p.held_line("napper", 1000.0).expect("a standing rest under .state/seat-rest is held");
        assert!(held.contains("@napper is RESTING (owner pause since 1970-01-01T00:01:40Z: \"back at \"noon\"\"; recorded by owner)"), "{held}");
        let _ = std::fs::remove_dir_all(&global);
    }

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
        let mut p = Poster::new(&store, &settings, &wake, caller("a"));
        let ready = p.prepare_in("post", &["@napper please run the test driver".into()], None, ("ops", false), "aa0000000001", None).unwrap();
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
        let live = p.prepare_in("post", &["@calm look".into()], None, ("ops", false), "aa0000000002", None).unwrap();
        let caps = live["row"]["addressees"].as_array().cloned().unwrap_or_default();
        assert!(caps.len() == 1 && caps[0].get("routed_from").is_none(), "{caps:?}");

        let sealed = p.seal("pair-13748", "@napper look at the pair plan", None, None).unwrap();
        let routed = cap_of(sealed["row"].as_object().unwrap(), "lead-seat").expect("the meld say gains the lead");
        assert_eq!(routed["routed_from"], json!("napper"), "{routed}");

        // The lead posting to the seat it covers is not handed its own row back: held, as before.
        let mut lead = Poster::new(&store, &settings, &wake, caller("lead-seat"));
        assert_eq!(lead.rest_route("napper", now), None);
        let own = lead.prepare_in("post", &["@napper look".into()], None, ("ops", false), "aa0000000003", None).unwrap();
        assert!(cap_of(own["row"].as_object().unwrap(), "lead-seat").is_none(), "{own:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // seats.rest_rows_to hold: the rows wait for its resume and the sender reads held.
        let dir = setup("hold", json!({"seats.integrator_seat": "lead-seat", "seats.rest_rows_to": "hold"}));
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, caller("a"));
        let held = p.prepare_in("post", &["@napper look".into()], None, ("ops", false), "aa0000000004", None).unwrap();
        let row = held["row"].as_object().unwrap().clone();
        assert!(cap_of(&row, "lead-seat").is_none(), "{row:?}");
        assert!(p.wake_notes(&row, Some("ops")).iter().any(|n| n.contains("its deliveries are held")), "held under hold");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_job_to_a_moving_seat_is_told_to_wait_and_a_stop_is_not() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-move-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let seats = store.global_dir.join("seats");
        std::fs::create_dir_all(&seats).unwrap();
        std::fs::write(seats.join("mover.json"), br#"{"seat":"mover","worktree":"/w/first"}"#).unwrap();
        std::fs::write(seats.join("mover.relaunch.queued"), br#"{"seat":"mover","args":["mover","--cwd","/w/second"]}"#).unwrap();
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let notes = |text: &str| {
            let mut m = Map::new();
            m.insert("from".into(), Value::String("a".into()));
            m.insert("text".into(), Value::String(text.into()));
            m.insert("dm".into(), Value::String("mover".into()));
            p.wake_notes(&m, None)
        };
        let job = notes("[ACT] @mover fix it");
        assert!(job.len() == 1 && job[0].contains("is moving to /w/second") && job[0].contains("waits for the move"), "{job:?}");
        assert!(!notes("@mover STOP").iter().any(|n| n.contains("waits for the move")), "a stop is never held");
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

    #[test]
    fn a_post_to_a_sleeping_expert_tells_its_asker_the_command_that_opens_it() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-asleep-expert-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        // Real time, as `wake_notes` reads it: the record's `until` is measured against the pass's own clock.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let mark = |until: f64| json!({"topic": "fleetd front", "sid": "sid", "until": until});
        let stopped = json!({"by": "fleet-demokd-expert", "at": "2026-12-25T20:38:03Z"});
        // The last three are the controls: each must read exactly as it did before.
        for (seat, expert, stop) in [
            ("expert-sleeping", Some(mark(now - 3600.0)), Some(stopped.clone())),
            ("expert-awake", Some(mark(now + 3600.0)), Some(stopped.clone())),
            ("stopped-plain", None, Some(stopped)),
            ("plain", None, None),
        ] {
            let mut rec = json!({"seat": seat, "harness": "claude-native"});
            if let Some(m) = expert {
                rec["expert"] = m;
            }
            if let Some(s) = stop {
                rec["stopped"] = s;
            }
            let serde_json::Value::Object(mut map) = rec else { unreachable!() };
            fleetd_seats::record::put_map(
                &fleetd_seats::record::Register::new(dir.join("seats"), dir.join("seats")).with_global_dir(dir.clone()),
                seat, &mut map).unwrap();
        }
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let notes = |dm: &str| {
            let mut m = Map::new();
            m.insert("from".into(), Value::String("a-seat".into()));
            m.insert("text".into(), Value::String(format!("@{dm} fab task list")));
            m.insert("dm".into(), Value::String(dm.into()));
            p.wake_notes(&m, None)
        };
        let out = notes("expert-sleeping");
        assert!(out.len() == 1 && out[0].contains("fleet expert ask fleetd front"), "{out:?}");
        assert!(out[0].contains("ASLEEP") && out[0].contains("goal ended"), "{out:?}");
        // The controls keep the alarm they already had (an awake expert still reads DEAF here) and gain nothing new.
        for seat in ["expert-awake", "stopped-plain", "plain"] {
            let held = notes(seat);
            assert!(
                !held.iter().any(|n| n.to_ascii_lowercase().contains("asleep")),
                "{seat} must gain no sleeping-expert line: {held:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A DEAF addressee with no parked wait and no live registry row gets the "no live beacon" note; a COVERED one (a
    /// waiting row whose pid is running) gets none. This is the tooth on `wake_notes`'s use of the real census: the
    /// registry reader decides, not a bare "not parked here" guess.
    #[test]
    fn wake_notes_names_only_an_addressee_the_census_reads_deaf() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-wakenotes-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        std::fs::create_dir_all(store.chat_dir.join(".roster.json")).unwrap();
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
        // No registry, nothing parked: the addressee reads DEAF and gets the note with "nobody there".
        let deaf = p.wake_notes(&row("ghost"), None);
        assert_eq!(deaf.len(), 1, "{deaf:?}");
        assert!(deaf[0].contains("ghost") && deaf[0].contains("no live beacon") && deaf[0].contains("nobody there"), "{deaf:?}");

        // A live registry row for "seat" (our own pid, waiting, ended null): the census reads COVERED -> "delivered".
        let beacons = crate::beacons::registry_dir(&store.global_dir);
        std::fs::create_dir_all(&beacons).unwrap();
        let pid = std::process::id();
        std::fs::write(beacons.join(format!("seat.{pid}.json")), br#"{"seat":"seat","phase":"waiting","ended":null}"#).unwrap();
        let covered = p.wake_notes(&row("seat"), None);
        assert_eq!(covered, vec!["fleet chat: seat: delivered"], "a covered addressee reports delivered: {covered:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seat_whose_one_shot_wait_the_post_just_rang_is_not_named_deaf() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rang-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        crate::testkit::write_roster(&store, serde_json::json!({"xray": {}}));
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
            crate::testwait::until("the wait parks", || wake.parked("xray"));
            let row = json!({"ts": "2026-12-08T18:14:00Z", "from": "a", "text": "@xray look at this", "id": "0123456789abcdef",
                             "addressees": [{"raw": "xray", "canonical": "xray", "membership": "JOINED"}]});
            let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&row).unwrap()));
            let (stored, target, wrote) = p.commit(&row, room, Some(&sig), false).map_err(|r| r.text).expect("the post commits");
            let rang = waiter.join().expect("waiter thread").unwrap_or_else(|r| panic!("the wait answers: {:?} {:?}", r.reason, r.detail));
            assert!(rang.ring.is_some(), "the mention rings the one-shot wait: {rang:?}");
            assert!(!wake.parked("xray"), "a one-shot wait that rang has left the plane");
            let (_, notes) = p.echo(&stored, &target, false, None, wrote);
            assert!(!notes.iter().any(|n| n.contains("xray has no live beacon")), "the post's own ring is not deafness: {notes:?}");
            assert!(notes.iter().any(|n| n == "fleet chat: xray: delivered"), "a ringed wait reports delivered: {notes:?}");
            wake.rung(&store, "xray", rang.ring.as_deref().unwrap()).unwrap();
            let reg = crate::beacons::registry_dir(&store.global_dir);
            std::fs::create_dir_all(&reg).unwrap();
            let ended = json!({"seat":"xray", "phase":"waiting", "ended_how":"once", "ended":crate::readop::now_epoch_f64()});
            std::fs::write(reg.join("xray.42.json"), ended.to_string()).unwrap();
            let mut next = row.clone();
            next["id"] = json!("1123456789abcdef");
            let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&next).unwrap()));
            let (second, target, wrote) = p.commit(&next, room, Some(&sig), false).map_err(|r| r.text).unwrap();
            assert!(wrote);
            let (_, notes) = p.echo(&second, &target, false, None, wrote);
            assert!(notes.iter().any(|n| n.contains("xray has no live beacon")), "a second post needs its own wake: {notes:?}");
            std::fs::remove_file(reg.join("xray.42.json")).unwrap();
            let grace = crate::beacons::REARM_GRACE_S;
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
    /// has a call after its last turn end, inside the 300 s busy-hook window.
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
        let d = store.fleet_global().join(".state").join("reflex-state").join(format!("s-{seat}"));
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
        assert!(notes.len() == 1 && notes[0].contains("crashed has no live beacon (program down (Crashed)") && notes[0].contains("nobody there"), "{notes:?}");
        let (verdict, why) = p.wake_verdict("working", now).expect("nothing is parked here");
        assert_eq!(verdict, crate::beacons::BUSY, "{why}");
        assert!(why.starts_with(crate::beacons::MID_TURN) && why.contains("duty 2's census does not read its program down"), "{why}");
        assert_eq!(p.wake_notes(&addressed("working"), None), vec!["fleet chat: working: held until its next step"]);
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

    #[test]
    fn a_resend_of_the_same_words_to_the_same_place_inside_the_window_is_refused() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-resend-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        std::fs::write(dir.join("chat").join(".roster.json"), json!({"a": {}, "seat-c": {}}).to_string()).unwrap();
        let (mut store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, me());
        assert_eq!(store.dup_send_window_s, 30.0, "the shipped window");
        let now = epoch_now();
        let sent = |room: &str, id: &str, text: &str, ago: f64| {
            let path = store.room_path(room);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let row = json!({"id": id, "from": "a", "ts": crate::readop::epoch_ts((now - ago) as i64), "text": text});
            let mut f = OpenOptions::new().create(true).append(true).open(&path).unwrap();
            writeln!(f, "{row}").unwrap();
        };
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        sent("ops", "aa00000000a1", "the gate is green at the lane tip", 5.0);
        let again = p.prepare_in("post", &w(&["the gate is  green at the lane tip "]), None, ("ops", false), "aa00000000b1", None).unwrap_err();
        assert!(again.text.contains("already sent as aa00000000a1") && again.text.contains("to #ops"), "{}", again.text);
        assert!(again.text.contains("nothing more is needed"), "{}", again.text);
        assert_eq!(again.rc, 1);
        p.prepare_in("post", &w(&["the gate is red at the lane tip"]), None, ("ops", false), "aa00000000b2", None).expect("a changed body posts");
        p.prepare_in("post", &w(&["the gate is green at the lane tip"]), None, ("elsewhere", false), "aa00000000b3", None).expect("another room posts");
        sent("late", "aa00000000a2", "old news, said again", 120.0);
        p.prepare_in("post", &w(&["old news, said again"]), None, ("late", false), "aa00000000b4", None).expect("a row past the window posts");
        let lane = store.resolve_dm_target(&dm_room("seat-c")).unwrap_or_else(|_| dm_room("seat-c"));
        sent(&lane, "aa00000000a3", "please take the parity pins", 3.0);
        let dm = p.prepare_in("dm", &w(&["seat-c", "please take the parity pins"]), None, ("ops", false), "aa00000000b5", None).unwrap_err();
        assert!(dm.text.contains("already sent as aa00000000a3") && dm.text.contains("to @seat-c"), "{}", dm.text);
        // danger: reached-people: a yes to "shall I?" sent the owner's words a second time. The same prompt of his is held
        // for half an hour; typed anew by him, past that, or with other words, it goes.
        let relayed = |text: &str, prompt: &str| json!({"text": text, "owner_words": [prompt]}).as_object().unwrap().clone();
        let path = store.room_path("relay");
        let line = |id: &str, text: &str, prompt: &str, ago: f64| json!({"id": id, "from": "a", "ts": crate::readop::epoch_ts((now - ago) as i64), "text": text, "owner_words": [prompt]}).to_string();
        std::fs::write(&path, [line("aa00000000c1", "his old line", "p0", 2000.0), line("aa00000000c2", "his line", "p1", 1500.0)].join("\n") + "\n").unwrap();
        let said = p.same_words_refusal(&relayed("his line", "p1"), "relay").unwrap();
        assert!(said.contains("already sent as aa00000000c2") && said.contains("it went out at "), "{said}");
        assert_eq!(p.same_words_refusal(&relayed("his line", "p2"), "relay"), None, "he typed it anew");
        assert_eq!(p.same_words_refusal(&relayed("his line, and the ipad too", "p1"), "relay"), None, "other words");
        assert_eq!(p.same_words_refusal(&relayed("his old line", "p0"), "relay"), None, "past the half hour");
        store.dup_send_window_s = 0.0;
        let mut p = Poster::new(&store, &settings, &wake, me());
        p.prepare_in("post", &w(&["the gate is green at the lane tip"]), None, ("ops", false), "aa00000000b6", None).expect("0 turns the guard off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Invented shop notices: a second one that says nearly the first (word sets 0.95 and 0.87 alike), past the exact-words
    /// resend check, is asked about once under chat.row_ask and kept whole, the next send passes, and so does every seat the
    /// setting does not name. One 0.69 alike is not asked.
    // danger: reached-people: every reader pays for a seat's repeated and overlong rows in every wake
    #[test]
    fn a_near_equal_or_overlong_row_is_asked_about_once_and_kept_whole() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rowask-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        std::fs::write(dir.join("chat").join(".roster.json"), json!({"a": {}}).to_string()).unwrap();
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, me());
        let set = |words: &[&str]| std::fs::write(dir.join("settings.json"), json!({"chat.row_ask": words}).to_string()).unwrap();
        let sent = |room: &str, id: &str, text: &str, ago: f64| {
            let path = store.room_path(room);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let row = json!({"id": id, "from": "a", "ts": crate::readop::epoch_ts((epoch_now() - ago) as i64), "text": text});
            writeln!(OpenOptions::new().create(true).append(true).open(&path).unwrap(), "{row}").unwrap();
        };
        let base = "The garden tool shop opened its spring shelf this morning with new rakes, two sizes of trowel and a long handled hoe that several neighbours had wanted since autumn. Pruning shears arrived oiled and wrapped, each blade checked against a willow twig before it went out front. Watering cans hang by the door where children can reach the small green ones. The seed drawer is sorted by month, so beans sit behind radishes and pumpkins wait at the back. A wheelbarrow with a squeaky axle is marked for repair, and the bench outside holds clay pots, twine, gloves and one straw hat that nobody has claimed. Please tell whoever minds the till that the ledger needs a fresh page, because yesterday's rain smudged the last totals for compost, mulch and bone meal.";
        for (room, tail) in [("one", "Also: kettle warm bring mug honey."), ("two", "Also: kettle warm bring mug honey lemon biscuits tin baker lends ovens drying lavender bunches cousin.")] {
            let second = [format!("{base} {tail}")];
            sent(room, "aa00000000f1", base, 40.0);
            set(&[]);
            p.prepare_in("post", &second, None, (room, false), "aa00000000c0", None).expect("unset, the second row posts as before");
            set(&["a=0/600"]);
            let asked = p.prepare_in("post", &second, None, (room, false), "aa00000000c1", None).unwrap_err();
            assert!(asked.text.contains("aa00000000f1") && asked.text.contains("say only what is new, or repeat with --again"), "{}", asked.text);
            let again = [second[0].clone(), "--again".to_string()];
            let ready = p.prepare_in("post", &again, None, (room, false), "aa00000000c2", None).expect("asked once, then it passes");
            assert_eq!(ready["row"]["text"], second[0].as_str(), "--again is no part of the row");
        }
        sent("other", "aa00000000f2", base, 40.0);
        set(&["a=0/600"]);
        p.prepare_in("post", &[format!("{base} Also: kettle warm bring mug honey lemon biscuits tin baker lends ovens drying lavender bunches cousin repairs bicycles sharpens scythes mends canvas aprons paints fences waxes wooden crates labels jars pickled onions counts spare bulb friday market ladder rope bucket shovel spade fork barrel apron ribbon candle pantry orchard.")], None, ("other", false), "aa00000000c7", None).expect("a row that says enough new is not asked");
        set(&["a=600/600"]);
        let long = "proof ".repeat(150);
        let asked = p.prepare_in("post", std::slice::from_ref(&long), None, ("three", false), "aa00000000c3", None).unwrap_err();
        assert!(asked.text.starts_with("TOO LONG, send 3 lines: what; sha; ask of whom.") && asked.text.contains("max 600 a minute"), "{}", asked.text);
        let kept = asked.text.split_whitespace().find(|word| word.ends_with(".txt")).expect("the refusal names the kept file");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), long.trim(), "nothing said is lost");
        p.prepare_in("post", std::slice::from_ref(&long), None, ("three", false), "aa00000000c4", None).expect("the same row sent again passes");
        p.prepare_in("post", &["a short row".to_string()], None, ("three", false), "aa00000000c5", None).expect("a short new row is never asked");
        set(&["other=600/600"]);
        p.prepare_in("post", &[long], None, ("four", false), "aa00000000c6", None).expect("a seat the setting does not name posts as before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: a limit on one row is met by more rows, and every reader pays more wakes for the same words
    #[test]
    fn pieces_of_one_text_are_asked_about_as_one_text() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rowask-cut-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        std::fs::write(dir.join("chat").join(".roster.json"), json!({"a": {}}).to_string()).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"chat.row_ask": ["a=1500/600"], "chat.owner_names": ["owner-one"]}).to_string()).unwrap();
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, me());
        let sent = |room: &str, id: &str, text: &str, ago: f64| {
            let path = store.room_path(room);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let row = json!({"id": id, "from": "a", "ts": crate::readop::epoch_ts((epoch_now() - ago) as i64), "text": text});
            writeln!(OpenOptions::new().create(true).append(true).open(&path).unwrap(), "{row}").unwrap();
        };
        let text = |word: &str, n: usize| (0..n).map(|i| format!("{word}{i} ")).collect::<String>().chars().take(n).collect::<String>().trim().to_string();
        let mut say = |room: &str, id: &str, text: &str| p.prepare_in("post", &[text.to_string()], None, (room, false), id, None).map_err(|e| e.text);
        let [one, two, three] = ["rake", "hoe", "seed"].map(|w| text(w, 790));
        let sum = one.chars().count() + two.chars().count();

        say("cut", "aa00000000a1", &one).expect("the first piece is under the limit");
        sent("cut", "aa00000000a1", &one, 0.0);
        let asked = say("cut", "aa00000000a2", &two).unwrap_err();
        assert!(asked.contains(&format!("This and your row aa00000000a1 are one text of {sum} characters")), "{asked}");
        assert!(asked.starts_with("TOO LONG, send 3 lines: what; sha; ask of whom.") && asked.contains("retry unchanged or wait 3 seconds"), "{asked}");
        let asked = say("cut", "aa00000000a3", &three).expect_err("the next piece of the same script does not answer the ask");
        assert!(asked.contains("aa00000000a1"), "{asked}");
        // The seat reads the ask and answers with a different text still over 1,500: asked a second time, then the next send goes,
        // and what follows is a text of its own.
        let folder = store.state_family_dir("row-ask").join(crate::store::seat_key("a"));
        let age_mark = || {
            let mark = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "asked")).unwrap();
            std::fs::File::options().write(true).open(&mark).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(6)).unwrap();
        };
        age_mark();
        let whole = format!("{one} {two} {three}");
        let second = say("cut", "aa00000000a4", &whole).expect_err("a rewritten answer still over 1500 is asked a second time");
        assert!(second.starts_with("STILL TOO LONG:") && second.contains("aa00000000a1"), "{second}");
        age_mark();
        let third = format!("{whole} again");
        say("cut", "aa00000000a4", &third).expect("at most two asks, then it goes");
        sent("cut", "aa00000000a4", &third, 0.0);
        say("cut", "aa00000000a5", "one short word after it").expect("a row after the answer is not added to it");

        sent("apart", "aa00000000b1", &one, 61.0);
        say("apart", "aa00000000b2", &two).expect("two rows a minute apart are two texts");
        sent("short", "aa00000000b3", "the first thing is done", 2.0);
        say("short", "aa00000000b4", "the second thing waits for a box").expect("two short rows are under the limit together");
        sent("owned", "aa00000000b5", &format!("@owner-one {one}"), 1.0);
        say("owned", "aa00000000b6", &two).expect("a row to the owner is not counted");

        // Said again in pieces, or as a whole after pieces.
        let (half, rest) = (text("bean", 600), text("clay", 600));
        sent("again", "aa00000000c1", &format!("{half} {rest}"), 300.0);
        say("again", "aa00000000c2", &half).expect("half of it is not nearly all of it");
        sent("again", "aa00000000c2", &half, 1.0);
        let asked = say("again", "aa00000000c3", &rest).unwrap_err();
        assert!(asked.contains("your row aa00000000c1") && asked.contains("say only what is new"), "{asked}");
        sent("joined", "aa00000000d1", &half, 301.0);
        sent("joined", "aa00000000d2", &rest, 300.0);
        let asked = say("joined", "aa00000000d3", &format!("{half} {rest}")).unwrap_err();
        assert!(asked.contains("says nearly the same"), "{asked}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: chat.row_ask must never hold back rows addressed to the owner (in a room, via --reply-to, or DM)
    /// or rows from service senders declared in chat.wait.service_senders
    #[test]
    fn row_ask_never_holds_back_rows_to_owner_or_configured_service_senders() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-rowask-own-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        std::fs::write(dir.join("chat").join(".roster.json"), json!({"a": {}, "peer": {}}).to_string()).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({
                "chat.owner_names": ["owner-one"],
                "chat.row_ask": ["*=200/600"],
            })
            .to_string(),
        )
        .unwrap();
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, me());
        let long = "status ".repeat(50);

        // 1. Room post addressing @owner-one must never be asked.
        let at_owner = format!("@owner-one {long}");
        p.prepare_in("post", &[at_owner], None, ("ops", false), "aa00000000d1", None)
            .expect("room post addressing @owner-one must not be held back by chat.row_ask");

        // 2. Room --reply-to an owner row (even without retyping @owner-one) must never be asked.
        let ops_path = store.room_path("ops");
        std::fs::create_dir_all(ops_path.parent().unwrap()).unwrap();
        let owner_row = json!({"id": "000000000001", "from": "owner-one", "ts": crate::readop::epoch_ts(epoch_now() as i64 - 10), "text": "status?"});
        writeln!(OpenOptions::new().create(true).append(true).open(&ops_path).unwrap(), "{owner_row}").unwrap();
        p.prepare_in("post", &["--reply-to".into(), "000000000001".into(), long.clone()], None, ("ops", false), "aa00000000d2", None)
            .expect("reply-to an owner row must not be held back by chat.row_ask");

        // 3. Owner DM (once owner lane is open) must never be asked.
        let own_dm = store.room_path(&dm_room("a"));
        let open_row = json!({"id": "000000000002", "from": "owner-one", "dm": "a", "ts": crate::readop::epoch_ts(epoch_now() as i64 - 5), "text": "ping"});
        writeln!(OpenOptions::new().create(true).append(true).open(&own_dm).unwrap(), "{open_row}").unwrap();
        p.prepare_in("dm", &["owner-one".into(), long.clone()], None, ("ops", false), "aa00000000d3", None)
            .expect("DM reply to owner must not be held back by chat.row_ask");

        // 4. Built-in service sender must never be asked.
        let svc_caller = Caller { name: "voice-front".into(), ..me() };
        let mut svc = Poster::new(&store, &settings, &wake, svc_caller);
        svc.prepare_in("post", std::slice::from_ref(&long), None, ("ops", false), "aa00000000d4", None)
            .expect("service sender in chat.wait.service_senders must not be held back by chat.row_ask");

        // 5. Control: normal seat's overlong non-owner row is still asked once.
        let asked = p.prepare_in("post", &[long], None, ("ops", false), "aa00000000d5", None).unwrap_err();
        assert!(asked.text.contains("max 200 a minute"), "{}", asked.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_to_the_voice_is_not_told_as_one_to_nobody() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-voice-named-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        crate::testkit::write_roster(&store, serde_json::json!({"xray": {}}));
        let p = Poster::new(&store, &settings, &wake, Caller { name: "xray".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let row = |name: &str| json!({"from": "xray", "reply_to": "aa0000000001", "text": format!("@{name} it is on"), "addressees": [{"raw": name, "membership": "ABSENT"}]}).as_object().unwrap().clone();
        assert!(p.ghost_mention_notes(&row("voice-front")).is_empty(), "{:?}", p.ghost_mention_notes(&row("voice-front")));
        assert!(p.ghost_mention_notes(&row("voice-frond"))[0].contains("names no registered seat"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row the seat posted in this post's room inside chat.recipient_posted_fresh_s refuses a stale DOWN verdict for
    /// the wake note exactly as it does for the RECIPIENT DOWN line: one claim, both lines.
    #[test]
    fn a_row_posted_in_the_room_refuses_a_stale_down_for_the_wake_note_too() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-posted-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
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

    /// The one-shot reachability tooth.
    #[test]
    fn a_one_shot_seat_mid_turn_is_reachable_and_only_a_quiet_one_reads_no_live_beacon() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-midturn-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let window = crate::doorbell::BUSY_HOOK_S;
        assert!(window > 60.0, "live-turn window: {window}");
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
            let d = store.fleet_global().join(".state").join("reflex-state").join(format!("s-{seat}"));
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
        assert_eq!(p.wake_notes(&row("busy"), None), vec!["fleet chat: busy: held until its next step"], "a mid-turn addressee reports held until its next step");
        // (2) No waiter and nothing inside the window: its last call and turn end are older than the window, no fresh beat.
        counters("quiet", json!({"call-at": now - window - 900.0, "turn-ended-at": now - window - 800.0}));
        beat("quiet", now - window - 700.0);
        let quiet = p.wake_notes(&row("quiet"), None);
        assert_eq!(quiet.len(), 1, "{quiet:?}");
        assert!(quiet[0].contains("quiet has no live beacon") && quiet[0].contains("nobody there"), "{quiet:?}");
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
        assert_eq!(p.wake_notes(&row("quiet"), None), vec!["fleet chat: quiet: delivered"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_reads_cli_flags_and_keeps_a_body_flag_as_text() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-parse-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        std::fs::create_dir_all(store.room_path("hall")).unwrap();
        let mut p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = p.parse("post", &w(&["--room", "ops", "use", "--room", "x", "here"]), None).unwrap();
        assert_eq!((got.room.as_deref(), got.text.as_str()), (Some("ops"), "use --room x here"));
        let got = p.parse("post", &w(&["hello", "--dm", "bob"]), None).unwrap();
        assert_eq!((got.dm.as_deref(), got.text.as_str()), (Some("bob"), "hello"));
        let got = p.parse("reply", &w(&["3", "--room", "ops", "on it"]), None).unwrap();
        assert_eq!((got.reference.as_deref(), got.text.as_str()), (Some("3"), "on it"));
        assert!(p.parse("post", &w(&["--measured", "--inferred", "x"]), None).unwrap_err().text.contains("ONE basis"));
        assert!(p.parse("post", &w(&["--subject", "x"]), None).unwrap_err().text.contains("no subject field"));
        let got = p.parse("post", &w(&["--room", "ops", "--stdin"]), Some("the pipe")).unwrap();
        assert_eq!((got.room.as_deref(), got.text.as_str(), got.stdin), (Some("ops"), "the pipe", true));
        let got = p.parse("post", &w(&["--", "--stdin", "hi"]), None).unwrap();
        assert_eq!((got.text.as_str(), got.stdin), ("--stdin hi", false));
        // Both present refuses, unless the positional named the room: a real message beside the pipe is not dropped.
        let two = w(&["real message", "--stdin"]);
        let said = p.parse("post", &two, Some("the pipe")).unwrap_err().text;
        assert!(said.contains("ONE body"), "{two:?}: {said}");
        assert!(p.parse("post", &w(&["ops"]), Some("the pipe")).unwrap_err().text.contains("ONE body"));
        let got = p.parse("post", &w(&["hall", "--stdin"]), Some("the pipe")).unwrap();
        assert_eq!((got.room.as_deref(), got.text.as_str(), got.stdin), (Some("hall"), "the pipe", true));
        let got = p.parse("post", &w(&["hall", "--", "literal words"]), None).unwrap();
        assert_eq!((got.room.as_deref(), got.text.as_str()), (Some("hall"), "literal words"));
        let got = p.parse("post", &w(&["hall", "the whole text"]), None).unwrap();
        assert_eq!((got.room.as_deref(), got.text.as_str()), (Some("hall"), "the whole text"));
        let loose = w(&["hall", "loose", "words"]);
        let said = p.parse("post", &loose, None).unwrap_err().text;
        assert!(said.contains("LEADING positional word"), "{loose:?}: {said}");
        let twice = w(&["--room", "hall", "hall"]);
        let said = p.parse("post", &twice, None).unwrap_err().text;
        assert!(said.contains("LEADING positional word"), "{twice:?}: {said}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_whole_text_of_dash_asks_for_stdin_and_is_refused_when_nothing_is_there() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-dash-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: String::new(), principal_id: None, project_id: None });
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for verb in ["post", "dm", "reply"] {
            let args = if verb == "dm" { w(&["bob", "-"]) } else if verb == "reply" { w(&["1", "-"]) } else { w(&["-"]) };
            let err = p.parse(verb, &args, None).unwrap_err();
            assert_eq!(err.rc, 2, "{verb}: the dash with nothing on stdin is refused, exit 2");
            assert!(err.text.contains("standard input"), "{verb}: the refusal names the form: {}", err.text);
        }
        let got = p.parse("post", &w(&["-", "-"]), None).unwrap();
        assert_eq!(got.text, "- -", "a dash inside a longer text is that text");
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: lost-data: a signed order could lose its only wake or be acknowledged without a durable journal frame.
    #[test]
    fn critical_ack_retries_signed_rows_before_and_after_key_custody() {
        for (keyed, relay) in [(false, true), (true, true), (false, false), (true, false)] {
            let dir = std::env::temp_dir().join(format!("fleetd-chat-journal-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
            let (store, settings, wake) = poster(&dir);
            store.ensure_dirs().unwrap();
            fs::create_dir_all(dir.join(".state")).unwrap();
            crate::testkit::write_roster(&store, json!({"seat-c": {}, "a": {}}));
            fs::write(dir.join(".state/owner-words.jsonl"), format!("{}\n",
                json!({"id":"aaaa1111-0000-4000-8000-000000000001", "seat":"a", "session":"s-1", "text":"keep the ledger whole"}))).unwrap();
            let seed = [0x42u8; 32];
            let pk = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
            let mut p = Poster::new(&store, &settings, &wake, Caller { name: "a".into(), public_key_hex: pk, principal_id: None, project_id: None });
            let args = if relay {
                vec!["seat-c".into(), "please do it".into(), "--relay-owner".into(), "aaaa1111".into()]
            } else {
                vec!["seat-c".into(), "[P0] [ACT] Please check the water level".into()]
            };
            let ready = if keyed {
                p.prepare_keyed("dm", &args, None, ("ops", false), "send-once", None)
            } else {
                p.prepare_in("dm", &args, None, ("ops", false), "aa0000000014", None)
            }.unwrap();
            let row = &ready["row"];
            let room = ready["room"].as_str().unwrap();
            let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(row).unwrap()));
            let send = || p.commit(row, room, Some(&sig), false);
            let log = store.journal_dir().join(format!("chat-{}.log", crate::store::today_utc_date()));
            fs::create_dir_all(&log).unwrap();
            let before = wake.token();
            assert!(p.commit(row, room, Some("bad"), false).is_err());
            assert_eq!(wake.token(), before, "pre-write refusal must not wake");
            assert!(send().is_err());
            assert_eq!(wake.token(), before + 1, "signed row stands despite journal refusal");
            assert!(wake.since(before).unwrap().contains(room));
            let acts = dir.join(".state/owner-words.directives.jsonl");
            assert!(!acts.exists(), "a refused ACK must not issue an order");
            assert!(send().is_err());
            fs::remove_dir(&log).unwrap();
            assert!(!send().unwrap().2);
            assert_eq!(wake.token(), before + 1, "replay does not wake twice");
            if relay {
                assert_eq!(fs::read_to_string(acts).unwrap().lines().count(), 1, "one committed relay");
            } else {
                assert!(!acts.exists(), "priority gives no owner authority");
            }
            assert_eq!(fs::read_to_string(store.room_path(room)).unwrap().lines().count(), 1);
            assert!(fs::metadata(&log).unwrap().len() > 0);
            fs::remove_file(&log).unwrap();
            fs::create_dir(&log).unwrap();
            assert!(send().is_err());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_post_with_relay_owner_records_one_relay_and_refuses_the_ungranted_ones() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-relay-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join("chat").join(".roster.json"), json!({"seat-b": {}, "seat-c": {}, "a": {}}).to_string()).unwrap();
        let record = dir.join(".state").join("owner-words.jsonl");
        std::fs::write(
            &record,
            format!(
                "{}\n{}\n",
                json!({"id": "aaaa1111-0000-4000-8000-000000000001", "seat": "a", "session": "s-1", "text": "keep the heron ledger whole"}),
                json!({"id": "aaaa2222-0000-4000-8000-000000000002", "seat": "seat-b", "session": "s-2", "text": "ship it"})
            ),
        )
        .unwrap();
        let acts = dir.join(".state").join("owner-words.directives.jsonl");
        let lines = || std::fs::read_to_string(&acts).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str::<Value>(l).unwrap()).collect::<Vec<_>>();
        let (store, settings, wake) = poster(&dir);
        let seed = [0x42u8; 32];
        let pk = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        let caller = |name: &str, pk: String| Caller { name: name.into(), public_key_hex: pk, principal_id: None, project_id: None };
        let mut p = Poster::new(&store, &settings, &wake, caller("a", pk));

        // Refusals at prepare: unknown id, no recipient, not the row's seat owner.
        let mut err = |args: &[&str]| p.prepare_in("dm", &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), None, ("ops", false), "aa0000000011", None).unwrap_err().text;
        let unknown = err(&["seat-c", "hello", "--relay-owner", "dddd9999"]);
        assert!(unknown.contains("--relay-owner refused") && unknown.contains("0 rows of the record"), "{unknown}");
        let unaddressed = p.prepare_in("post", &["hello".to_string(), "--relay-owner".to_string(), "aaaa1111".to_string()], None, ("ops", false), "aa0000000012", None).unwrap_err().text;
        assert!(unaddressed.contains("requires a --dm recipient or explicit @seat addressee"), "{unaddressed}");
        let not_owner = p.prepare_in("dm", &["seat-c".to_string(), "hello".to_string(), "--relay-owner".to_string(), "aaaa2222".to_string()], None, ("ops", false), "aa0000000013", None).unwrap_err().text;
        assert!(not_owner.contains("is not authorized to relay owner record"), "{not_owner}");
        assert!(lines().is_empty(), "nothing recorded by a refused prepare");

        // A DM with a valid prefix resolves to the full id in the row, commits, and records exactly one relay.
        let ready = p.prepare_in("dm", &["seat-c".to_string(), "please do it".to_string(), "--relay-owner".to_string(), "aaaa1111".to_string()], None, ("ops", false), "aa0000000014", None).expect("prepare accepts the relay");
        let mut row = ready["row"].as_object().unwrap().clone();
        assert_eq!(row["relay_owner"], json!("aaaa1111-0000-4000-8000-000000000001"));
        assert_eq!(row["dm"], json!("seat-c"));
        let room = ready["room"].as_str().unwrap().to_string();
        let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&Value::Object(row.clone())).unwrap()));
        let (stored, target, wrote) = p.commit(&Value::Object(row.clone()), &room, Some(&sig), false).map_err(|r| r.text).expect("the post commits");
        assert!(wrote, "{stored:?} {target}");
        let recorded = lines();
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        assert_eq!(recorded[0]["act"], json!("relay"));
        assert_eq!(recorded[0]["source_id"], json!("aaaa1111-0000-4000-8000-000000000001"));
        assert_eq!(recorded[0]["recipient"], json!("seat-c"));
        assert_eq!(recorded[0]["by"], json!("a"));
        assert_eq!(recorded[0]["relay_row_id"], json!("aa0000000014"));
        assert_eq!(recorded[0]["id"], json!(crate::ownerrelay::relay_id("aaaa1111-0000-4000-8000-000000000001", "seat-c")));

        // A commit that skipped prepare with an unresolved prefix is refused by check_row.
        row.insert("relay_owner".into(), json!("aaaa2222"));
        row.insert("id".into(), json!("aa0000000015"));
        let sig2 = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&Value::Object(row.clone())).unwrap()));
        let refused = p.commit(&Value::Object(row), &room, Some(&sig2), false).unwrap_err().text;
        assert!(refused.contains("relay_owner refused") && refused.contains("not authorized"), "{refused}");
        let _ = ready;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn touch_seen_refuses_symlink_target_wave6() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-touch-seen-w6-{}",
            crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())
        ));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        let (store, settings, wake) = poster(&dir);
        let caller = Caller {
            name: "alpha".into(),
            public_key_hex: String::new(),
            principal_id: None,
            project_id: None,
        };
        let p = Poster::new(&store, &settings, &wake, caller);
        let outside = dir.join("outside-target");
        let seen_path = store.state_path("seen", &format!(".seen.{}", crate::store::seat_key("alpha")));
        if let Some(parent) = seen_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::os::unix::fs::symlink(&outside, &seen_path).unwrap();
        p.touch_seen("alpha");
        assert!(
            !outside.exists(),
            "touch_seen must refuse a symlink rather than creating/touching its target"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dm_to_a_helpers_printed_label_names_the_way_that_reaches_it() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-chat-helperdm-{}",
            crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())
        ));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        let (store, settings, wake) = poster(&dir);
        let mut p = Poster::new(
            &store,
            &settings,
            &wake,
            Caller { name: "demotd-claude".into(), public_key_hex: String::new(), principal_id: None, project_id: None },
        );
        // The token is the one the read printed: built by the renderer, not typed by hand.
        let row: serde_json::Map<String, Value> = json!({"from": "fleet-demoxc-qwen-2", "helper": "5fc57022ded8abcdef"}).as_object().unwrap().clone();
        let label = crate::render::helper_sender_label(&row).expect("a helper row prints its label");
        assert_eq!(label, "fleet-demoxc-qwen-2/helper/5fc57022ded8");
        let refusal = p
            .prepare_in("dm", &[label.clone(), "the parser edge case is fixed".into()], None, ("ops", false), "aa00000000d1", None)
            .expect_err("a dm to a helper's label is refused");
        let said = refusal.text.clone();
        assert!(
            said.contains("Tell fleet-demoxc-qwen-2, its parent passes it on by SendMessage to 5fc57022ded8."),
            "the refusal must name the way that works, got: {said}"
        );
        assert!(!said.contains("lane slot"), "a helper label is not a lane slot, got: {said}");
        let slot = p
            .prepare_in("dm", &["flash/3".into(), "take lane 3".into()], None, ("ops", false), "aa00000000d2", None)
            .expect_err("a dm to a lane designator is refused");
        assert!(slot.text.contains("names a lane slot"), "got: {}", slot.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_helper_of_a_seat_reaches_a_helper_of_the_same_seat_once_and_stays_with_the_agent_when_it_has_ended() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-helperdm-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
        let (store, settings, wake) = poster(&dir);
        let seat = "demond-claude";
        let (caller_id, to_id) = ("a7c8f414a791", "a9a96f9beb97cbad5");
        let seed = [0x42u8; 32];
        let pk = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        let caller = |name: &str| Caller { name: name.into(), public_key_hex: pk.clone(), principal_id: None, project_id: None };
        let token = |seat: &str, id: &str| format!("{seat}/helper/{id}");

        // The seat itself naming the helper: still refused, naming the way over its parent.
        let mut p = Poster::new(&store, &settings, &wake, caller(seat));
        let refusal = p.prepare_in("dm", &[token(seat, to_id), "the fact".into()], None, ("ops", false), "aa0000002101", None).expect_err("the seat addresses no helper");
        assert!(refusal.text.contains(&format!("its parent passes it on by SendMessage to {to_id}")), "{}", refusal.text);

        // Both forms from a helper of the seat: they pass, stamped helper=caller and helper_to=addressed.
        let mut n = 0;
        for verb in ["dm", "post"] {
            n += 1;
            let mut p = Poster::new(&store, &settings, &wake, caller(seat)).with_helper(Some(caller_id.to_string()));
            let args = match verb {
                "dm" => vec![token(seat, to_id), "the fact".to_string()],
                _ => vec!["--dm".to_string(), token(seat, to_id), "the fact".to_string()],
            };
            let ready = p.prepare_in(verb, &args, None, ("ops", false), &format!("aa00000021{n:02}"), None).unwrap_or_else(|e| panic!("{verb}: {}", e.text));
            let row = ready["row"].as_object().unwrap().clone();
            assert_eq!(row.get("helper"), Some(&json!(caller_id)), "{verb}: the caller keeps its own id");
            assert_eq!(row.get("helper_to"), Some(&json!(to_id)), "{verb}: the row names the helper it is handed to");
            assert_eq!(row.get("dm"), Some(&json!(seat)), "{verb}: the seat is the addressee");
        }

        // A helper of ANOTHER seat naming this helper: still refused with the way over its parent.
        let mut p = Poster::new(&store, &settings, &wake, caller("other-seat")).with_helper(Some(caller_id.to_string()));
        let refusal = p.prepare_in("dm", &[token(seat, to_id), "the fact".into()], None, ("ops", false), "aa0000002103", None).expect_err("another seat's helper is refused");
        assert!(refusal.text.contains(&format!("Tell {seat}, its parent passes it on by SendMessage to {to_id}")), "{}", refusal.text);

        // An ended helper (no record, so nothing proves it runs): the row is written to the seat's own lane.
        let mut p = Poster::new(&store, &settings, &wake, caller(seat)).with_helper(Some(caller_id.to_string()));
        p.helper_to = Some(to_id.to_string());
        let ready = p.prepare_in("dm", &[token(seat, to_id), "the fact".into()], None, ("ops", false), "aa0000002104", None).unwrap();
        let row = ready["row"].as_object().unwrap().clone();
        let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&Value::Object(row.clone())).unwrap()));
        let (_stored, target, _wrote) = p.commit(&Value::Object(row.clone()), ready["room"].as_str().unwrap(), Some(&sig), false).unwrap();
        let lane = store.room_path(&crate::store::dm_room(seat));
        let lines: Vec<Value> = std::fs::read_to_string(&lane).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let stored = lines.iter().find(|r| r.get("id") == row.get("id")).expect("the row is in the seat's lane");
        assert_eq!(stored.get("helper_to"), Some(&json!(to_id)));
        assert_eq!(stored.get("dm"), Some(&json!(seat)));
        assert_eq!(target, crate::store::dm_room(seat), "an ended helper's row stays with the agent");
        assert_eq!(
            stored.get("text"),
            Some(&json!(format!("@{seat}/helper/{to_id} the fact"))),
            "the row carries the address once"
        );
        // The helper that typed the address into its words too: the text stays as it wrote it, so the row reads
        // "@@demond-claude/helper/…" to nobody.
        let mut p = Poster::new(&store, &settings, &wake, caller(seat)).with_helper(Some(caller_id.to_string()));
        let typed = format!("@{seat}/helper/{to_id} the second fact");
        let ready = p
            .prepare_in("dm", &[token(seat, to_id), typed.clone()], None, ("ops", false), "aa0000002105", None)
            .expect("a helper naming a helper of its own seat passes");
        assert_eq!(ready["row"].get("text"), Some(&json!(typed)), "a second @ is never added");

        let short = crate::render::helper_short_id(seat, to_id);
        assert!(short.len() < to_id.len());
        for runs in [true, false] {
            let dir = dir.join(format!("runs-{runs}"));
            std::fs::create_dir_all(dir.join("chat").join("dm")).unwrap();
            let (store, settings, wake) = poster(&dir);
            crate::testkit::write_roster(&store, json!({"demond-claude": {}}));
            let project = dir.join("home").join("projects").join("p");
            let helpers = project.join("s1").join("subagents");
            std::fs::create_dir_all(&helpers).unwrap();
            std::fs::create_dir_all(dir.join("seats")).unwrap();
            std::fs::write(dir.join("seats").join(format!("{seat}.json")), json!({"session": "s1", "config_home": dir.join("home")}).to_string()).unwrap();
            std::fs::write(project.join("s1.jsonl"), "{}\n").unwrap();
            let stamp = now_ts();
            let mut said = format!("{}\n", json!({"type": "user", "timestamp": stamp, "message": {"role": "user", "content": "go"}}));
            let (stop, block) = if runs {
                ("tool_use", json!({"type": "tool_use", "id": "t1", "name": "Read", "input": {}}))
            } else {
                ("end_turn", json!({"type": "text", "text": "done"}))
            };
            said.push_str(&format!("{}\n", json!({"type": "assistant", "timestamp": stamp, "message": {"role": "assistant", "stop_reason": stop, "content": [block]}})));
            std::fs::write(helpers.join(format!("agent-{to_id}.jsonl")), said).unwrap();
            std::fs::write(helpers.join(format!("agent-{to_id}.meta.json")), "{}").unwrap();

            let mut p = Poster::new(&store, &settings, &wake, caller(seat)).with_helper(Some(caller_id.to_string()));
            let ready = p.prepare_in("dm", &[token(seat, &short), format!("@{seat} [ACT] the fact")], None, ("ops", false), "aa0000002106", None).unwrap();
            let row = ready["row"].clone();
            let sig = crypto::hex_encode(&crypto::ed25519_sign(&seed, &canonical_row_bytes(&row).unwrap()));
            let req = crate::wait::WaitRequest {
                seat: seat.into(), session: None, primary: "ops".into(), ambient: false, follow: false,
                kind: Some("once".into()), token: None, release: None, hold_ms: 1500, pid: None, start: None, rings_max: 8,
            };
            let (stored, target, wrote, heard) = std::thread::scope(|s| {
                let waiter = s.spawn(|| wake.wait(&store, &req, std::time::Instant::now() + std::time::Duration::from_secs(30), None));
                crate::testwait::until("the wait parks", || wake.parked(seat));
                let (stored, target, wrote) = p.commit(&row, ready["room"].as_str().unwrap(), Some(&sig), false).unwrap();
                (stored, target, wrote, waiter.join().unwrap().unwrap_or_else(|r| panic!("{:?} {:?}", r.reason, r.detail)))
            });
            assert_eq!(target, crate::store::dm_room(seat), "the row stays readable in the parent's lane");
            assert_eq!(heard.ring.is_none(), runs, "runs={runs}: the parent's wait: {heard:?}");
            let owed = crate::pending::Pending { store: &store, settings: &settings }.owed_counts(&[seat.to_string()]);
            assert_eq!(owed.get(seat), Some(&Some(i64::from(!runs))), "runs={runs}: what the parent owes");

            let ask = crate::boundary::Ask { seat, session: Some("s1"), primary: "ops", sidechain: true, helper_to: Some(to_id) , owner_opened: false};
            let told = crate::boundary::pass_on(&store, None, None, &ask, false, None).outcome;
            assert!(matches!(&told, crate::boundary::Outcome::Said(l) if l.contains("reaches you")), "runs={runs}: {told:?}");
            assert_eq!(crate::boundary::pass_on(&store, None, None, &ask, false, None).outcome, crate::boundary::Outcome::Quiet, "told once");

            let (lines, notes) = p.echo(&stored, &target, false, None, wrote);
            let answer = [lines, notes].concat().join("\n");
            assert_eq!(answer.contains("stays unread"), runs, "the sender is told what a neighbour that ends first leaves: {answer}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: revert: without this the tag door's task seals prove nothing — a claim could seal against a board that never read it, or stay speech while its task stands; rows then go out with a form no record agreed to.
    #[test]
    fn a_task_tag_seals_when_the_board_is_bound_and_stays_speech_when_it_is_not() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-task-tag-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        let (store, settings, wake) = poster(&dir);
        let claim = r#"<claim about="task/42" state="taken"/>"#;
        let closed_fact = r#"<fact kind="task-closed" about="task/42"/>"#;
        let open_fact = r#"<fact kind="task-closed" about="task/7"/>"#;
        let absent_claim = r#"<claim about="task/99" state="taken"/>"#;

        // Nothing binds the board: both answer UNKNOWN and the row goes out as speech with the note.
        let unbound = Poster::new(&store, &settings, &wake, me());
        let (field, note) = crate::tags::door(claim, "a", None, &unbound);
        assert!(field.is_none(), "an unbound board seals nothing");
        assert!(note.as_deref().is_some_and(|n| n.contains(crate::tags::NO_TASK_BOARD)), "{note:?}");
        let (field, note) = crate::tags::door(closed_fact, "a", None, &unbound);
        assert!(field.is_none() && note.as_deref().is_some_and(|n| n.contains(crate::tags::NO_TASK_BOARD)), "{note:?}");

        // The board is bound: task/42 stands and is closed, task/7 stands and is open, task/99 is not on the board.
        let read = |id: &str| match id {
            "task/42" => Some(json!({"id": "task/42", "state": "done"})),
            "task/7" => Some(json!({"id": "task/7", "state": "open"})),
            _ => None,
        };
        let bound = Poster::new(&store, &settings, &wake, me()).with_rows(Some(&read));
        let (field, note) = crate::tags::door(claim, "a", None, &bound);
        assert!(field.is_some() && note.is_none(), "a claim whose task stands seals: {note:?}");
        let (field, note) = crate::tags::door(closed_fact, "a", None, &bound);
        assert!(field.is_some() && note.is_none(), "a task-closed fact whose row is closed seals: {note:?}");
        let (field, note) = crate::tags::door(open_fact, "a", None, &bound);
        assert!(field.is_none() && note.as_deref().is_some_and(|n| n.contains("not closed")), "{note:?}");
        let (field, note) = crate::tags::door(absent_claim, "a", None, &bound);
        assert!(field.is_none() && note.as_deref().is_some_and(|n| n.contains("no task/99")), "{note:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: pre-send owner hand-back check must refuse third-person hand-backs without ASKED: across post/dm/meld while allowing ASKED:, quoted lines, and peer phrasing
    #[test]
    fn owner_handback_guard_refuses_without_asked_and_allows_asked_and_peer_phrasing() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-handback-{}", crypto::hex_encode(&crypto::random_bytes::<6>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        let (store, _, wake) = poster(&dir);
        std::fs::write(dir.join("settings.json"), json!({"chat.owner_names": ["owner-one"]}).to_string()).unwrap();
        let settings = Settings::new(&dir);
        let mut p = Poster::new(&store, &settings, &wake, me());
        let err = p.prepare_in("post", &["He is in your pane now, so ask him there".into()], None, ("ops", false), "aa0000003101", None)
            .expect_err("third-person pane hand-back without ASKED: must be refused");
        assert!(err.text.contains("ASKED:") && err.text.contains("YOYE"), "{}", err.text);
        let err = p.prepare_in("dm", &["b".into(), "Ask owner-one before merging".into()], None, ("ops", false), "aa0000003102", None)
            .expect_err("DM naming configured owner hand-back must be refused");
        assert!(err.text.contains("ASKED:"), "{}", err.text);
        let err = p.seal("meld-r", "He is in your pane now, so ask him there", None, None)
            .expect_err("meld hand-back without ASKED: must be refused");
        assert!(err.text.contains("ASKED:"), "{}", err.text);
        for ok in [
            "He is in your pane now, so ask him there. ASKED: checked owner-words, owner-only.",
            "Your call on whether to land this first.",
            "Shall I rebase onto main?",
            "> He is in your pane now, so ask him there",
            "Do not ask the owner; we already have standing go.",
        ] {
            p.prepare_in("post", &[ok.into()], None, ("ops", false), "aa0000003103", None)
                .unwrap_or_else(|e| panic!("{ok:?} should pass: {}", e.text));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

}
