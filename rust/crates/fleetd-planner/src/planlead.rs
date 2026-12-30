
use crate::rooms::g;
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PASS_ID: &str = "timer:kernel:tick:plan-lead-tick";
pub const PASS_DOC: &str = "the lead's hourly row: up to 5 (free seat, waiting row) pairs, the seats' helper places, each pool's room and pace, and the custody proposals awaiting apply, told per project group — runnext.tick_seat or the plan project's lead for its own group, each other project's lead for its own — at most one such row an hour; a seat is named in a pair only once a place of it has stood empty for 30 minutes beside a ready row, and a lead is also told of an always-on seat that has had free places and no row for an hour; a brief owed is told to who owes it; with none of these it says nothing. Beside it, one row a day to the own lead of a project whose own account is about to lose its week, and one to the plan project's lead when none of it was used";

pub type Pull = Arc<dyn Fn(usize) -> Value + Send + Sync>;
pub type Digest = Arc<dyn Fn() -> Value + Send + Sync>;
pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

pub type Forgotten = Arc<dyn Fn(&str) -> Result<bool, String> + Send + Sync>;
/// Duty 8's held rows the tick matches (the board's own `select` over `capacity.held_statuses`).
pub type Rows = crate::board::TaskReader;
/// The seats' room rows (`reading::shared_read`'s `seats_room`): each fresh free-slots memo's running helpers, free
/// places, cap and duty 2's liveness word — what the seats really run, at `now`.
pub type Seats = Arc<dyn Fn(f64) -> Value + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cited {
    pub at: String,
    pub present: BTreeSet<String>,
}
/// One read of a project's trunk for every path its offered rows cite, or why it did not read. No project named: the
/// plan project's, the measured checkout.
pub type Trunk = Arc<dyn Fn(Option<&str>, &[String]) -> Result<Cited, String> + Send + Sync>;

pub type Carried = Arc<dyn Fn(&str) -> Result<BTreeSet<String>, String> + Send + Sync>;

/// What one seat's carried-row read answered: the rows its living helpers carry, or why the list did not read.
pub enum CarriedRead {
    Rows(BTreeSet<String>),
    Unread(String),
}

pub type CarriedMap = BTreeMap<String, CarriedRead>;

/// The other duties' reads and the delivery the row uses.
#[derive(Clone, Default)]
pub struct Reads {
    pub pull: Option<Pull>,
    pub digest: Option<Digest>,
    pub lead_of: Option<LeadOf>,
    pub tell: Option<crate::agentcost::Tell>,
    pub rows: Option<Rows>,
    pub seats: Option<Seats>,
    /// The measured checkout's trunk, read for the paths offered rows cite; unbound, no row is judged stale.
    pub trunk: Option<Trunk>,
    /// Lane-fill's reading of one seat, and the handoff door: what moves a ready row to a seat with room (crate::rowmove).
    pub fill: Option<fleetd_tasks::resident::lanefill::Read>,
    pub hand: Option<crate::rowmove::Hand>,
    pub makers: Option<crate::board::MakerReader>,
    pub full_rows: Option<crate::board::FullRowReader>,
    pub lands: Option<crate::board::LandsReader>,
    pub carried: Option<Carried>,
    pub forgotten: Option<Forgotten>,
}

/// One seat's room row as `seats_room.seats` carries it (crate::reading `seat_row`): the fresh free-slots memo's own
/// report — its running helpers, the places it has free (cap − running), its cap, and duty 2's liveness word.
#[derive(Clone, Debug, Default)]
pub struct SeatRoom {
    pub name: String,
    pub project: Option<String>,
    /// Free helper places: the seat's own memo's, which the tick bounds as the board does; None when the memo's cap did not
    /// read — an uncapped seat's free places are unread, never a guessed count.
    pub room: Option<i64>,
    pub running: Option<i64>,
    /// How many of `running` only wait for a machine; None where the memo does not say.
    pub parked: Option<i64>,
    /// The seat's effective cap as the memo wrote it (None: uncapped).
    pub cap: Option<i64>,
    /// Duty 2's verdict as `live_of` judged it: Some(true) only for a seat that can take work.
    pub live: Option<bool>,
    /// The seat's family as its memo wrote it (None: unread); tier-fill matches it against the teammate families.
    pub family: Option<String>,
    /// Its role takes no offers (`seats.role_traits` `offers:off`, the one resolver): it is never paired (a lead's own place
    /// count always reads free), and its places still count.
    pub no_offers: bool,
    pub posture: crate::board::LoadPosture,
}

/// `seats_room`'s seats as [`SeatRoom`]s, or why the read did not answer ok. `traits` is [`fleetd_seats::duty::role_trait_rows`].
fn seat_rooms(doc: &Value, traits: &[String]) -> Result<Vec<SeatRoom>, String> {
    use fleetd_infra::role_traits::{Traits, OFFERS};
    if doc["state"] != "ok" {
        return Err(doc["why"].as_str().filter(|w| !w.is_empty())
            .map_or_else(|| "the seat rooms did not read".to_owned(), str::to_owned));
    }
    Ok(doc["seats"].as_array().into_iter().flatten().filter_map(|r| {
        let name = r["name"].as_str()?;
        let t = Traits::new(traits, name, r["role"].as_str());
        Some(SeatRoom {
            name: name.to_owned(),
            project: r["project"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
            room: r["room"].as_i64(),
            running: r["running"].as_i64(),
            parked: r["parked"].as_i64(),
            cap: r["cap"].as_i64(),
            live: r["live"].as_bool(),
            family: r["family"].as_str().filter(|f| !f.is_empty()).map(str::to_owned),
            no_offers: !t.on(OFFERS),
            posture: crate::board::posture_of(&t),
        })
    }).collect())
}

/// One pair the tick names: the free seat, the waiting row, and why this seat.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub seat: String,
    pub project: Option<String>,
    pub id: String,
    pub title: String,
    pub why: String,
    /// The repo paths the row cites ([`cited_paths`]), empty when it cites none.
    pub cites: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LookPair {
    pub seat: String,
    pub project: Option<String>,
    pub id: String,
    pub closer: String,
    pub claimed_seen: String,
    pub command: Option<String>,
    pub event: Option<String>,
    pub proposal: bool,
}

/// What one fire pairs: the (seat, row) picks up to the bound and the overloaded holders the row names for hand-off —
/// each as (the seat's project, the line) so the hand-off lands in that project's own row. The helpers line is per
/// group and computed at compose time over that group's own seats.
#[derive(Default)]
pub struct Match {
    pub pairs: Vec<Pair>,
    pub look_pairs: Vec<LookPair>,
    pub handoffs: Vec<(Option<String>, String)>,
    /// Looks no seat not yet asked has a free place for this pass; which of them the lead hears of is [`Tick`]'s word.
    pub nobody_free: BTreeSet<String>,
}

pub struct Group {
    /// The row's kind: a direct row's delivery key carries it (`look`, `brief`), a group's row is `tick`.
    pub what: &'static str,
    pub project: Option<String>,
    /// When set, deliver this DM directly to this seat (e.g. paired looks to `pair.seat`) instead of a project lead.
    pub direct_seat: Option<String>,
    pub row: String,
    /// The row ids / markers this group names: kept as offered/delivered ONLY once its DM goes out.
    pub ids: Vec<String>,
}

pub(crate) fn owner(row: &Value) -> Option<&str> {
    row.as_object().and_then(|m| {
        let o = fleetd_tasks::record::owner_of(m);
        (!o.is_empty()).then_some(o)
    })
}

/// The status a row is offered by: `record::work_status`, as the board's ready test and the placement door read it.
/// A native record's clock (`active`, `late`) folds to `in_progress` but is no seat at work.
pub(crate) fn work_status(row: &Value) -> Option<&str> {
    row.as_object().and_then(fleetd_tasks::record::work_status)
}

pub(crate) fn row_id(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default().trim()
}

fn row_title(row: &Value, work_default: &str) -> String {
    let prefix = fleetd_infra::intent::prefix(row, work_default);
    let title = row["title"].as_str().unwrap_or_default().chars().take(60).collect::<String>();
    format!("{prefix}{title}")
}

fn num(v: Option<i64>) -> String {
    v.map_or("unread".to_owned(), |n| n.to_string())
}

/// `<root>/.state/planlead.json`: `{"last_sent": <epoch seconds>, "offered": {<row id>: <epoch seconds>}}`, the kept
/// memory of the lead row's last send and of when each row was last offered in a row that went out.
fn last_sent_path(root: &Path) -> PathBuf {
    root.join(".state").join("planlead.json")
}

#[derive(Clone, Debug, Default, PartialEq)]
struct LookTry {
    last_at: f64,
    seats: Vec<String>,
    escalated: bool,
}

#[derive(Clone, Copy, Debug)]
struct OwnTold {
    at: f64,
    left_pct: f64,
    refill_at: f64,
    idle_said: bool,
}

/// What the tick keeps across restarts.
#[derive(Default)]
struct Kept {
    last_sent: Option<f64>,
    /// When each row was last offered in a row that went out: not offered again inside `runnext.pair_repeat_s`.
    offered: BTreeMap<String, f64>,
    starved: BTreeMap<String, f64>,
    /// When each lead's row (by project group) and each `brief:SEAT` row last went out.
    rows_told: BTreeMap<String, f64>,
    /// When a lead was last told of each such seat: not again inside `runnext.starved_again_s`.
    asked: BTreeMap<String, f64>,
    /// The rows this tick moved to a seat with room, and when a lead last heard how many.
    moved: crate::rowmove::Moves,
    moved_told: f64,
    /// Donor rows the last mover look left with their holder because they waited on settle time or a live lane.
    move_waited: Vec<crate::rowmove::Waited>,
    look_tries: BTreeMap<String, LookTry>,
    own: BTreeMap<String, OwnTold>,
    held_lanes: BTreeMap<String, String>,
}

fn read_state(root: &Path) -> Result<Kept, String> {
    let path = last_sent_path(root);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Kept::default()),
        Err(e) => return Err(format!("planlead state unread ({}): {e}", path.display())),
    };
    let doc = fleetd_infra::json::decode::<Value>(&bytes)
        .map_err(|e| format!("planlead state unread ({}): {e}", path.display()))?;
    if !doc.is_object() {
        return Err(format!("planlead state unread ({}): expected JSON object", path.display()));
    }
    let times = |key: &str| -> BTreeMap<String, f64> {
        doc.get(key).and_then(Value::as_object).into_iter().flatten()
            .filter_map(|(id, at)| Some((id.clone(), at.as_f64().filter(|v| v.is_finite())?)))
            .collect()
    };
    let strings = |key: &str| -> BTreeMap<String, String> {
        doc.get(key).and_then(Value::as_object).into_iter().flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect()
    };
    let look_tries = doc.get("look_tries").and_then(Value::as_object).into_iter().flatten()
        .filter_map(|(id, entry)| {
            let last_at = entry.get("last_at").and_then(Value::as_f64).filter(|v| v.is_finite())?;
            let seats = entry.get("seats").and_then(Value::as_array).into_iter().flatten()
                .filter_map(Value::as_str).map(str::to_owned).collect();
            let escalated = entry.get("escalated").and_then(Value::as_bool).unwrap_or(false);
            Some((id.clone(), LookTry { last_at, seats, escalated }))
        })
        .collect();
    Ok(Kept {
        last_sent: doc.get("last_sent").and_then(Value::as_f64).filter(|v| v.is_finite()),
        offered: times("offered"),
        starved: times("starved"),
        rows_told: times("rows_told"),
        asked: times("asked"),
        moved: crate::rowmove::read_moves(&doc),
        moved_told: doc["moved_told"].as_f64().unwrap_or_default(),
        move_waited: crate::rowmove::read_waited(&doc),
        look_tries,
        own: doc["own"].as_object().into_iter().flatten().filter_map(|(pool, t)| {
            let num = |k: &str| t[k].as_f64().filter(|v| v.is_finite());
            Some((pool.clone(), OwnTold { at: num("at")?, left_pct: num("left_pct")?, refill_at: num("refill_at")?,
                                          idle_said: t["idle_said"] == true }))
        }).collect(),
        held_lanes: strings("held_lanes"),
    })
}

fn write_state(root: &Path, kept: &Kept) {
    let path = last_sent_path(root);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let look_tries: Map<String, Value> = kept.look_tries.iter().map(|(id, t)| {
        (id.clone(), json!({"last_at": t.last_at, "seats": t.seats, "escalated": t.escalated}))
    }).collect();
    let own: Map<String, Value> = kept.own.iter().map(|(pool, t)| {
        (pool.clone(), json!({"at": t.at, "left_pct": t.left_pct, "refill_at": t.refill_at, "idle_said": t.idle_said}))
    }).collect();
    let doc = json!({"v": 1, "own": own, "last_sent": kept.last_sent, "offered": kept.offered, "starved": kept.starved, "asked": kept.asked,
                     "rows_told": kept.rows_told, "moved": crate::rowmove::moves_doc(&kept.moved), "moved_told": kept.moved_told,
                     "move_waited": crate::rowmove::waited_doc(&kept.move_waited),
                     "look_tries": look_tries, "held_lanes": kept.held_lanes});
    let _ = fleetd_infra::fs::replace_atomic(&path, doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}

#[allow(clippy::too_many_arguments)] // the seats, the two reads, the settings, the judge, the clock, the recent set, the lineage and the carried read: one argument each
pub fn match_pairs(seats: &[SeatRoom], held: Option<&[Value]>, queued: Option<&[Value]>, s: &Settings, clear: &crate::rowmove::Clear, n: usize, now: f64,
                   recent: &BTreeSet<String>, seat_aliases: &BTreeMap<String, String>, carried: &CarriedMap) -> Match {
    match_pairs_with_looks(seats, held, queued, &[], s, clear, n, now, recent, seat_aliases, carried)
}

#[allow(clippy::too_many_arguments)]
pub fn match_pairs_with_looks(
    seats: &[SeatRoom],
    held: Option<&[Value]>,
    queued: Option<&[Value]>,
    look_owed: &[Value],
    s: &Settings,
    clear: &crate::rowmove::Clear,
    n: usize,
    now: f64,
    recent: &BTreeSet<String>,
    seat_aliases: &BTreeMap<String, String>,
    carried: &CarriedMap,
) -> Match {
    match_pairs_with_looks_and_tries(seats, held, queued, look_owed, s, clear, n, now, recent, recent, &BTreeMap::new(), None, seat_aliases, carried, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookTier {
    FirstRank,
    CommandOnly,
    None,
}

fn is_codex_or_astra(seat: &SeatRoom) -> bool {
    if seat.name.to_ascii_lowercase().contains("astra") {
        return true;
    }
    let Some(fam) = seat.family.as_deref().map(str::trim).filter(|f| !f.is_empty()) else {
        return false;
    };
    let low = fam.to_ascii_lowercase();
    fleetd_infra::seatfamily::same_eyes(fam, "codex")
        || low.contains("codex")
        || low.contains("astra")
        || low == "gpt"
        || low.starts_with("gpt-")
}

fn look_tier(seat: &SeatRoom, tier_words: &[String]) -> LookTier {
    if is_codex_or_astra(seat) {
        return LookTier::None;
    }
    let Some(fam) = seat.family.as_deref().map(str::trim).filter(|f| !f.is_empty()) else {
        return LookTier::None;
    };
    if fam.eq_ignore_ascii_case(fleetd_infra::seatfamily::UNKNOWN_WORD) || fam == "?" {
        return LookTier::None;
    }
    let low = fam.to_ascii_lowercase();
    if low == "qwen" || low.starts_with("qwen") || low == "devin" || low.starts_with("devin") {
        return LookTier::CommandOnly;
    }
    if matches!(
        fleetd_tasks::brief::policy_for_family(Some(fam), tier_words),
        fleetd_tasks::brief::Policy::None | fleetd_tasks::brief::Policy::Say
    ) {
        return LookTier::FirstRank;
    }
    if tier_words.is_empty()
        && (fleetd_infra::seatfamily::same_eyes(fam, "claude")
            || fleetd_infra::seatfamily::same_eyes(fam, "gemini")
            || low.starts_with("opus")
            || low.starts_with("antigravity"))
    {
        return LookTier::FirstRank;
    }
    LookTier::None
}

struct LookInfo {
    claimed_seen: String,
    command: Option<String>,
    qwen_devin_runnable: bool,
}

fn compact_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for word in raw.split_whitespace() {
        let add = usize::from(!out.is_empty()) + word.chars().count();
        if count + add > max_chars {
            if !out.is_empty() {
                out.push('…');
            }
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        count += add;
    }
    out
}

/// Explicit row-stated look reading (`closed.look.look` or `look`), validated through `lookrun::check_at_write`
/// so only checked read-only readings are shown and prose/comments/close reasons are never turned into commands.
/// Returns `(display_text, qwen_devin_runnable_cli)`.
fn explicit_row_look(row: &Value) -> Option<(String, bool)> {
    let raw = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("look"))
        .and_then(Value::as_str)
        .or_else(|| row.get("look").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let must = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("look_must"))
        .and_then(Value::as_str)
        .or_else(|| row.get("look_must").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if fleetd_tasks::resident::lookrun::check_at_write_row(raw, must.unwrap_or("")).is_err() {
        return None;
    }
    let mut parts = raw.split_whitespace();
    let kind = parts.next()?;
    let (base, runnable_cli) = match (kind, parts.next()) {
        ("setting", Some(key)) => (format!("`fleet settings get {key}`"), true),
        ("question", Some(name)) => (format!("`fleet q {name}`"), true),
        _ => (compact_text(raw, 140), false),
    };
    let display = match must {
        Some(m) => format!("{base} (must hold \"{}\")", compact_text(m, 60)),
        None => base,
    };
    Some((display, runnable_cli))
}

fn extract_look_info(row: &Value) -> LookInfo {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let starts_with_ci = |text: &str, prefix: &str| {
        let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
        stripped.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    };
    let seen_at = row.get("closed").and_then(|c| c.get("self_close")).and_then(|sc| sc.get("seen_at")).and_then(Value::as_f64);
    let close_at = row.as_object().map_or(0.0, fleetd_tasks::close_proposal::look_owed_at);
    let comments = row.get("comments").and_then(Value::as_array);
    let seen_comment = comments.and_then(|arr| {
        // Post-close SEEN/EVENT CAME unlocks an event-waiting look: prefer it when newer than close_at.
        arr.iter().rev().find_map(|c| {
            let at = c.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let txt = c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())?;
            (at > close_at && (starts_with_ci(txt, "seen") || starts_with_ci(txt, "event came:"))).then_some(txt)
        })
        .or_else(|| {
            seen_at.and_then(|sat| {
                arr.iter().rev().find_map(|c| {
                    let at = c.get("at").and_then(Value::as_f64)?;
                    let txt = c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())?;
                    ((at - sat).abs() <= 1.0 && !starts_with_ci(txt, "not seen")).then_some(txt)
                })
            })
        })
        .or_else(|| {
            arr.iter().rev().find_map(|c| {
                let txt = c.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty())?;
                (starts_with_ci(txt, "seen") && !starts_with_ci(txt, "not seen")).then_some(txt)
            })
        })
    });
    let close_why = row.get("closed").and_then(|c| c.get("why")).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let raw_seen = seen_comment
        .or(close_why)
        .or_else(|| row.as_object().and_then(fleetd_tasks::close_proposal::look_event))
        .or_else(|| row.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()))
        .unwrap_or("no SEEN recorded on row");
    let claimed_seen = compact_text(raw_seen, 220);

    let (command, runnable_cli) = match explicit_row_look(row) {
        Some((display, runnable)) => (Some(display), runnable),
        None => (None, false),
    };

    let seen_low = raw_seen.to_ascii_lowercase();
    let gui_only = ["chromium", "playwright", "buttons of the page", "in the browser"]
        .iter()
        .any(|w| seen_low.contains(w));
    let qwen_devin_runnable = !gui_only && runnable_cli;
    LookInfo { claimed_seen, command, qwen_devin_runnable }
}

/// Provisional-look settings: `(looks_per_seat, look_repeat_s, look_max_tries)` (`3`, `10800.0`, `2`).
fn look_knobs(_s: &Settings) -> (usize, f64, usize) {
    (3, 10_800.0, 2)
}

fn look_waits(t: &LookTry, seats: &[SeatRoom], clear: Option<&crate::rowmove::Clear>, now: f64, repeat_s: f64, aliases: &BTreeMap<String, String>) -> bool {
    let Some(holder) = t.seats.last() else { return false };
    let recent = now - t.last_at < repeat_s;
    let Some(seat) = seats.iter().find(|seat| fleetd_bones::seat_passes::lifecycle::same_seat(holder, &seat.name, aliases)) else {
        return recent;
    };
    if seat.live == Some(false) || seat.cap.is_some_and(|cap| cap <= 0) {
        return false;
    }
    use fleetd_tasks::resident::offer::SeatHold;
    match clear.and_then(|c| c.seat_hold(&seat.name, now)) {
        Some((SeatHold::Drain | SeatHold::Restart, _)) => true,
        Some((SeatHold::Test | SeatHold::Expert, _)) => false,
        None => recent,
    }
}

#[allow(clippy::too_many_arguments)]
fn match_pairs_with_looks_and_tries(
    seats: &[SeatRoom],
    held: Option<&[Value]>,
    queued: Option<&[Value]>,
    look_owed: &[Value],
    s: &Settings,
    clear: &crate::rowmove::Clear,
    n: usize,
    now: f64,
    recent: &BTreeSet<String>,
    look_recent: &BTreeSet<String>,
    look_tries: &BTreeMap<String, LookTry>,
    register: Option<&BTreeMap<String, crate::capacity::Seat>>,
    seat_aliases: &BTreeMap<String, String>,
    carried: &CarriedMap,
    may_pair: Option<&BTreeSet<String>>,
) -> Match {
    let th = crate::board::thresholds(s);
    let work_default = s.text("tasks.work_default");
    let cite_suffixes: Vec<String> = fleetd_tasks::commitproof::STALE_TARGET_SUFFIXES.iter().map(|w| (*w).to_owned()).collect();
    const STALE_TARGET_MAX_PATHS: usize = 8;
    let cite_max = STALE_TARGET_MAX_PATHS;
    let offerable = |row: &Value| !row_id(row).is_empty()
        && !recent.contains(row_id(row))
        && !row.as_object().is_some_and(|m| no_work_now(m, now))
        && clear.why_not_offer(row, now).is_none();
    let carried_of = |seat: &str| -> Option<&BTreeSet<String>> {
        match carried.get(seat) {
            Some(CarriedRead::Rows(rows)) => Some(rows),
            _ => None,
        }
    };
    // Unread only when the seat's carried read answered Err: an absent seat means the read is unbound (the map is
    // empty), which offers rows as before — never treat "no entry" as "unread" and close the seat off.
    let seat_unread = |seat: &str| carried.get(seat).is_some_and(|r| matches!(r, CarriedRead::Unread(_)));
    let seat_names: BTreeSet<&str> = seats.iter().map(|s| s.name.as_str()).collect();
    let seat_projects: BTreeSet<&str> = seats.iter().filter_map(|s| s.project.as_deref()).collect();
    let mut held_count: BTreeMap<&str, i64> = BTreeMap::new();
    let mut owned_ids = BTreeSet::new();
    let mut waiting = Vec::new();
    for row in held.unwrap_or_default() {
        let Some(who) = owner(row) else { continue };
        *held_count.entry(who).or_default() += 1;
        owned_ids.insert(row_id(row));
        if seat_names.contains(who)
            && offerable(row)
            && !fleetd_tasks::resident::idleassigned::answered(row, &who.to_lowercase(), seat_aliases)
            && !carried_of(who).is_some_and(|rows| rows.contains(row_id(row))) {
            waiting.push(row);
        }
    }
    waiting.sort_by_cached_key(|r| offer_key(r));
    // A pull and the held fold are separate reads. Never re-offer a held id as unclaimed.
    const TASK_STATUSES: &[&str] = &["open"];
    let projects = s.words("runnext.projects");
    let in_scope = |row: &Value| work_status(row).is_some_and(|st| TASK_STATUSES.contains(&st))
        && (projects.is_empty() || row["project"].as_str().is_some_and(|p| projects.iter().any(|w| w == p)));
    let mut offers: Vec<&Value> = queued.unwrap_or_default().iter().filter(|r| {
        owner(r).is_none()
            && r["project"].as_str().is_some_and(|p| seat_projects.contains(p))
            && !owned_ids.contains(row_id(r))
            && in_scope(r)
            && offerable(r)
            && !carried.values().any(|read| match read {
                CarriedRead::Rows(rows) => rows.contains(row_id(r)),
                CarriedRead::Unread(_) => true,
            })
    }).collect();
    offers.sort_by_cached_key(|r| offer_key(r));
    // The board can say both "start" and "hand off". Its headline alone loses the latter.
    const PER_SEAT: usize = 2;
    let mut out = Match::default();
    let mut donors = BTreeMap::new();
    let mut could_start = BTreeSet::new();
    let mut pass: Option<crate::board::StartablePass<'_>> = None;
    let mut spare = BTreeMap::new();
    let mut free = Vec::new();
    for seat in seats {
        let places = if seat.live == Some(true) && !seat.no_offers && !seat_unread(&seat.name)
            && clear.seat_held_why(&seat.name, now).is_none() {
            seat.room.unwrap_or_default().clamp(0, PER_SEAT as i64)
        } else { 0 };
        if places > 0 && may_pair.is_none_or(|due| due.contains(&seat.name)) { free.push(seat); }
        let held_n = held.map(|_| held_count.get(seat.name.as_str()).copied().unwrap_or(0));
        // Raw custody first: the startable rows are some of the held ones, so a seat with no raw excess has none.
        let mut excess = crate::board::handoff_rows(seat.running, seat.room, held_n, None, &th, seat.cap.is_none(), seat.posture);
        let mut could = 0i64;
        if let (true, Some(project)) = (excess > 0, seat.project.as_deref()) {
            let pass = pass.get_or_insert_with(|| {
                let rows = held.unwrap_or_default().iter().filter_map(|row| row.as_object());
                crate::board::StartablePass::new(clear.root(), fleetd_tasks::finished::Finished::of(
                    clear.root(), rows, now, std::time::Duration::from_secs(30), None))
            });
            let project = pass.canonical(project);
            for row in held.unwrap_or_default() {
                let Some(map) = row.as_object().filter(|_| owner(row) == Some(seat.name.as_str())) else { continue };
                if carried_of(&seat.name).is_some_and(|rows| rows.contains(row_id(row))) { continue }
                if pass.may_begin(map, &seat.name, &project, seat.family.as_deref(), s, now) == crate::board::Begin::Free {
                    could_start.insert(row_id(row));
                    could += 1;
                }
            }
            excess = crate::board::handoff_rows(seat.running, seat.room, held_n, Some(could), &th, seat.cap.is_none(), seat.posture);
        }
        if excess > 0 {
            donors.insert(seat.name.as_str(), (seat, places, excess, could));
        } else if let (_, _, Some(room)) = crate::board::load_verdict(seat.running, seat.room, held_n, &th, seat.cap.is_none(), seat.cap, seat.posture) {
            spare.insert(seat.name.as_str(), room);
        }
    }
    // Reserve each donor's own ranked picks before a wider peer gets first choice. Offer no
    // more than the excess, even if several peers have room. Only same-project rows can move.
    let transfers: Vec<_> = waiting.iter().copied().filter(|row| {
        let Some((seat, keep, left, _)) = owner(row).and_then(|who| donors.get_mut(who)) else { return false };
        let Some(project) = seat.project.as_deref() else { return false };
        if crate::rowmove::row_project(row) != Some(project) || !could_start.contains(row_id(row)) { return false; }
        if *keep > 0 { *keep -= 1; return false; }
        if *left == 0 || !in_scope(row) || clear.why_not(row, now, None).is_some() || clear.ran(seats, row_id(row)).is_some() { return false; }
        *left -= 1;
        true
    }).collect();
    // Work moves down the tier list: a free always-on seat is paired before a frontier seat, whatever their rooms.
    let tier = teammate_families();
    let tier_first = |seat: &SeatRoom| always_on(&tier, seat);
    free.sort_by(|a, b| tier_first(b).cmp(&tier_first(a)).then_with(|| b.room.cmp(&a.room)).then_with(|| a.name.cmp(&b.name)));
    let mut left = n;
    let mut used_rows: BTreeSet<String> = BTreeSet::new();
    let mut per_seat: BTreeMap<&str, usize> = BTreeMap::new();
    let mut named = BTreeSet::new();
    let finished = std::cell::OnceCell::new();
    while left > 0 {
        let mut any = false;
        for seat in &free {
            if left == 0 {
                break;
            }
            let got = per_seat.entry(seat.name.as_str()).or_default();
            if *got >= PER_SEAT || *got as i64 >= seat.room.unwrap_or(0).max(0) {
                continue;
            }
            let h = held_count.get(seat.name.as_str()).copied().unwrap_or(0);
            let places = seat.room.unwrap_or_default();
            let fits = |row: &&Value| crate::rowmove::row_project(row) == seat.project.as_deref() && !used_rows.contains(row_id(row));
            let own = waiting.iter().copied().filter(fits).find(|r| {
                owner(r) == Some(seat.name.as_str())
                    && clear
                        .tier_brief_stop_own(
                            r,
                            seat.family.as_deref(),
                            now,
                            finished.get_or_init(|| {
                                fleetd_tasks::finished::Finished::of(
                                    clear.root(),
                                    waiting.iter().filter_map(|row| row.as_object()),
                                    now,
                                    std::time::Duration::from_secs(30),
                                    None,
                                )
                            }),
                        )
                        .is_none()
            });
            let (row, why) = if let Some(row) = own {
                (row, format!("its held row ({h} held, {} running, {places} helpers free)", num(seat.running)))
            } else if let Some(project) = seat.project.as_deref() {
                let room = spare.entry(seat.name.as_str()).or_default();
                if let Some(row) = offers.iter().copied().filter(fits).find(|r| clear.tier_brief_stop_move(r, seat.family.as_deref()).is_none()) {
                    *room -= 1;
                    (row, format!("unclaimed {project} row, ready ({places} helpers free)"))
                } else if *room > 0 {
                    let Some(row) = transfers.iter().copied().filter(fits).find(|r| clear.tier_brief_stop_move(r, seat.family.as_deref()).is_none()) else { continue };
                    let Some(from) = owner(row) else { continue };
                    let (donor, _, _, could) = donors[from];
                    if named.insert(from) {
                        out.handoffs.push((donor.project.clone(), format!("{from} holds {} rows ({} running, {} free, {could} could start now)",
                            held_count[from], num(donor.running), num(donor.room))));
                    }
                    *room -= 1;
                    (row, format!("handoff from {from}; {} has {places} helper {} free", seat.name, if places == 1 { "place" } else { "places" }))
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let id = row_id(row).to_owned();
            used_rows.insert(id.clone());
            let cites = cited_paths(row, &cite_suffixes, cite_max);
            out.pairs.push(Pair { seat: seat.name.clone(), project: seat.project.clone(), id, title: row_title(row, &work_default), why, cites });
            *got += 1;
            left -= 1;
            any = true;
        }
        if !any {
            break;
        }
    }

    let (looks_per_seat, look_repeat_s, look_max_tries) = look_knobs(s);
    if look_owed.is_empty() || looks_per_seat == 0 {
        return out;
    }
    let Ok(paused) = fleetd_tasks::health::paused_projects(clear.root()) else {
        return out;
    };
    let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
    let owners = clear.owner_names();
    let mut seat_fams: BTreeMap<String, String> = seats.iter()
        .filter_map(|seat| Some((seat.name.to_ascii_lowercase(), seat.family.as_deref()?.to_owned())))
        .collect();
    let mut expert_areas: BTreeMap<String, Option<fleetd_seats::realms::Claim>> = BTreeMap::new();
    if let Some(reg) = register {
        for (name, seat) in reg {
            if let Ok(fam) = seat.family.as_deref() {
                seat_fams.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
            }
            if let Some(obj) = seat.record.as_ref().and_then(Value::as_object) {
                if obj.get("role").and_then(Value::as_str).is_some_and(|r| r.eq_ignore_ascii_case("expert")) {
                    let claim = fleetd_seats::keycheck::area_word(obj).map(|a| fleetd_seats::realms::Claim::of(name, a));
                    expert_areas.insert(name.to_ascii_lowercase(), claim);
                }
            }
        }
    }
    let plan_name = s.text("runnext.plan_project");
    let plan_pkey = if plan_name.trim().is_empty() {
        String::new()
    } else {
        fleetd_tasks::health::known(clear.root(), plan_name.trim())
    };
    let mut responders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !plan_pkey.is_empty() {
        let team = fleetd_seats::team::home_policy(clear.root()).ok()
            .and_then(|policy| fleetd_seats::team::team_of(clear.root(), &plan_pkey, &policy).ok().flatten());
        if let Some(team) = team {
            let names = team.members.iter().filter(|m| m["role"] == "reviewer").filter_map(|m| m["seat"].as_str().map(str::to_owned)).collect();
            responders.insert(plan_pkey, names);
        }
    }
    let look_free: Vec<(&SeatRoom, String, LookTier, Option<&Option<fleetd_seats::realms::Claim>>)> = seats.iter().filter_map(|seat| {
        if seat.live != Some(true) || seat_unread(&seat.name) || clear.seat_held_why(&seat.name, now).is_some() {
            return None;
        }
        let proj = seat.project.as_deref()?;
        let pkey = fleetd_tasks::health::known(clear.root(), proj);
        if pkey.is_empty() || paused.contains(&pkey) {
            return None;
        }
        let lt = if !seat.no_offers && seat.room.unwrap_or_default() > 0 { look_tier(seat, &tier_words) } else { LookTier::None };
        let exp = expert_areas.get(&seat.name.to_ascii_lowercase()).filter(|_| seat.room != Some(0) && seat.family.as_deref().is_some_and(|f| !f.trim().is_empty()));
        (lt != LookTier::None || exp.is_some()).then_some((seat, pkey, lt, exp))
    }).collect();
    let mut look_queue: Vec<(&Value, String, bool, bool, f64, LookInfo)> = look_owed
        .iter()
        .filter_map(|r| {
            let id = row_id(r);
            if id.is_empty() || look_recent.contains(id) {
                return None;
            }
            let map = r.as_object()?;
            let is_proposal = !fleetd_tasks::record::closed(map) && map.get("close_proposal").is_some_and(Value::is_object);
            let ready_at = if is_proposal {
                r["close_proposal"]["at"].as_f64().filter(|t| t.is_finite()).unwrap_or(0.0)
            } else {
                if !fleetd_tasks::close_proposal::provisional_look_owed_at(map, now)
                    || !fleetd_tasks::close_proposal::look_event_ready_with_aliases(map, Some(seat_aliases))
                {
                    return None;
                }
                fleetd_tasks::close_proposal::look_ready_at(map)
            };
            if carried.values().any(|read| matches!(read, CarriedRead::Rows(rows) if rows.contains(id))) {
                return None;
            }
            if let Some(t) = look_tries.get(id) {
                if t.escalated || t.seats.len() >= look_max_tries {
                    return None;
                }
                if look_waits(t, seats, Some(clear), now, look_repeat_s, seat_aliases) {
                    return None;
                }
            }
            let proj = crate::rowmove::row_project(r)?;
            let pkey = fleetd_tasks::health::known(clear.root(), proj);
            if pkey.is_empty() || paused.contains(&pkey) {
                return None;
            }
            let restricted = is_proposal || fleetd_tasks::close_proposal::is_restricted_look(map, owners);
            let info = extract_look_info(r);
            Some((r, pkey, restricted, is_proposal, ready_at, info))
        })
        .collect();
    look_queue.sort_by(|a, b| a.4.total_cmp(&b.4).then_with(|| row_id(a.0).cmp(row_id(b.0))));
    let mut used_looks: BTreeSet<String> = BTreeSet::new();
    let mut held_by_seat: BTreeMap<&str, usize> = BTreeMap::new();
    for t in look_tries.values() {
        // An agent's places are the looks it was just asked (or keeps through a hold): an older unanswered one holds none.
        if t.escalated || !look_waits(t, seats, Some(clear), now, look_repeat_s, seat_aliases) {
            continue;
        }
        let Some(holder) = t.seats.last() else { continue };
        for (seat, _, _, _) in &look_free {
            if fleetd_bones::seat_passes::lifecycle::same_seat(holder, &seat.name, seat_aliases) {
                *held_by_seat.entry(seat.name.as_str()).or_default() += 1;
            }
        }
    }
    let mut sent_this_pass: BTreeMap<&str, usize> = BTreeMap::new();
    let area_matches = |exp: Option<&Option<fleetd_seats::realms::Claim>>, row: &Value| -> bool {
        exp.and_then(Option::as_ref).is_some_and(|claim| fleetd_tasks::handoff::lies_in(row, claim))
    };
    let base_eligible = |seat: &SeatRoom, seat_pkey: &str, seat_tier: LookTier, exp: Option<&Option<fleetd_seats::realms::Claim>>, item: &(&Value, String, bool, bool, f64, LookInfo)| -> bool {
        let (r, row_pkey, restricted, is_proposal, _, info) = item;
        if row_pkey != seat_pkey {
            return false;
        }
        let Some(sf) = seat.family.as_deref() else { return false };
        if *is_proposal {
            if exp.is_none() && !matches!(seat_tier, LookTier::FirstRank) {
                return false;
            }
            let proposer = r["close_proposal"]["by"].as_str().unwrap_or("");
            if !proposer.is_empty() {
                if fleetd_bones::seat_passes::lifecycle::same_seat(proposer, &seat.name, seat_aliases) {
                    return false;
                }
                let Some(pf) = seat_fams.get(&proposer.to_ascii_lowercase()) else { return false };
                if fleetd_infra::seatfamily::same_eyes(sf, pf) {
                    return false;
                }
            }
        } else {
            if seat_tier == LookTier::None || (matches!(seat_tier, LookTier::CommandOnly) && (*restricted || !info.qwen_devin_runnable)) {
                return false;
            }
            let look = r.get("closed").and_then(|c| c.get("look"));
            let closer = look
                .and_then(|l| l.get("by"))
                .and_then(Value::as_str)
                .or_else(|| r.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                .unwrap_or("");
            let closer_fam = look.and_then(|l| l.get("family")).and_then(Value::as_str).unwrap_or("");
            if closer_fam.is_empty() || fleetd_infra::seatfamily::same_eyes(sf, closer_fam) {
                return false;
            }
            if !closer.is_empty()
                && fleetd_bones::seat_passes::lifecycle::same_seat(closer, &seat.name, seat_aliases)
            {
                return false;
            }
        }
        if let Some(row_owner) = owner(r) {
            if fleetd_bones::seat_passes::lifecycle::same_seat(row_owner, &seat.name, seat_aliases) {
                return false;
            }
            if let Some(owner_fam) = seat_fams.get(&row_owner.to_ascii_lowercase()) {
                if fleetd_infra::seatfamily::same_eyes(sf, owner_fam) {
                    return false;
                }
            }
        }
        true
    };
    let already_tried = |seat_name: &str, id: &str| -> bool {
        look_tries.get(id).is_some_and(|t| {
            t.seats.iter().any(|prev| fleetd_bones::seat_passes::lifecycle::same_seat(prev, seat_name, seat_aliases))
        })
    };
    loop {
        let mut any = false;
        for (seat, seat_pkey, seat_tier, exp) in &look_free {
            let pass_got = sent_this_pass.get(seat.name.as_str()).copied().unwrap_or(0);
            if pass_got >= looks_per_seat {
                continue;
            }
            let seat_held = held_by_seat.get(seat.name.as_str()).copied().unwrap_or(0);
            let can_take = |item: &&(&Value, String, bool, bool, f64, LookInfo)| -> bool {
                let id = row_id(item.0);
                if used_looks.contains(id) || !base_eligible(seat, seat_pkey, *seat_tier, *exp, item) {
                    return false;
                }
                if item.3 && item.0.as_object().is_some_and(|map| !fleetd_tasks::close_proposal::is_restricted_look(map, owners)) {
                    let first = responders.get(item.1.as_str()).into_iter().flatten().find(|name| {
                        look_free.iter().any(|(other, opkey, otier, oexp)| {
                            fleetd_bones::seat_passes::lifecycle::same_seat(&other.name, name, seat_aliases)
                                && other.family.as_deref().is_some_and(|f| !f.trim().eq_ignore_ascii_case(fleetd_infra::seatfamily::UNKNOWN_WORD) && f.trim() != "?")
                                && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && !already_tried(&other.name, id)
                                && base_eligible(other, opkey, *otier, *oexp, item)
                        })
                    });
                    if let Some(name) = first {
                        return fleetd_bones::seat_passes::lifecycle::same_seat(&seat.name, name, seat_aliases)
                            && seat_held < looks_per_seat && !already_tried(&seat.name, id);
                    }
                }
                if item.3 {
                    let wants_expert = exp.is_none();
                    let wants_area = exp.is_some() && !area_matches(*exp, item.0);
                    if wants_expert || wants_area {
                        let better_peer = look_free.iter().any(|(other, opkey, otier, oexp)| {
                            !fleetd_bones::seat_passes::lifecycle::same_seat(&other.name, &seat.name, seat_aliases)
                                && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                                && !already_tried(&other.name, id)
                                && if wants_expert { oexp.is_some() } else { area_matches(*oexp, item.0) }
                                && base_eligible(other, opkey, *otier, *oexp, item)
                        });
                        if better_peer {
                            return false;
                        }
                    }
                }
                seat_held < looks_per_seat && (!already_tried(&seat.name, id) || !item.2 && !look_free.iter().any(|(other, opkey, otier, oexp)| {
                    !already_tried(&other.name, id)
                        && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                        && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                        && base_eligible(other, opkey, *otier, *oexp, item)
                }))
            };
            let peer_cmd_open = matches!(seat_tier, LookTier::FirstRank)
                && look_free.iter().any(|(other, opkey, otier, _)| {
                    matches!(otier, LookTier::CommandOnly)
                        && opkey == seat_pkey
                        && sent_this_pass.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                        && held_by_seat.get(other.name.as_str()).copied().unwrap_or(0) < looks_per_seat
                });
            let pick = if peer_cmd_open {
                look_queue
                    .iter()
                    .find(|item| (item.2 || !item.5.qwen_devin_runnable) && can_take(item))
                    .or_else(|| look_queue.iter().find(|item| can_take(item)))
            } else {
                look_queue.iter().find(|item| can_take(item))
            };
            let Some((row, _, _, is_proposal, _, info)) = pick else { continue };
            let id = row_id(row).to_owned();
            let (closer, claimed_seen, event) = if *is_proposal {
                let by = row["close_proposal"]["by"].as_str().unwrap_or("another seat").to_owned();
                let seen = row["close_proposal"]["reason"].as_str().map(|r| compact_text(r, 220)).unwrap_or_else(|| info.claimed_seen.clone());
                let why = row["close_proposal"]["wait_reason"].as_str().map(str::to_owned);
                (by, seen, why)
            } else {
                let by = row
                    .get("closed")
                    .and_then(|c| c.get("look"))
                    .and_then(|l| l.get("by"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                    .unwrap_or("another seat")
                    .to_owned();
                let ev = row.as_object().and_then(fleetd_tasks::close_proposal::look_event).map(str::to_owned);
                (by, info.claimed_seen.clone(), ev)
            };
            used_looks.insert(id.clone());
            out.look_pairs.push(LookPair {
                seat: seat.name.clone(),
                project: seat.project.clone(),
                id,
                closer: now_named(seat_aliases, &closer),
                claimed_seen,
                command: info.command.clone(),
                event,
                proposal: *is_proposal,
            });
            *sent_this_pass.entry(seat.name.as_str()).or_default() += 1;
            *held_by_seat.entry(seat.name.as_str()).or_default() += 1;
            any = true;
        }
        if !any {
            break;
        }
    }
    out.nobody_free = look_queue.iter().filter_map(|item| {
        let id = row_id(item.0);
        (!used_looks.contains(id) && (look_tries.contains_key(id) || item.3)).then(|| id.to_owned())
    }).collect();
    out
}

/// A name a row or a look try holds, as its agent is called today (the rename lineage, `record::current_names`).
fn now_named(renamed: &BTreeMap<String, String>, name: &str) -> String {
    renamed.get(&name.to_lowercase()).map_or_else(|| name.to_owned(), Clone::clone)
}

const TEAMMATE_FAMILIES: [&str; 3] = ["savant", "qwen4", "devin"];

fn teammate_families() -> Vec<String> {
    TEAMMATE_FAMILIES.iter().map(|f| (*f).to_owned()).collect()
}

/// Whether the seat is of an always-on family (its memo's family word, else its name).
fn always_on(tier: &[String], seat: &SeatRoom) -> bool {
    let family = seat.family.as_deref().unwrap_or(&seat.name).to_lowercase();
    tier.iter().any(|t| family.contains(t.as_str()))
}

/// Why this seat can neither take work nor answer an ask for it: a wall park, a rest (an answers-only one too),
/// a standing freeze, an archive, a retirement/desired-down flag, or an unreadable record of any of them.
fn held_off(root: &Path, _s: &Settings, register: &BTreeMap<String, crate::capacity::Seat>, seat: &str, now: f64) -> bool {
    match register.get(seat) {
        Some(entry) if entry.gone.is_some() => return true,
        Some(entry) => match entry.record.as_ref().and_then(Value::as_object) {
            Some(obj) if fleetd_seats::wake::rest::down_of(obj).is_some() => return true,
            Some(_) => {}
            None => return true,
        },
        None => {}
    }
    let records = fleetd_seats::walldoor::Records {
        freeze_dir: Some(fleetd_seats::lifecycle::FREEZE_RECORD_DIR),
        ..fleetd_seats::walldoor::Records::global(root)
    };
    if !matches!(
        fleetd_seats::walldoor::wall_state(&records, seat, now),
        Ok(fleetd_seats::walldoor::WallState::Closed | fleetd_seats::walldoor::WallState::Due { .. })
    ) {
        return true;
    }
    !matches!(fleetd_seats::record::archive_live(root, seat), Ok((None, None)))
}

/// Bounds on a seat's free helper places loaded once per idle sweep: the board's published measured ceilings
/// (`seat-facts.json`), any standing pace cuts / pre-wall drains (`autoswitch.json`), and the seats named in
/// `local-engine-meter.json`.
struct PlaceBounds {
    published: BTreeMap<String, (u64, String)>,
    cuts: Result<BTreeMap<String, (u64, f64, &'static str)>, String>,
    meter_path: PathBuf,
    meter_seats: BTreeSet<String>,
    local_declared: Vec<String>,
}

impl PlaceBounds {
    fn load(root: &Path, s: &Settings, now: f64) -> PlaceBounds {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let meter_path = crate::localmeter::meter_path(&home, s);
        let meter_seats: BTreeSet<String> = fleetd_infra::fs::read_no_follow(&meter_path, 1 << 20, false)
            .ok()
            .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok())
            .and_then(|doc| doc.get("engines")?.as_array().cloned())
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("seat").and_then(Value::as_str).map(str::to_owned))
            .collect();
        PlaceBounds {
            published: crate::usagefold::published_ceilings(root, now),
            cuts: crate::autoswitch::lane_cuts_with(root, s, now),
            meter_path,
            meter_seats,
            local_declared: s.words("capacity.local_meter_seats"),
        }
    }
}

/// Clamp `room` by an effective lane ceiling `lanes` with the board's own count ([`crate::ceilings::free_of`]): 0 admits none,
/// an unread `running` proves none under a bound.
fn bound_room(room: i64, lanes: i64, seat: &SeatRoom, parked_x: f64) -> i64 {
    if lanes <= 0 {
        return 0;
    }
    crate::ceilings::free_of(Some(lanes), seat.running, seat.parked, parked_x).map_or(0, |free| room.min(free))
}

/// The seat's free helper places: its memo's, bounded as the board's own count is by its published measured ceiling
/// (`seat-facts.json`; a seat's own word lets the spawn door go past it, and the board still counts no free place), any standing pace cut / pre-wall drain (`autoswitch.json`), and for a seat on a
/// measured local engine no more than the meter's ceiling leaves (none while that meter does not read). A seat whose helpers
/// mostly wait for a machine has none ([`crate::board::finish_first`]).
fn places(root: &Path, s: &Settings, seat: &SeatRoom, bounds: &PlaceBounds, now: f64) -> i64 {
    if crate::board::finish_first(seat.running, seat.parked, s).is_some() {
        return 0;
    }
    let parked_x = crate::ceilings::parked_x(s, Some(&seat.name), seat.family.as_deref());
    let mut room = seat.room.unwrap_or_default().max(0);
    if let Some((lanes, _)) = bounds.published.get(&seat.name) {
        room = bound_room(room, i64::try_from(*lanes).unwrap_or(i64::MAX), seat, parked_x);
    }
    match &bounds.cuts {
        Err(_) => return 0,
        Ok(cuts) => {
            if let Some((lanes, _, _)) = cuts.get(&seat.name) {
                room = bound_room(room, i64::try_from(*lanes).unwrap_or(i64::MAX), seat, parked_x);
            }
        }
    }
    if room == 0 {
        return 0;
    }
    let ceiling = crate::localmeter::read_prev(root, &seat.name);
    let metered = ceiling.is_some()
        || bounds.local_declared.contains(&seat.name)
        || bounds.meter_seats.contains(&seat.name);
    if !metered {
        return room;
    }
    if crate::localmeter::read_meter(&bounds.meter_path, &seat.name, now, s).is_err() {
        return 0;
    }
    ceiling.map_or(room, |(lanes, _)| bound_room(room, lanes, seat, parked_x))
}

/// One always-on seat its project's lead is due to be told of.
struct Starved {
    seat: String,
    project: String,
    places: i64,
    since: f64,
}

pub use fleetd_tasks::commitproof::{cited_paths, strings_of};

/// Which of `paths` a trunk listing (`git ls-tree -r --name-only -z`, NUL or newline separated) holds: a file at that
/// path, or at that path under a directory (a row may cite a path from inside its crate, `fleetd-front/src/x.rs`).
pub fn present_in(listing: &str, paths: &[String]) -> BTreeSet<String> {
    let tails: Vec<(String, &String)> = paths.iter().map(|p| (format!("/{p}"), p)).collect();
    let mut found = BTreeSet::new();
    for name in listing.split(['\0', '\n']).filter(|n| !n.is_empty()) {
        for (tail, path) in &tails {
            if name == path.as_str() || name.ends_with(tail.as_str()) {
                found.insert((*path).clone());
            }
        }
    }
    found
}

/// One trunk read for every cited path: `trunk_ref`'s commit, then its whole tree's file list, through `git` (argv
/// after `git`, -> stdout, or why it failed). A trunk that names no commit or lists no file is an error (UNKNOWN), never
/// a tree where every cited path is absent.
pub fn read_trunk(git: &dyn Fn(&[&str]) -> Result<String, String>, trunk_ref: &str, paths: &[String]) -> Result<Cited, String> {
    let spec = format!("{trunk_ref}^{{commit}}");
    let sha = git(&["rev-parse", "--verify", "--quiet", &spec])?;
    let sha = sha.trim();
    if sha.len() < 12 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{trunk_ref} names no commit"));
    }
    let listing = git(&["ls-tree", "-r", "--name-only", "-z", sha])?;
    if listing.trim_matches(['\0', '\n']).is_empty() {
        return Err(format!("{trunk_ref} at {} lists no file", &sha[..12]));
    }
    let name = trunk_ref.strip_prefix("refs/remotes/").or_else(|| trunk_ref.strip_prefix("refs/heads/")).unwrap_or(trunk_ref);
    Ok(Cited { at: format!("{name} {}", &sha[..12]), present: present_in(&listing, paths) })
}

/// The helpers line one group of seats proves: free places and running helpers across the group's live seats, as
/// their memos prove them — None when no live seat of the group has a proven free place (the row then says the
/// places are unread, the same words an unread memo read gets).
fn helpers_line(group: &[&SeatRoom]) -> Option<String> {
    let live: Vec<&&SeatRoom> = group.iter().filter(|seat| seat.live == Some(true)).collect();
    let free_places: i64 = live.iter().filter_map(|seat| seat.room.filter(|r| *r > 0)).sum();
    let live_free = live.iter().filter(|seat| seat.room.is_some_and(|r| r > 0)).count();
    if live_free == 0 {
        return None;
    }
    let running: i64 = live.iter().filter_map(|seat| seat.running).sum();
    let running_unread = live.iter().filter(|seat| seat.running.is_none()).count();
    Some(format!("{free_places} helper places free on {live_free} {} ({running} running{})",
        if live_free == 1 { "seat" } else { "seats" },
        if running_unread > 0 { format!(", running unread on {running_unread}") } else { String::new() }))
}

pub fn tail(rooms: &Result<Vec<Map<String, Value>>, String>, digest: &Value) -> String {
    let pools = match rooms {
        Err(why) => format!("UNKNOWN ({why})"),
        Ok(rooms) if rooms.is_empty() => "no pool".to_owned(),
        Ok(rooms) => rooms.iter().map(|r| {
            let word = |k: &str| r.get(k).and_then(Value::as_str).filter(|w| !w.is_empty());
            let label = word("name").or_else(|| word("pool_id")).or_else(|| word("family")).unwrap_or("?");
            let left = r.get("left_pct").and_then(Value::as_f64).filter(|_| r.get("quota_known") == Some(&Value::Bool(true)));
            let room = match (left, crate::rooms::floor_of(r)) {
                (Some(l), _) => format!("{}%", g(l)),
                (None, Some((pct, unread))) => format!("at least {pct}% (unread: {unread})"),
                (None, None) => match word("unread_said").map(|u| format!("unread: {u}")).or_else(|| word("why").map(str::to_owned)) {
                    Some(why) => format!("UNKNOWN ({why})"),
                    None => "UNKNOWN".to_owned(),
                },
            };
            let burn = r.get("burn_pct_h").and_then(Value::as_f64);
            format!("{label} room {room}, pace {}", burn.map_or("UNKNOWN".to_owned(), |b| format!("{b:.2}%/h")))
        }).collect::<Vec<_>>().join("; "),
    };
    let tail = if digest["state"] == "OK" {
        let agents: BTreeSet<&str> = digest["items"].as_array().into_iter().flatten()
            .filter(|r| r["state"] == "proposed").filter_map(|r| r["payload"]["seat"].as_str()).collect();
        format!(" Agents with a custody proposal awaiting apply: {}.", agents.len())
    } else {
        String::new()
    };
    format!(" Pool headroom: {pools}.{tail}")
}

pub(crate) type OfferKey = (i64, u64);

const SECS_PER_HOUR: f64 = 3600.0;

pub(crate) fn offer_key(row: &Value) -> OfferKey {
    let rank = row.as_object().map_or(fleetd_infra::intent::PRIORITIES.len() as i64, |m| fleetd_tasks::record::rank_key(m, &[]).0);
    // Seconds since the epoch: a finite, non-negative due orders by value; anything else is no due.
    let due = row["due"].as_f64().filter(|d| d.is_finite() && *d >= 0.0).map_or(u64::MAX, |d| d as u64);
    (rank, due)
}

/// One row whose close proposal waits for an answer.
struct CloseAsk {
    id: String,
    at: Option<f64>,
}

fn close_asks(held: &[Value], root: &Path, seat_aliases: &BTreeMap<String, String>) -> Vec<CloseAsk> {
    let mut proj_cache: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();
    let mut out: Vec<CloseAsk> = held.iter().filter_map(|row| {
        let map = row.as_object()?;
        if fleetd_tasks::record::closed(map) {
            return None;
        }
        let proposal = map.get("close_proposal").filter(|p| p.is_object())?;
        let project = map.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        let prop_proj = proposal.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        if let (Some(rp), Some(pp)) = (project, prop_proj) {
            if rp != pp {
                let rkey = proj_cache
                    .entry(rp.to_owned())
                    .or_insert_with(|| fleetd_tasks::custodyserve::project_key(root, Some(rp)))
                    .clone();
                let pkey = proj_cache
                    .entry(pp.to_owned())
                    .or_insert_with(|| fleetd_tasks::custodyserve::project_key(root, Some(pp)))
                    .clone();
                if rkey.is_none() || rkey != pkey {
                    return None;
                }
            }
        }
        if !fleetd_tasks::close_proposal::proposal_unanswered(map, Some(root), seat_aliases) {
            return None;
        }
        Some(CloseAsk {
            id: row_id(row).to_owned(),
            at: proposal.get("at").and_then(Value::as_f64).filter(|t| t.is_finite()),
        })
    }).collect();
    out.sort_by(|a, b| a.at.unwrap_or_default().total_cmp(&b.at.unwrap_or_default()).then_with(|| a.id.cmp(&b.id)));
    out
}

/// One project group's lines while a fire composes it: its pair lines, its hand-off lines, the row ids its pairs name,
/// and how many of its rows moved to a seat with room since its lead last heard.
#[derive(Default)]
struct GroupLines {
    pairs: Vec<String>,
    hands: Vec<String>,
    idle: Vec<String>,
    briefs: Vec<String>,
    escalated_looks: Vec<String>,
    ids: Vec<String>,
    /// How many of its rows moved to a seat with room since its lead last heard.
    moved: usize,
}

/// How a told group's ids mark a starved seat, apart from row ids.
const STARVED_ID: &str = "starved:";
/// How they mark a row that went out for a lead's group or for one who owes briefs: its clock starts.
const ROW_ID: &str = "row:";
/// How the kept places clock marks a seat that holds a ready row.
const READY: &str = "ready:";
/// How they mark a moved row the group's line counted.
const MOVED_ID: &str = "moved:";
const FINISHED_ROW_MIN: usize = 5;
/// The finished rows that count names, oldest first.
const FINISHED_ROW_NAMES: usize = 10;
fn no_work_now(row: &Map<String, Value>, now: f64) -> bool {
    fleetd_tasks::resident::offer::is_waiting(row, now).is_some() || fleetd_tasks::resident::liveseen::awaits_look(row, now)
}

/// How they mark a row named on the "needs a brief" list.
const BRIEF_ID: &str = "brief:";
const LOOK_SENT_ID: &str = "look_sent:";
/// How they mark a look-owed row escalated once to the project lead after unanswered tries (`look_escalated:<row_id>`).
const LOOK_ESCALATED_ID: &str = "look_escalated:";

/// Loaded seat rooms, seat register, and (when no row moved) open task rows shared between `move_rows` and `compose`.
type MoveReuse = (Vec<SeatRoom>, BTreeMap<String, crate::capacity::Seat>, Option<Vec<Value>>);

pub fn dry_moves(root: &Path, now: f64, fill: fleetd_tasks::resident::lanefill::Read) -> Result<Vec<String>, String> {
    let s = Settings::load(root).map_err(|why| format!("the settings did not read: {why}"))?;
    let facts = crate::usagefold::fresh_seat_facts(root, now);
    if facts.is_empty() {
        return Err("no seat facts inside their own age: nothing to judge".to_owned());
    }
    let free = |f: &Value| (f["lanes_cap"].as_i64().unwrap_or_default() - f["lanes_used"].as_i64().unwrap_or_default()).max(0);
    let mut takers: Vec<String> = facts.iter()
        .filter_map(|(name, f)| Some(format!("{name} {}", crate::rowmove::measured_free(f, &s, now)?)))
        .collect();
    takers.sort();
    let seats: Vec<Value> = facts.iter().map(|(name, f)| json!({
        "name": name, "project": f["project"], "role": f["role"], "family": f["family"], "room": free(f), "cap": f["lanes_cap"],
        "running": f["helpers"]["alive"], "parked": f["helpers"]["waiting"],
        "live": matches!(f["live"].as_str(), Some("Working" | "Listening")),
    })).collect();
    let doc = json!({"state": "ok", "seats": seats});
    let tasks = fleetd_tasks::Tasks::open(root);
    let rows = tasks.select(|pick| pick(&crate::board::open_status))?;
    let moves: Arc<Mutex<Vec<String>>> = Arc::default();
    let told = Arc::clone(&moves);
    let hand: crate::rowmove::Hand = Arc::new(move |row: &Value, to: &str, _: &str| {
        let from = owner(row).unwrap_or("nobody");
        told.lock().map_err(|_| "the list is poisoned")?.push(format!("{} {from} -> {to}: {}", row_id(row), row_title(row, "")));
        Ok(())
    });
    let tick = Tick::new(root, Reads { seats: Some(Arc::new(move |_| doc.clone())), ..Reads::default() });
    if let Some(why) = &tick.state_err {
        return Err(why.clone());
    }
    let (seats, register) = tick.rooms(&s, now)?;
    let mut kept = tick.kept.moved.clone();
    let doors = crate::rowmove::Doors { root, fill: &fill, hand: &hand, move_rows: crate::rowmove::MOVE_ROWS_DEFAULT };
    let look = crate::rowmove::look_at(&doors, &s, &seats, &rows, &mut kept, now, Some(&register), None, true);
    let mut out = vec![format!("worker or not, a free place by the measured value: {}", takers.join(", "))];
    out.extend(look.waited.iter().filter(|w| w.id.is_empty()).map(|w| format!("{}: {}", w.from, w.why)));
    let moved = moves.lock().map_err(|_| "the list is poisoned")?;
    out.push(format!("would move {} of {} open rows:", moved.len(), rows.len()));
    out.extend(moved.iter().cloned());
    Ok(out)
}

pub struct Tick {
    root: PathBuf,
    reads: Reads,
    start: Option<f64>,
    /// Next unfiltered check, including startup minutes and quiet passes that have no saved send.
    next_check: Option<f64>,
    sent: bool,
    kept: Kept,
    pub first_tick_s: f64,
    pub pair_repeat_s: f64,
    pub starved_after_s: f64,
    pub pair_empty_s: f64,
    pub move_rows: usize,
    /// Non-None when `.state/planlead.json` exists but could not be read or parsed (fail closed: send none, write none).
    state_err: Option<String>,
    skipped_unset_said: bool,
    quiet: bool,
    quiet_why: Option<String>,
    move_unheard: Vec<String>,
    pub move_waited: Vec<crate::rowmove::Waited>,
    pub last_cases: (u64, u64),
    pub last: Option<(bool, String)>,
    forgotten_noted: bool,
}

impl Tick {
    const TICK_FIRST_S: f64 = 600.0;
    const PAIR_REPEAT_S: f64 = 43_200.0;
    const STARVED_AFTER_S: f64 = 3600.0;
    const PAIR_EMPTY_S: f64 = 1800.0;

    pub fn new(root: &Path, reads: Reads) -> Tick {
        // The saved timestamp guards against duplicate sends in poll. It is not a fire on
        // this mount: keep the first-wait minute cadence until both waits have elapsed.
        let (kept, state_err) = match read_state(root) {
            Ok(kept) => (kept, None),
            Err(why) => (Kept::default(), Some(why)),
        };
        let move_waited = kept.move_waited.clone();
        Tick { root: root.to_path_buf(), reads, start: None, next_check: None, sent: false, kept, first_tick_s: Self::TICK_FIRST_S,
               pair_repeat_s: Self::PAIR_REPEAT_S, starved_after_s: Self::STARVED_AFTER_S,
               pair_empty_s: Self::PAIR_EMPTY_S, move_rows: crate::rowmove::MOVE_ROWS_DEFAULT, state_err, skipped_unset_said: false, quiet: false,
               quiet_why: None, move_unheard: Vec::new(), move_waited, last_cases: (0, 0), last: None, forgotten_noted: false }
    }

    fn check_state(&mut self) -> Result<(), String> {
        if self.state_err.is_none() {
            return Ok(());
        }
        match read_state(&self.root) {
            Ok(kept) => {
                self.move_waited = kept.move_waited.clone();
                self.kept = kept;
                self.state_err = None;
                Ok(())
            }
            Err(why) => {
                self.state_err = Some(why.clone());
                Err(why)
            }
        }
    }

    // The saved send and the clock must agree on when the next full pass is eligible.
    fn period_s(s: &Settings) -> f64 {
        let every = s.number("runnext.tick_s").unwrap_or(3600.0);
        if every.is_finite() { every.clamp(60.0, 86_400.0) } else { 3600.0 }
    }

    fn cooldown(&self, s: &Settings, at: f64) -> Option<(f64, f64)> {
        let last = self.kept.last_sent?;
        let due = last + Self::period_s(s);
        (at < due).then_some((last, due))
    }

    pub fn every_s(&self, s: &Settings) -> f64 {
        if self.sent || self.skipped_unset_said || self.quiet {
            Self::period_s(s)
        } else {
            60.0
        }
    }

    pub fn poll(&mut self, s: &Settings, at: f64) -> Option<bool> {
        // The list's helper counts have a longer budget than the spawn door's, whose 0.7 s stands inside a 2 s hook: a
        // cold read of 800 transcripts took 2 s on a loaded hub and left that seat unread, so never offered.
        crate::census::with_count_budget(crate::census::HOURLY_COUNT_BUDGET_S, || {
            fleetd_tasks::resident::lanefill::with_pass_scope(|| self.fire(s, at))
        })
    }

    fn fire(&mut self, s: &Settings, at: f64) -> Option<bool> {
        self.last_cases = (0, 0);
        self.forgotten_noted = false;
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        let (due, last) = if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            (false, (false, "runnext.tick_s is 0: the tick is off".to_owned()))
        } else if project.trim().is_empty() && tick_seat.trim().is_empty() {
            let why = "runnext.plan_project and runnext.tick_seat are unset; skipping plan-lead tick".to_owned();
            if !self.skipped_unset_said {
                self.skipped_unset_said = true;
                eprintln!("planlead: {why}");
            }
            (false, (false, why))
        } else if at - start < self.first_tick_s {
            self.skipped_unset_said = false;
            (false, (false, "before first tick".to_owned()))
        } else if let Err(why) = self.check_state() {
            self.skipped_unset_said = false;
            self.quiet = true;
            if self.quiet_why.as_deref() != Some(why.as_str()) {
                eprintln!("planlead: {why}; sending no looks or rows");
                self.quiet_why = Some(why.clone());
            }
            (true, (false, format!("{why}; sending no looks or rows")))
        } else if let Some((last, _)) = self.cooldown(s, at) {
            self.skipped_unset_said = false;
            (false, (false, format!("last row sent at {}; next at tick_s after it", last as i64)))
        } else {
            self.skipped_unset_said = false;
            let repeat_s = self.pair_repeat_s;
            self.kept.offered.retain(|_, when| repeat_s > 0.0 && at - *when < repeat_s);
            let recent: BTreeSet<String> = self.kept.offered.keys().cloned().collect();
            let waited_before = self.kept.move_waited.clone();
            let held_lanes_before = self.kept.held_lanes.clone();
            let (move_look, reused) = self.move_rows(s, at, None);
            self.check_tier_brief_floor(s, at);
            if !move_look.moved.is_empty() || self.kept.move_waited != waited_before || self.kept.held_lanes != held_lanes_before {
                write_state(&self.root, &self.kept);
            }
            self.tell_own_accounts(s, at);
            let starved_before = self.kept.starved.clone();
            let look_tries_before = self.kept.look_tries.clone();
            let mut wrote = false;
            let mut polled = match self.compose(s, at, &recent, reused) {
                Ok(rows) => {
                    self.sent = true;
                    self.quiet = false;
                    self.quiet_why = None;
                    let (told, attempted, delivered, sent, forgotten_only) = self.send(s, &rows, at);
                    self.last_cases.0 = self.last_cases.0.saturating_add(attempted);
                    self.last_cases.1 = self.last_cases.1.saturating_add(delivered);
                    self.forgotten_noted = forgotten_only;
                    if sent.0 {
                        self.kept.last_sent = Some(at);
                        self.record_told(told, at, repeat_s);
                        write_state(&self.root, &self.kept);
                        wrote = true;
                    }
                    (true, sent)
                }
                Err(why) => {
                    self.quiet = true;
                    if self.quiet_why.as_deref() != Some(why.as_str()) {
                        eprintln!("planlead: {why}; the lead's row stays quiet");
                        self.quiet_why = Some(why.clone());
                    }
                    (false, (false, format!("{why}; the lead's row stays quiet")))
                }
            };
            if !self.move_waited.is_empty() {
                let waited: Vec<String> = self.move_waited.iter()
                    .map(|w| format!("{} stays with {}: {}", w.id, w.from, w.why))
                    .collect();
                polled.1.1.push_str(&format!("; waited: {}", waited.join("; ")));
            }
            // A quiet fire still keeps since when each seat has been starved and pruned look history.
            if !wrote && (self.kept.starved != starved_before || self.kept.look_tries != look_tries_before) {
                write_state(&self.root, &self.kept);
            }
            polled
        };
        let sent = last.0;
        self.last = Some(last);
        due.then_some(sent)
    }

    fn tell_own_accounts(&mut self, s: &Settings, at: f64) {
        const DAY_S: f64 = 86_400.0;
        const LAST_LOOK_S: f64 = 6.0 * SECS_PER_HOUR;
        const USED_PCT: f64 = 3.0;
        let inputs = crate::capacity::Inputs::load(&self.root, at);
        if inputs.own_losses.is_empty() {
            return;
        }
        let room = crate::reading::Room::load(&self.root, &inputs.settings, at);
        let modes = crate::reading::look_modes(&inputs, &room, at).unwrap_or_default();
        for own in &inputs.own_losses {
            let lead = match self.recipient(s, Some(&own.project), at) {
                Ok(lead) => lead,
                Err(why) => {
                    eprintln!("planlead: {why}");
                    continue;
                }
            };
            let told = self.kept.own.get(&own.pool).copied().filter(|t| (t.refill_at - own.refill_at).abs() < DAY_S);
            let renews = inputs.clock.day_said(own.refill_at);
            let mut keep = told;
            if let Some(t) = told.filter(|t| !t.idle_said) {
                let last_look = own.refill_at - LAST_LOOK_S;
                let used = t.left_pct - own.left_pct;
                if (at - t.at >= DAY_S || (t.at < last_look && at >= last_look)) && used < USED_PCT {
                    let used = used.max(0.0);
                    let row = format!(
                        "[ACT] {}'s own account {}: {used:.0} point{} used since {lead} was told. {:.0} % left, renews {renews}, \
                         at this pace {:.0} % would be lost.",
                        own.project, own.pool, if format!("{used:.0}") == "1" { "" } else { "s" }, own.left_pct, own.lost_pct);
                    if self.tell_own(self.recipient(s, None, at), &row, &format!("plan-lead-account-idle@{}#{}", at as i64, own.pool)) {
                        keep = Some(OwnTold { idle_said: true, ..t });
                    }
                }
            }
            if told.is_none_or(|t| at - t.at >= DAY_S) {
                // Only a measured or a named rate of one helper is a pace; the shipped guess is none.
                let paced = modes.values().find(|m| m.pool == own.pool && (m.basis.starts_with("measured") || m.basis.starts_with("word:")))
                    .and_then(|m| crate::reading::waste_lanes(own.points, own.refill_at, at, Some(own.capacity_pct), m.per_lane));
                let helpers = |n: i64| format!("{n} helper{}", if n == 1 { "" } else { "s" });
                let k = match paced {
                    Some(n) => helpers(n),
                    None => {
                        let allowed = inputs.limit(&lead).ok().and_then(|c| c.lanes()).unwrap_or(crate::facts::OWN_LOSS_LANES);
                        format!("Up to {}", helpers(allowed.clamp(1, crate::facts::OWN_LOSS_LANES) as i64))
                    }
                };
                let row = format!(
                    "[ACT] your account {}: {:.0} % left, renews {renews}, at this pace {:.0} % would be lost. {k} at once would \
                     use it; at least one always. Which work is yours to choose.",
                    own.pool, own.left_pct, own.lost_pct);
                if self.tell_own(Ok(lead), &row, &format!("plan-lead-account@{}#{}", at as i64, own.pool)) {
                    keep = Some(OwnTold { at, left_pct: own.left_pct, refill_at: own.refill_at,
                                          idle_said: keep.is_some_and(|t| t.idle_said) });
                }
            }
            if let Some(now_told) = keep {
                self.kept.own.insert(own.pool.clone(), now_told);
                write_state(&self.root, &self.kept);
            }
        }
    }

    /// One own-account row to `to`, and whether it went; a refusal is said and the row is tried again at the next tick.
    fn tell_own(&mut self, to: Result<String, String>, row: &str, key: &str) -> bool {
        self.last_cases.0 = self.last_cases.0.saturating_add(1);
        let sent = to.and_then(|to| self.reads.tell.as_ref().ok_or_else(|| "no delivery is bound".to_owned())?(&to, row, key));
        match sent {
            Ok(()) => self.last_cases.1 = self.last_cases.1.saturating_add(1),
            Err(ref why) => eprintln!("planlead: the own-account row did not go: {why}"),
        }
        sent.is_ok()
    }

    fn record_told(&mut self, told: Vec<String>, at: f64, repeat_s: f64) {
        for id in told {
            if let Some(row) = id.strip_prefix(MOVED_ID) {
                self.kept.moved_told = at;
                if let Some(m) = self.kept.moved.get_mut(row) {
                    m.told = true;
                }
            } else if let Some(group) = id.strip_prefix(ROW_ID) {
                self.kept.rows_told.insert(group.to_owned(), at);
            } else if let Some(seat) = id.strip_prefix(STARVED_ID) {
                self.kept.asked.insert(seat.to_owned(), at);
            } else if let Some(rest) = id.strip_prefix(LOOK_SENT_ID) {
                if let Some((seat, row_id)) = rest.split_once(':') {
                    let entry = self.kept.look_tries.entry(row_id.to_owned()).or_default();
                    entry.last_at = at;
                    entry.seats.push(seat.to_owned());
                }
            } else if let Some(row_id) = id.strip_prefix(LOOK_ESCALATED_ID) {
                let entry = self.kept.look_tries.entry(row_id.to_owned()).or_default();
                entry.last_at = at;
                entry.escalated = true;
            } else if repeat_s > 0.0 {
                self.kept.offered.insert(id, at);
            }
        }
    }

    fn poll_event(&mut self, s: &Settings, at: f64, freed: &std::collections::BTreeSet<String>) -> Option<bool> {
        self.last_cases = (0, 0);
        self.forgotten_noted = false;
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            return None;
        }
        if project.trim().is_empty() && tick_seat.trim().is_empty() {
            return None;
        }
        if at - start < self.first_tick_s {
            return None;
        }
        if let Err(why) = self.check_state() {
            self.quiet = true;
            if self.quiet_why.as_deref() != Some(why.as_str()) {
                eprintln!("planlead: {why}; sending no looks or rows");
                self.quiet_why = Some(why.clone());
            }
            self.last = Some((false, format!("{why}; sending no looks or rows")));
            return Some(false);
        }

        // Judge only the freed rows, not all rows.
        let repeat_s = self.pair_repeat_s;
        self.kept.offered.retain(|_, when| repeat_s > 0.0 && at - *when < repeat_s);
        let recent: BTreeSet<String> = self.kept.offered.keys().cloned().collect();
        let waited_before = self.kept.move_waited.clone();
        let held_lanes_before = self.kept.held_lanes.clone();

        // Read all rows but filter to only the freed ones for the move judgment.
        let (move_look, reused) = self.move_rows(s, at, Some(freed));
        self.check_tier_brief_floor(s, at);
        if !move_look.moved.is_empty() || self.kept.move_waited != waited_before || self.kept.held_lanes != held_lanes_before {
            write_state(&self.root, &self.kept);
        }

        let starved_before = self.kept.starved.clone();
        let look_tries_before = self.kept.look_tries.clone();
        let mut wrote = false;
        let polled = match self.compose(s, at, &recent, reused) {
            Ok(rows) => {
                self.sent = true;
                self.quiet = false;
                self.quiet_why = None;
                let (told, attempted, delivered, sent, forgotten_only) = self.send(s, &rows, at);
                self.last_cases.0 = self.last_cases.0.saturating_add(attempted);
                self.last_cases.1 = self.last_cases.1.saturating_add(delivered);
                self.forgotten_noted = forgotten_only;
                if sent.0 {
                    // Do NOT set kept.last_sent: the clock for all other rows stays where it stood.
                    self.record_told(told, at, repeat_s);
                    write_state(&self.root, &self.kept);
                    wrote = true;
                }
                Some(sent.0)
            }
            Err(why) => {
                self.quiet = true;
                if self.quiet_why.as_deref() != Some(why.as_str()) {
                    eprintln!("planlead: {why}; the lead's row stays quiet");
                    self.quiet_why = Some(why.clone());
                }
                Some(false)
            }
        };

        if !self.move_waited.is_empty() {
            let waited: Vec<String> = self.move_waited.iter()
                .map(|w| format!("{} stays with {}: {}", w.id, w.from, w.why))
                .collect();
            // Note: we don't append to polled.1.1 here since we're not using the last field for events.
            let _ = &waited;
        }

        if !wrote && (self.kept.starved != starved_before || self.kept.look_tries != look_tries_before) {
            write_state(&self.root, &self.kept);
        }

        polled
    }

    /// The seats with the free helper places the board counts, and the seat register: each seat's memo under its measured ceiling,
    /// 0 for one that is walled, resting or stopped. The pairs, the free seats, the hand-offs and the move all read this number.
    fn rooms(&self, s: &Settings, at: f64) -> Result<(Vec<SeatRoom>, BTreeMap<String, crate::capacity::Seat>), String> {
        let doc = match &self.reads.seats {
            Some(f) => {
                let (doc, spent) = fleetd_bones::clock::Spent::of(|| f(at));
                if let Some(bytes) = spent.read {
                    fleetd_bones::clock::note_read("seat_rooms", bytes);
                }
                doc
            }
            None => json!({"state": "UNKNOWN", "why": "no seat read is bound"}),
        };
        let mut seats = seat_rooms(&doc, &fleetd_seats::duty::role_trait_rows(&self.root))?;
        let (register, spent) = fleetd_bones::clock::Spent::of(|| crate::capacity::read_register_with_front(&self.root, s));
        if let Some(bytes) = spent.read {
            fleetd_bones::clock::note_read("seat_register", bytes);
        }
        let register = register.map_err(|why| format!("the seat register did not read: {why}"))?;
        let (bounds, spent) = fleetd_bones::clock::Spent::of(|| PlaceBounds::load(&self.root, s, at));
        if let Some(bytes) = spent.read {
            fleetd_bones::clock::note_read("place_bounds", bytes);
        }
        for seat in seats.iter_mut() {
            if register
                .get(&seat.name)
                .and_then(|r| r.record.as_ref())
                .and_then(Value::as_object)
                .is_some_and(fleetd_seats::record::is_test_seat)
            {
                seat.no_offers = true;
            }
            if seat.room.is_some() {
                let free = if held_off(&self.root, s, &register, &seat.name, at) { 0 } else { places(&self.root, s, seat, &bounds, at) };
                seat.room = Some(free);
            }
        }
        Ok((seats, register))
    }

    fn carried_map(&self, seats: &[SeatRoom], _at: f64) -> CarriedMap {
        let mut out = CarriedMap::new();
        let Some(carried) = &self.reads.carried else { return out };
        fleetd_tasks::resident::lanefill::with_pass_scope(|| {
            for seat in seats {
                let read = match carried(&seat.name) {
                    Ok(rows) => CarriedRead::Rows(rows),
                    Err(why) => CarriedRead::Unread(why),
                };
                out.insert(seat.name.clone(), read);
            }
        });
        out
    }

    fn mover_cases(&mut self, look: &crate::rowmove::Look, scoped: Option<&BTreeSet<String>>) -> (u64, u64) {
        let mut current_held: BTreeMap<String, String> = BTreeMap::new();
        for w in &look.waited {
            if !w.id.is_empty()
                && (w.why.starts_with("live lane")
                    || look.refused.get(&w.id).is_some_and(|c| c == "a live lane of its number"))
            {
                current_held.insert(w.id.clone(), format!("{}|{}", w.from, w.why));
            }
        }
        let mut refused_cases = 0u64;
        for (id, class) in &look.refused {
            if let Some(state) = current_held.get(id) {
                if self.kept.held_lanes.get(id) != Some(state) {
                    refused_cases += 1;
                }
            } else if class == "a live lane of its number" {
                let state = class.clone();
                if self.kept.held_lanes.get(id) != Some(&state) {
                    refused_cases += 1;
                }
                current_held.insert(id.clone(), state);
            } else {
                refused_cases += 1;
            }
        }
        match scoped {
            None => self.kept.held_lanes = current_held,
            Some(ids) => {
                for id in ids {
                    if let Some(state) = current_held.get(id) {
                        self.kept.held_lanes.insert(id.clone(), state.clone());
                    } else {
                        self.kept.held_lanes.remove(id);
                    }
                }
            }
        }
        (look.moved.len() as u64 + refused_cases, look.moved.len() as u64)
    }

    /// Hand ready rows to a seat with room and none of its own ([`crate::rowmove`]); nothing is read while `runnext.move_seats` names no seat.
    fn move_rows(
        &mut self,
        s: &Settings,
        at: f64,
        freed: Option<&std::collections::BTreeSet<String>>,
    ) -> (crate::rowmove::Look, Option<MoveReuse>) {
        if s.words("runnext.move_seats").is_empty() && s.words(crate::lend::LEND_PROJECTS_KEY).is_empty() {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            self.kept.held_lanes.clear();
            return (crate::rowmove::Look::default(), None);
        }
        let (Some(read), Some(fill), Some(hand)) = (&self.reads.rows, &self.reads.fill, &self.reads.hand) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            self.kept.held_lanes.clear();
            return (crate::rowmove::Look::default(), None);
        };
        let (Ok((seats, register)), Ok(all_rows)) = (self.rooms(s, at), read(&|pick| pick(&crate::board::open_status))) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        };
        // Judge a filtered copy of the freed rows, else the rows themselves. The reused rows stay ALL rows.
        let freed_rows: Option<Vec<Value>> = freed.map(|ids| all_rows.iter()
            .filter(|r| r.get("id").and_then(|v| v.as_str()).is_some_and(|id| ids.contains(id)))
            .cloned()
            .collect());
        let judged: &[Value] = freed_rows.as_deref().unwrap_or(&all_rows);
        let unheard: Vec<String> = s.words("runnext.move_seats").into_iter()
            .filter(|w| w != crate::rowmove::MEASURED_WORD && !seats.iter().any(|x| x.name == *w) && !register.contains_key(w))
            .collect();
        if unheard != self.move_unheard {
            if !unheard.is_empty() {
                eprintln!("planlead: runnext.move_seats names nobody: {} (it reads bare seat names; `fleet seat list` has them)", unheard.join(", "));
            }
            self.move_unheard = unheard;
        }
        let doors = crate::rowmove::Doors { root: &self.root, fill, hand, move_rows: self.move_rows };
        let look = crate::rowmove::look_report_with(
            &doors,
            s,
            &seats,
            judged,
            &mut self.kept.moved,
            at,
            Some(&register),
            self.reads.lead_of.as_ref(),
        );
        self.move_waited = look.waited.clone();
        self.kept.move_waited = look.waited.clone();
        self.last_cases = self.mover_cases(&look, freed);
        let reused_rows = look.moved.is_empty().then_some(all_rows);
        (look, Some((seats, register, reused_rows)))
    }

    fn check_tier_brief_floor(&self, s: &Settings, at: f64) {
        let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
        if tier_words.is_empty() {
            return;
        }
        let min_pct = fleetd_tasks::brief::DEFAULT_MIN_PCT;
        if min_pct == 0 {
            return;
        }
        let lands = self.reads.lands.as_ref().map(|f| fleetd_bones::clock::note_spent("lands", || f())).and_then(|f| f.ok());
        let sum = fleetd_tasks::brief::daily_summary(&self.root, at, min_pct, lands.as_deref());
        if !sum.below_floor || fleetd_tasks::brief::alarm_already_sent(&self.root, &sum.day) {
            return;
        }
        let keeper = fleetd_seats::realms::keeper_of(&self.root, None, &[fleetd_seats::here!()])
            .or_else(|| self.recipient(s, None, at).ok());
        let line = format!(
            "[ACT] tier 2/3 brief share fell under {min_pct}% on {}: {} of {} code jobs owing a brief ({}%) had one ({} had a draft test; {} begun owed none). Read `fleet capacity board` for the 'needs a brief' list.",
            sum.day, sum.with_brief, sum.owing, sum.brief_pct.unwrap_or(0), sum.with_draft_test, sum.owing_none
        );
        match (keeper, self.reads.tell.as_ref()) {
            (Some(keeper), Some(tell)) => match tell(&keeper, &line, &format!("tier-brief-floor@{}", sum.day)) {
                Ok(()) => {
                    let _ = fleetd_tasks::brief::mark_alarm_sent(&self.root, &sum.day, at);
                }
                Err(e) => eprintln!("planlead: {line}; the DM to {keeper} was refused: {e}"),
            },
            _ => eprintln!("planlead: {line}; no keeper or delivery to tell"),
        }
    }

    /// One fire's rows — one per project group — or why it stays quiet: the tick names work only as a (free seat,
    /// waiting row) pair — until it can name one it says nothing. Reads that did not answer are named in each row's
    /// Unread clause when a pair is still nameable, and in the quiet why when none is.
    fn compose(
        &mut self,
        s: &Settings,
        at: f64,
        recent: &BTreeSet<String>,
        reused: Option<MoveReuse>,
    ) -> Result<Vec<Group>, String> {
        let mut unread: Vec<String> = Vec::new();
        let (reused_rooms, reused_rows) = match reused {
            Some((seats, register, rows)) => (Some((seats, register)), rows),
            None => (None, None),
        };
        let (seats, register) = match reused_rooms {
            Some((seats, register)) => (Some(seats), Some(register)),
            None => self.rooms(s, at).map_err(|why| unread.push(format!("seat rooms UNKNOWN ({why})"))).ok().unzip(),
        };
        if !self.move_unheard.is_empty() {
            unread.push(format!("runnext.move_seats names nobody: {} (it reads bare seat names)", self.move_unheard.join(", ")));
        }
        let held = match reused_rows {
            Some(rows) => Some(rows),
            None => self.reads.rows.as_ref()
                .map(|read| {
                    let (got, spent) = fleetd_bones::clock::Spent::of(|| read(&|pick| pick(&crate::board::open_status)));
                    if let Some(bytes) = spent.read {
                        fleetd_bones::clock::note_read("held_rows", bytes);
                    }
                    got
                })
                .unwrap_or_else(|| Err("duty 8's task fold is not bound".to_owned()))
                .map_err(|why| unread.push(format!("held rows UNKNOWN ({why})"))).ok(),
        };
        let pull = match &self.reads.pull {
            Some(p) => {
                let (got, spent) = fleetd_bones::clock::Spent::of(|| p(usize::MAX));
                if let Some(bytes) = spent.read {
                    fleetd_bones::clock::note_read("pull", bytes);
                }
                got
            }
            None => json!({"state": "UNKNOWN", "why": "no task fold is bound (duty 8's pull)"}),
        };
        let queued = if pull["state"] == "ok" {
            Some(pull["items"].as_array().cloned().unwrap_or_default())
        } else {
            unread.push(format!("queued rows UNKNOWN ({})", pull["why"].as_str().unwrap_or("no reason given")));
            None
        };
        let quiet = |unread: &[String]| {
            let mut parts = unread.to_vec();
            parts.push("no free seat and waiting row pair to name".to_owned());
            parts.join("; ")
        };
        const TICK_PAIRS: usize = 5;
        let n = TICK_PAIRS;
        let seat_aliases = fleetd_seats::record::current_names(&self.root);
        let asks = close_asks(held.as_deref().unwrap_or_default(), &self.root, &seat_aliases);
        let root = self.root.clone();
        let names = std::cell::RefCell::new(BTreeMap::<String, String>::new());
        let known = |p: &str| names.borrow_mut().entry(p.to_owned()).or_insert_with(|| fleetd_tasks::health::known(&root, p)).clone();
        let plan_project = known(s.text("runnext.plan_project").trim());
        let key = |project: Option<&str>| -> Option<String> {
            project.map(str::trim).filter(|p| !p.is_empty()).map(known).filter(|p| *p != plan_project)
        };
        let finished = held.as_deref().map(|rows| {
            fleetd_tasks::finished::Finished::of(&self.root,
                rows.iter().filter_map(Value::as_object), at, std::time::Duration::from_secs(30), None)
        });
        let fin: Vec<(String, Option<String>, f64)> = match (held.as_deref(), finished.as_ref()) {
            (Some(rows), Some(finished)) => rows.iter().filter_map(|row| {
                let since = row.as_object().and_then(|m| finished.since(m))?;
                Some((row_id(row).to_owned(), key(row["project"].as_str()), since))
            }).collect(),
            _ => Vec::new(),
        };
        let mut fin_groups: BTreeMap<Option<String>, Vec<(f64, String)>> = BTreeMap::new();
        let ask_by_id: BTreeMap<&str, &CloseAsk> = asks.iter().map(|a| (a.id.as_str(), a)).collect();
        for row in held.as_deref().unwrap_or_default() {
            let id = row_id(row);
            if let Some(ask) = ask_by_id.get(id) {
                let since = ask.at.unwrap_or(at);
                fin_groups.entry(key(row["project"].as_str())).or_default().push((since, id.to_owned()));
            }
        }
        fin_groups.values_mut().for_each(|rows| rows.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1))));
        let fin_due = fin_groups.values().any(|rows| rows.len() >= FINISHED_ROW_MIN);
        let mut skip = recent.clone();
        skip.extend(asks.iter().map(|a| a.id.clone()));
        skip.extend(fin.iter().map(|(id, _, _)| id.clone()));
        let seats = seats.unwrap_or_default();
        // Nothing is offered while the judge of a clear row does not read.
        let clear = crate::rowmove::Clear::of(&self.root, s).map_err(|why| unread.push(format!("which rows are clear UNKNOWN ({why})"))).ok();
        // A finished row is no row the seat can take.
        let mut closing: BTreeSet<String> = asks.iter().map(|a| a.id.clone()).collect();
        closing.extend(fin.iter().map(|(id, _, _)| id.clone()));
        let carried = self.carried_map(&seats, at);
        for (seat, read) in &carried {
            if let CarriedRead::Unread(why) = read {
                unread.push(format!("{seat}'s carried rows unread ({why})"));
            }
        }
        // Unread rows or register: no seat's places are read against a row, so none is named.
        let (idle, may_pair) = match (held.as_deref(), &register, &clear) {
            (Some(held), Some(register), Some(clear)) => self.place_clock(s, at, (&seats, register), clear, held, queued.as_deref(), &closing, &seat_aliases, &carried),
            _ => Default::default(),
        };
        let (looks_per_seat, look_repeat_s, look_max_tries) = look_knobs(s);
        let mut look_owed = self.reads.rows.as_ref()
            .and_then(|read| read(&|pick| pick(&fleetd_tasks::close_proposal::provisional_look_owed)).ok())
            .unwrap_or_default();
        if !asks.is_empty() {
            let ask_ids: BTreeSet<&str> = asks.iter().map(|a| a.id.as_str()).collect();
            for r in held.as_deref().unwrap_or_default() {
                if ask_ids.contains(row_id(r)) && !look_owed.iter().any(|x| row_id(x) == row_id(r)) {
                    look_owed.push(r.clone());
                }
            }
        }
        if !look_owed.is_empty() || held.is_some() {
            let live_ids: BTreeSet<&str> = look_owed.iter().map(row_id).filter(|id| !id.is_empty()).collect();
            self.kept.look_tries.retain(|id, _| live_ids.contains(id.as_str()));
        }
        if !look_owed.is_empty() && looks_per_seat > 0 {
            let need_ids: Vec<String> = look_owed.iter().filter_map(|r| {
                let id = row_id(r);
                if id.is_empty() {
                    return None;
                }
                let m = r.as_object()?;
                if !fleetd_tasks::close_proposal::provisional_look_owed_at(m, at)
                    || !fleetd_tasks::close_proposal::look_event_ready_with_aliases(m, Some(&seat_aliases))
                {
                    return None;
                }
                if let Some(t) = self.kept.look_tries.get(id) {
                    if t.escalated || t.seats.len() >= look_max_tries {
                        return None;
                    }
                    if look_waits(t, &seats, clear.as_ref(), at, look_repeat_s, &seat_aliases) {
                        return None;
                    }
                }
                Some(id.to_owned())
            }).collect();
            if !need_ids.is_empty() {
                let need_set: BTreeSet<&str> = need_ids.iter().map(String::as_str).collect();
                match self.reads.full_rows.as_ref() {
                    Some(full_rows) => match fleetd_bones::clock::note_spent("look_full_rows", || full_rows(&need_ids)) {
                        Ok(full) => {
                            let mut missing_full = Vec::new();
                            let mut rehydrated = Vec::with_capacity(look_owed.len());
                            for r in look_owed {
                                let id = row_id(&r);
                                if need_set.contains(id) {
                                    if let Some(f) = full.get(id) {
                                        rehydrated.push(f.clone());
                                    } else {
                                        missing_full.push(id.to_owned());
                                    }
                                } else {
                                    rehydrated.push(r);
                                }
                            }
                            if !missing_full.is_empty() {
                                unread.push(format!("look full rows missing ({})", missing_full.join(", ")));
                            }
                            look_owed = rehydrated;
                        }
                        Err(why) => {
                            unread.push(format!("look full rows UNKNOWN ({why})"));
                            look_owed.retain(|r| !need_set.contains(row_id(r)));
                        }
                    },
                    None => {
                        unread.push("look full rows UNKNOWN (full_rows reader not bound)".to_owned());
                        look_owed.retain(|r| !need_set.contains(row_id(r)));
                    }
                }
            }
        }
        let no_look_recent = BTreeSet::new();
        let m = clear.as_ref().map_or_else(Match::default, |clear| {
            match_pairs_with_looks_and_tries(
                &seats, held.as_deref(), queued.as_deref(), &look_owed, s, clear, n, at,
                &skip, &no_look_recent, &self.kept.look_tries, register.as_ref(), &seat_aliases, &carried, Some(&may_pair),
            )
        });
        let paused = fleetd_tasks::health::paused_projects(&self.root).ok();
        let mut escalated_looks: Vec<(String, Option<String>, String)> = Vec::new();
        if let Some(paused) = paused.as_ref() {
            for r in &look_owed {
                let id = row_id(r);
                let Some(map) = r.as_object() else { continue };
                let is_proposal = !fleetd_tasks::record::closed(map) && map.get("close_proposal").is_some_and(Value::is_object);
                let nobody = m.nobody_free.contains(id)
                    && (is_proposal || clear.as_ref().is_some_and(|c| fleetd_tasks::close_proposal::is_restricted_look(map, c.owner_names())));
                let tried = self.kept.look_tries.get(id);
                match tried {
                    Some(t) => {
                        if t.escalated || (t.seats.len() < look_max_tries && !nobody) || at - t.last_at < look_repeat_s
                            || look_waits(t, &seats, clear.as_ref(), at, look_repeat_s, &seat_aliases)
                        {
                            continue;
                        }
                    }
                    None => {
                        let prop_at = r["close_proposal"]["at"].as_f64().filter(|t| t.is_finite()).unwrap_or(at);
                        if !is_proposal || !nobody || at - prop_at < look_repeat_s {
                            continue;
                        }
                    }
                }
                if !is_proposal
                    && (!fleetd_tasks::close_proposal::provisional_look_owed_at(map, at)
                        || !fleetd_tasks::close_proposal::look_event_ready_with_aliases(map, Some(&seat_aliases)))
                {
                    continue;
                }
                let proj = crate::rowmove::row_project(r);
                if proj.is_some_and(|p| paused.contains(&fleetd_tasks::health::known(&self.root, p))) {
                    continue;
                }
                let closer = if is_proposal {
                    r["close_proposal"]["by"].as_str().unwrap_or("another seat")
                } else {
                    r.get("closed").and_then(|c| c.get("look")).and_then(|l| l.get("by")).and_then(Value::as_str)
                        .or_else(|| r.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                        .unwrap_or("another seat")
                };
                let closer = now_named(&seat_aliases, closer);
                let line = match tried {
                    Some(t) => {
                        let tries_n = t.seats.len();
                        let try_noun = if tries_n == 1 { "try" } else { "tries" };
                        let said = if nobody { "nobody free" } else { "unanswered" };
                        format!("{id} ({} by {closer}; {said} after {tries_n} {try_noun}: {})", if is_proposal { "proposed" } else { "ended" }, t.seats.iter().map(|s| now_named(&seat_aliases, s)).collect::<Vec<_>>().join(", "))
                    }
                    None => format!("{id} (proposed by {closer}; nobody free after 0 tries)"),
                };
                escalated_looks.push((id.to_owned(), proj.map(str::to_owned), line));
            }
            escalated_looks.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let briefs = match (held.as_deref(), finished.as_ref()) {
            (Some(rows), Some(finished)) => self.needs_brief_lines(s, at, &seats, register.as_ref(), rows, recent, finished),
            _ => Vec::new(),
        };
        if m.pairs.is_empty() && m.look_pairs.is_empty() && escalated_looks.is_empty() && idle.is_empty() && briefs.is_empty() && !fin_due {
            return Err(quiet(&unread));
        }
        let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, at));
        let (rooms, pools_spent) = fleetd_bones::clock::Spent::of(|| {
            crate::pools::read_pools(&s.path(&self.root, "planner.pace_record"), at,
                                     s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                     crate::vendorread::MAX_AGE_S, Some(&says))
        });
        if let Some(bytes) = pools_spent.read {
            fleetd_bones::clock::note_read("pools", bytes);
        }
        let rooms = rooms.map(|pools| crate::offboard::drop_pools(pools, s).0.into_iter().map(|p| {
                // The pool's own reason for an UNKNOWN room (crate::pools `Pool::why`), which the digest names.
                let mut room = p.room;
                if let Some(why) = p.why {
                    room.entry("why").or_insert(Value::String(why));
                }
                room
            }).collect());
        let digest = match &self.reads.digest {
            Some(d) => fleetd_bones::clock::note_spent("digest", || d()),
            None => json!({"state": "UNKNOWN", "why": "actuator receipts are not bound"}),
        };
        let stale = self.stale_targets(s, &m.pairs);
        let mut groups: BTreeMap<Option<String>, GroupLines> = BTreeMap::new();
        for p in &m.pairs {
            let group = groups.entry(key(p.project.as_deref())).or_default();
            let flag = match stale.get(&p.id) {
                Some(Ok(f)) => format!(" - {f}"),
                _ => String::new(),
            };
            group.pairs.push(format!("{} <- {} {} ({}){flag}", p.seat, p.id, p.title, p.why));
            group.ids.push(p.id.clone());
        }
        for (seat, project, line) in idle {
            let group = groups.entry(key(Some(&project))).or_default();
            group.idle.push(line);
            group.ids.push(format!("{STARVED_ID}{seat}"));
        }
        // A brief goes to who owes it; the lead's row keeps what the lead owes, and what nobody else can take now.
        // A line past the fifth is not marked told: it goes into the next row.
        let mut owed_rows: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for (id, project, owed, line) in briefs {
            let lead = self.recipient(s, key(project.as_deref()).as_deref(), at).ok();
            let writer = seats.iter()
                .find(|x| x.name.eq_ignore_ascii_case(&owed) && x.live != Some(false))
                .filter(|x| lead.as_deref() != Some(x.name.as_str()))
                .filter(|x| register.as_ref().is_some_and(|r| !held_off(&self.root, s, r, &x.name, at)));
            let (lines, ids) = match writer {
                Some(writer) => {
                    let entry = owed_rows.entry(writer.name.clone()).or_default();
                    (&mut entry.0, &mut entry.1)
                }
                None => {
                    let group = groups.entry(key(project.as_deref())).or_default();
                    (&mut group.briefs, &mut group.ids)
                }
            };
            if lines.len() < 5 {
                lines.push(line);
                ids.push(format!("{BRIEF_ID}{id}"));
            }
        }
        for (id, project, line) in escalated_looks {
            let group = groups.entry(key(project.as_deref())).or_default();
            group.escalated_looks.push(line);
            group.ids.push(format!("{LOOK_ESCALATED_ID}{id}"));
        }
        for (project, line) in &m.handoffs {
            groups.entry(key(project.as_deref())).or_default().hands.push(line.clone());
        }
        // How many rows this tick moved, in a row that goes out anyway and at most once an hour.
        if at - self.kept.moved_told >= SECS_PER_HOUR {
            for (id, m) in self.kept.moved.iter().filter(|(_, m)| !m.told) {
                if let Some(group) = groups.get_mut(&key(Some(&m.project))) {
                    group.moved += 1;
                    group.ids.push(format!("{MOVED_ID}{id}"));
                }
            }
        }
        for (g, rows) in &fin_groups {
            if rows.len() >= FINISHED_ROW_MIN {
                groups.entry(g.clone()).or_default();
            }
        }
        let group_seats = |project: &Option<String>| -> Vec<&SeatRoom> {
            seats.iter().filter(|seat| key(seat.project.as_deref()).as_deref() == project.as_deref()).collect()
        };
        let pool_tail = tail(&rooms, &digest);
        let mut by_look_seat: BTreeMap<String, Vec<&LookPair>> = BTreeMap::new();
        for lp in &m.look_pairs {
            let entry = by_look_seat.entry(lp.seat.clone()).or_default();
            if entry.len() < looks_per_seat {
                entry.push(lp);
            }
        }
        let look_groups: Vec<Group> = by_look_seat.into_iter().map(|(seat, items)| {
            let lines: Vec<String> = items.iter().map(|lp| {
                if lp.proposal {
                    let why_part = lp.event.as_deref().map(|w| format!("; {w}")).unwrap_or_default();
                    format!(
                        "- {} (close proposal by {}{why_part}): {}; inspect with fab task show {} and confirm with fab task close {} (same evidence) if it holds, or comment why not",
                        lp.id, lp.closer, lp.claimed_seen, lp.id, lp.id
                    )
                } else {
                    let cmd_part = match &lp.command {
                        Some(look) => format!("look: {look}"),
                        None => format!("inspect with fab task show {}", lp.id),
                    };
                    let ev_part = match &lp.event {
                        Some(ev) => format!(" (event came: {ev})"),
                        None => String::new(),
                    };
                    format!(
                        "- {} (ended by {}{ev_part}): claimed seen: {}; {}; record your look: fab task comment {} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'; a plain no opens it again: fab task reopen {} --because \"<reason>\"",
                        lp.id, lp.closer, lp.claimed_seen, cmd_part, lp.id, lp.id
                    )
                }
            }).collect();
            let noun = if items.len() == 1 { "look" } else { "looks" };
            let row = format!(
                "[ACT] {} {} owed (check in one turn; comment `SEEN: ...` if it holds):\n{}",
                items.len(),
                noun,
                lines.join("\n")
            );
            let ids = items.iter().map(|lp| format!("{LOOK_SENT_ID}{seat}:{}", lp.id)).collect();
            Group { what: "look", project: None, direct_seat: Some(seat), row, ids }
        }).collect();
        // One row for a lead, or for one who owes briefs, in `runnext.tick_s` and never under an hour.
        let every = s.number("runnext.tick_s").unwrap_or(3600.0).max(SECS_PER_HOUR);
        self.kept.rows_told.retain(|_, when| at - *when < every);
        let brief_rows: Vec<Group> = owed_rows.into_iter().filter_map(|(seat, (lines, mut ids))| {
            let marker = format!("{BRIEF_ID}{seat}");
            if self.kept.rows_told.contains_key(&marker) {
                return None;
            }
            ids.push(format!("{ROW_ID}{marker}"));
            let row = format!("[ACT] briefs you owe ({}): {}. Write each on its row.", lines.len(), lines.join("; "));
            Some(Group { what: "brief", project: None, direct_seat: Some(seat), row, ids })
        }).collect();
        let rows_out: Vec<Group> = groups.into_iter().filter_map(|(project, GroupLines { pairs, hands, idle, briefs, escalated_looks, mut ids, moved })| {
            // A single trunk read can fail for several offers. Only their leads need the reason, once per DM.
            let trunk_error = ids.iter().find_map(|id| stale.get(id)?.as_ref().err());
            let reasons: Vec<_> = unread.iter().chain(trunk_error).map(String::as_str).collect();
            let unknown = if reasons.is_empty() { String::new() } else { format!(" Unread: {}.", reasons.join("; ")) };
            let helpers = helpers_line(&group_seats(&project)).unwrap_or_else(|| "helper places unread".to_owned());
            let pairs = if pairs.is_empty() { String::new() } else { format!(" {}.", pairs.join("; ")) };
            let hand = if hands.is_empty() { String::new() } else { format!(" Hand off: {}.", hands.join("; ")) };
            let fin = match fin_groups.get(&project) {
                Some(rows) if rows.len() >= FINISHED_ROW_MIN => {
                    let age = ((at - rows[0].0) / SECS_PER_HOUR).max(0.0);
                    let ids: Vec<&str> = rows.iter().take(FINISHED_ROW_NAMES).map(|(_, id)| id.as_str()).collect();
                    let more = match rows.len() - ids.len() {
                        0 => String::new(),
                        n => format!(" and {n} more"),
                    };
                    format!("{} finished, wait for the lead (oldest {age:.0} h): {}{more}. ", rows.len(), ids.join(", "))
                }
                _ => String::new(),
            };
            let moved = if moved == 0 { String::new() } else { format!(" Rows moved to a seat with room: {moved}.") };
            let briefs_clause = if briefs.is_empty() { String::new() } else {
                format!(" Needs a brief ({}): {}.", briefs.len(), briefs.join("; "))
            };
            let escalated_clause = if escalated_looks.is_empty() { String::new() } else {
                format!(" Looks now yours ({}): {}. Record each look: fab task comment ID 'SEEN: I ran <what you typed>, it said \"<what came back>\"'.", escalated_looks.len(), escalated_looks.join("; "))
            };
            let marker = project.clone().unwrap_or_default();
            let due = !self.kept.rows_told.contains_key(&marker)
                && !(pairs.is_empty() && hand.is_empty() && idle.is_empty() && briefs_clause.is_empty() && fin.is_empty());
            if !due {
                // A look that fell to the lead waits for no clock and takes nothing else with it.
                if escalated_clause.is_empty() {
                    return None;
                }
                ids.retain(|id| id.starts_with(LOOK_ESCALATED_ID));
                let row = format!("[ACT]{escalated_clause}{unknown}");
                return Some(Group { what: "tick", project, direct_seat: None, row, ids });
            }
            ids.push(format!("{ROW_ID}{marker}"));
            let only_idle = pairs.is_empty() && hand.is_empty();
            let idle = if idle.is_empty() { String::new() } else {
                format!(" Free helper places and no row to take: {}. Name 2 or 3 rows for it; test cuts, reads and sweeps fit it.", idle.join("; "))
            };
            let row = if only_idle && (!idle.is_empty() || !briefs_clause.is_empty() || !escalated_clause.is_empty()) {
                format!("[ACT] run next:{fin}{idle}{briefs_clause}{escalated_clause}{moved}{unknown}")
            } else {
                format!("[ACT] run next (hourly):{fin}{pairs} {helpers}.{hand}{idle}{briefs_clause}{escalated_clause}{moved}{unknown} Read `fleet plan`.{pool_tail}")
            };
            Some(Group { what: "tick", project, direct_seat: None, row, ids })
        }).chain(brief_rows).chain(look_groups).collect();
        if rows_out.is_empty() {
            return Err(quiet(&unread));
        }
        Ok(rows_out)
    }

    #[allow(clippy::too_many_arguments)]
    fn needs_brief_lines(
        &self,
        s: &Settings,
        at: f64,
        seats: &[SeatRoom],
        register: Option<&BTreeMap<String, crate::capacity::Seat>>,
        held: &[Value],
        recent: &BTreeSet<String>,
        finished: &fleetd_tasks::finished::Finished,
    ) -> Vec<(String, Option<String>, String, String)> {
        let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
        if tier_words.is_empty() {
            return Vec::new();
        }
        let grace_h = fleetd_tasks::brief::DEFAULT_GRACE_H;
        let mut fams: BTreeMap<String, String> = BTreeMap::new();
        for seat in seats {
            if let Some(fam) = seat.family.as_deref() {
                fams.insert(seat.name.to_ascii_lowercase(), fam.to_owned());
            }
        }
        if let Some(reg) = register {
            for (name, seat) in reg {
                if let Ok(fam) = seat.family.as_deref() {
                    fams.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
                }
            }
        }
        struct BriefNeed<'a> {
            map: &'a Map<String, Value>,
            owner: &'a str,
            age_s: f64,
            missing: Vec<&'static str>,
            self_brief_ignored: bool,
        }
        let mut brief_cache = fleetd_tasks::brief::PassCache::from_families(
            fams.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        );
        let mut candidates: Vec<BriefNeed<'_>> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        for row in held {
            let Some(map) = row.as_object() else { continue };
            if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
                continue;
            }
            let Some(who) = owner(row) else { continue };
            let Some(fam) = fams.get(&who.to_ascii_lowercase()) else { continue };
            if seats.iter().any(|seat| seat.name.eq_ignore_ascii_case(who) && seat.live != Some(true)) {
                continue;
            }
            if fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) != fleetd_tasks::brief::Policy::Brief {
                continue;
            }
            let id = row_id(row);
            if id.is_empty() || recent.contains(&format!("{BRIEF_ID}{id}")) || no_work_now(map, at) {
                continue;
            }
            let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
                &self.root,
                map,
                Some(fam),
                &tier_words,
                grace_h,
                at,
                finished,
                &mut brief_cache,
            );
            let (missing, age_s) = match verdict {
                fleetd_tasks::brief::GateVerdict::Allow => continue,
                fleetd_tasks::brief::GateVerdict::Stop { missing, age_s }
                | fleetd_tasks::brief::GateVerdict::Grace { missing, age_s, .. } => (missing, age_s),
            };
            if age_s < fleetd_tasks::brief::BRIEF_LIST_MIN_AGE_S {
                continue;
            }
            ids.push(id.to_owned());
            candidates.push(BriefNeed { map, owner: who, age_s, missing, self_brief_ignored: check.self_brief_ignored });
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let makers = self.reads.makers.as_ref().map(|f| fleetd_bones::clock::note_spent("makers", || f(&ids))).unwrap_or_default();
        candidates.sort_by(|a, b| b.age_s.total_cmp(&a.age_s));
        candidates
            .into_iter()
            .map(|BriefNeed { map, owner: who, age_s, missing, self_brief_ignored }| {
                let id = map.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                let project = crate::rowmove::row_project(&Value::Object(map.clone())).map(str::to_owned);
                let lead = project
                    .as_deref()
                    .and_then(|p| self.recipient(s, Some(p), at).ok());
                let maker = makers.get(&id).map(String::as_str).or_else(|| {
                    (map.get("ev").and_then(Value::as_str) == Some("add"))
                        .then(|| map.get("by").and_then(Value::as_str))
                        .flatten()
                });
                let maker_fam = maker.and_then(|m| fams.get(&m.to_ascii_lowercase())).map(String::as_str);
                let owed = fleetd_tasks::brief::owed_by(maker, lead.as_deref(), maker_fam, &tier_words, who);
                let age = fleetd_tasks::brief::format_age(age_s);
                let self_note = if self_brief_ignored {
                    " (self-written brief lines ignored until a stronger seat answers)"
                } else {
                    ""
                };
                let line = format!("{id} ({who}, owed by {owed}, {age}; missing: {}){self_note}", missing.join(", "));
                (id, project, owed, line)
            })
            .collect()
    }

    /// The one clock of empty places (`kept.starved`): since when a place of each live seat has stood empty beside a
    /// ready row, or, for an always-on seat, with none. -> (the line for each always-on seat whose lead is due to be
    /// told it has free places and no row of its project, the seats a pair may name). A seat whose places or carried
    /// rows do not read is in neither.
    #[allow(clippy::too_many_arguments)] // the clock, the seats and their register, the judge, the two reads, what to leave out and the lineage
    fn place_clock(&mut self, s: &Settings, at: f64, (seats, register): (&[SeatRoom], &BTreeMap<String, crate::capacity::Seat>),
                   clear: &crate::rowmove::Clear, held: &[Value], queued: Option<&[Value]>,
                   closing: &BTreeSet<String>, aliases: &BTreeMap<String, String>, carried: &CarriedMap)
                   -> (Vec<(String, String, String)>, BTreeSet<String>) {
        let after = self.starved_after_s;
        let again = 21_600.0_f64;
        self.kept.asked.retain(|_, when| at - *when < again);
        let tier = teammate_families();
        let projects = s.words("runnext.projects");
        let plan = s.text("runnext.plan_project");
        // Who a pair would name with no cap on how many go in one row, a peer's hand-off counted.
        let paired: BTreeSet<String> = match_pairs(seats, Some(held), queued, s, clear, usize::MAX, at, closing, aliases, carried)
            .pairs.into_iter().map(|p| p.seat).collect();
        let mut clock = BTreeMap::new();
        let mut may_pair = BTreeSet::new();
        let mut due = Vec::new();
        for seat in seats {
            if seat.live != Some(true) || seat.no_offers || seat.room.unwrap_or_default() <= 0
                || matches!(carried.get(&seat.name), Some(CarriedRead::Unread(_))) {
                continue;
            }
            // Asked alone too: another seat may have taken the last shared row above.
            let holds_ready = paired.contains(&seat.name)
                || !match_pairs(std::slice::from_ref(seat), Some(held), queued, s, clear, 1, at, closing, aliases, carried).pairs.is_empty();
            if holds_ready {
                let mark = format!("{READY}{}", seat.name);
                let since = self.kept.starved.get(&mark).copied().unwrap_or(at);
                clock.insert(mark, since);
                if at - since >= self.pair_empty_s {
                    may_pair.insert(seat.name.clone());
                }
                continue;
            }
            let project = seat.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
            let idle = after > 0.0 && project.is_some_and(|p| projects.is_empty() || projects.iter().any(|w| w == p))
                && !project.is_some_and(|p| fleetd_tasks::health::quiet(&self.root, p, at))
                && always_on(&tier, seat);
            let Some(project) = project.filter(|_| idle) else { continue };
            // The queued rows unread: no seat is newly called empty-handed, and no clock is lost.
            if queued.is_none() {
                if let Some(since) = self.kept.starved.get(&seat.name) {
                    clock.insert(seat.name.clone(), *since);
                }
                continue;
            }
            let since = self.kept.starved.get(&seat.name).copied().unwrap_or(at);
            clock.insert(seat.name.clone(), since);
            if at - since < after || self.kept.asked.contains_key(&seat.name) {
                continue;
            }
            let group = Some(project).filter(|p| *p != plan.trim());
            let lead_nonlive = |lead: &str| seats.iter().any(|x| x.name == lead && x.live == Some(false));
            if self.recipient(s, group, at).is_ok_and(|lead| lead != seat.name && !lead_nonlive(&lead) && !held_off(&self.root, s, register, &lead, at)) {
                due.push(Starved { seat: seat.name.clone(), project: project.to_owned(), places: seat.room.unwrap_or_default(), since });
            }
        }
        self.kept.starved = clock;
        if due.is_empty() {
            return (Vec::new(), may_pair);
        }
        let finished = self.last_finished(&due);
        let lines = due.into_iter().map(|d| {
            let since = fleetd_infra::time::UtcTimestamp::from_unix_parts(d.since as i64, 0)
                .map_or_else(|| "unread".to_owned(), |t| t.format_utc_seconds());
            let last = finished.get(&d.seat).map_or_else(String::new, |(_, row)| format!("; last finished {row}"));
            let line = format!("{} has {} helper places free and no ready row of {} since {since} ({:.0} min){last}",
                               d.seat, d.places, d.project, (at - d.since) / 60.0);
            (d.seat, d.project, line)
        }).collect();
        (lines, may_pair)
    }

    /// Each due seat's latest closed row, as (closed at, "id title"); empty when the rows do not read.
    fn last_finished(&self, due: &[Starved]) -> BTreeMap<String, (f64, String)> {
        let mine = |row: &Map<String, Value>| {
            fleetd_tasks::record::work_status(row) == Some("closed")
                && due.iter().any(|d| d.seat == fleetd_tasks::record::owner_of(row))
        };
        let rows = self.reads.rows.as_ref().and_then(|read| read(&|pick| pick(&mine)).ok()).unwrap_or_default();
        let mut out: BTreeMap<String, (f64, String)> = BTreeMap::new();
        for row in &rows {
            let (Some(who), Some(at)) = (owner(row), row["closed"]["at"].as_f64()) else { continue };
            if out.get(who).is_none_or(|(best, _)| *best < at) {
                let title: String = row["title"].as_str().unwrap_or_default().chars().take(60).collect();
                out.insert(who.to_owned(), (at, format!("{} {title}", row_id(row))));
            }
        }
        out
    }

    /// An explicit tick seat stays pinned. Otherwise tell the project's stand-in when it has one.
    fn recipient(&self, s: &Settings, group: Option<&str>, at: f64) -> Result<String, String> {
        let lead_of = self.reads.lead_of.as_ref();
        match group {
            Some(p) => lead_of.ok_or_else(|| format!("{p} dropped: no project registry, so no lead to tell"))?(p)
                .map(|lead| fleetd_seats::team::instead(&self.root, p, lead, at))
                .map_err(|w| format!("{p} dropped: {w}")),
            None => match s.text("runnext.tick_seat") {
                seat if !seat.is_empty() => Ok(seat),
                _ => {
                    let plan = s.text("runnext.plan_project");
                    lead_of.ok_or_else(|| format!("no project registry, so no lead of {plan} to tell"))?(&plan)
                        .map(|lead| fleetd_seats::team::instead(&self.root, &plan, lead, at))
                        .map_err(|w| format!("no lead ({w}) and no home-room fallback post is available in fleet 0.1 yet"))
                }
            },
        }
    }

    /// Row id to stale flag or read error: each project's cited paths are read against its own trunk, once a project.
    fn stale_targets(&self, s: &Settings, pairs: &[Pair]) -> BTreeMap<String, Result<String, String>> {
        let plan = s.text("runnext.plan_project");
        let mut by_project: BTreeMap<Option<&str>, Vec<&Pair>> = BTreeMap::new();
        for pair in pairs.iter().filter(|p| !p.cites.is_empty()) {
            let Some(project) = pair.project.as_deref() else { continue };
            by_project.entry((project != plan.trim()).then_some(project)).or_default().push(pair);
        }
        let mut out = BTreeMap::new();
        for (project, read) in by_project {
            let paths: Vec<String> = read.iter().flat_map(|p| p.cites.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
            let cited = match self.reads.trunk.as_ref().map(|t| fleetd_bones::clock::note_spent("trunk", || t(project, &paths)))
                .unwrap_or_else(|| Err("no trunk read is bound".to_owned())) {
                Ok(cited) => cited,
                Err(why) => {
                    out.extend(read.into_iter().map(|p| (p.id.clone(), Err(format!("cited paths UNKNOWN ({why})")))));
                    continue;
                }
            };
            out.extend(read.into_iter().filter_map(|p| {
                let absent = p.cites.iter().filter(|c| !cited.present.contains(*c)).count();
                let noun = if p.cites.len() == 1 { "cited path" } else { "cited paths" };
                (absent > 0).then(|| (p.id.clone(), Ok(format!("stale target: {absent} of {} {noun} absent at {}", p.cites.len(), cited.at))))
            }));
        }
        out
    }

    fn send(&self, s: &Settings, groups: &[Group], at: f64) -> (Vec<String>, u64, u64, (bool, String), bool) {
        let mut said: Vec<String> = Vec::new();
        let mut sent_any = false;
        let mut told: Vec<String> = Vec::new();
        let mut attempted = 0u64;
        let mut delivered = 0u64;
        let mut dropped = 0u64;
        let mut forgotten_dropped = 0u64;
        let mut refused = 0u64;
        for group in groups {
            let seat = match &group.direct_seat {
                Some(seat) => seat.clone(),
                None => match self.recipient(s, group.project.as_deref(), at) {
                    Ok(seat) => seat,
                    Err(why) => {
                        dropped += 1;
                        let kept = group.project.as_deref()
                            .and_then(|p| self.reads.forgotten.as_ref().map(|f| f(p)))
                            .and_then(|r| r.ok());
                        if kept == Some(true) {
                            forgotten_dropped += 1;
                            let p = group.project.as_deref().unwrap_or_default();
                            said.push(format!("{why}; {p} is in the registry only as forgotten, its rows stay owed to whoever ends them"));
                        } else {
                            said.push(why);
                        }
                        continue;
                    }
                },
            };
            let key = match (&group.direct_seat, &group.project) {
                (Some(s_name), _) => format!("plan-lead-{}@{}#{s_name}", group.what, at as i64),
                (None, Some(p)) => format!("plan-lead-tick@{}:{p}", at as i64),
                (None, None) => format!("plan-lead-tick@{}", at as i64),
            };
            attempted += 1;
            match self.reads.tell.as_ref().map_or_else(|| Err("no delivery is bound".to_owned()), |t| t(&seat, &group.row, &key)) {
                Ok(()) => {
                    delivered += 1;
                    sent_any = true;
                    told.extend(group.ids.iter().cloned());
                    said.push(format!("told {seat}"));
                }
                Err(e) => {
                    refused += 1;
                    said.push(format!("the DM to {seat} was refused: {e}"));
                }
            }
        }
        let forgotten_only = !sent_any && refused == 0 && dropped > 0 && dropped == forgotten_dropped;
        (told, attempted, delivered, (sent_any, said.join("; ")), forgotten_only)
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let (s, settings_spent) = fleetd_bones::clock::Spent::of(|| Settings::load(&self.root));
        if let Some(bytes) = settings_spent.read {
            ctx.note_read("settings_load", bytes);
        }
        let s = match s {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());

        // wake_in replaces the one deadline. An early task.freed borrows only the time left;
        // a coincident event must do the full check unless the saved send still bars it.
        let cooldown = self.cooldown(&s, now).map(|(_, due)| due);
        let pending = self.next_check.filter(|due| *due > now);
        let filtered = ctx.trigger.starts_with("event:") && (pending.is_some() || cooldown.is_some());
        let polled = if filtered {
            let freed: BTreeSet<String> = ctx.events().iter().map(|e| e.key.clone()).collect();
            fleetd_tasks::resident::lanefill::with_pass_scope(|| self.poll_event(&s, now, &freed))
        } else {
            self.poll(&s, now)
        };
        ctx.cases(self.last_cases.0, self.last_cases.1);
        // A filtered send can set `sent` during restart cooldown. Keep checking by the minute
        // until the saved deadline, not a whole period after that filtered send.
        let due = pending.filter(|_| filtered).unwrap_or_else(|| {
            cooldown.map_or_else(|| now + self.every_s(&s), |end| end.min(now + 60.0))
        });
        self.next_check = Some(due);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs((due - now).min(86_400.0)));
        if filtered {
            return if polled == Some(true) { Outcome::Changed } else { Outcome::Unchanged };
        }
        match (polled, &self.last) {
            (Some(true), _) => Outcome::Changed,
            (Some(false), Some((_, why))) if self.forgotten_noted => Outcome::Unchanged,
            (Some(false), Some((_, why))) => Outcome::Failed(why.clone()),
            _ => Outcome::Unchanged,
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn unset_plan_project_skips_cleanly_once_and_set_project_sends() {
        let dir = std::env::temp_dir().join(format!("g5-planlead-unset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Default settings: runnext.plan_project="" and runnext.tick_seat=""
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let told_c = told.clone();
        let mut tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|proj| Ok(format!("{proj}-lead")))),
            tell: Some(Arc::new(move |seat, _row, _key| {
                told_c.lock().unwrap().push(seat.to_owned());
                Ok(())
            })),
            // One live seat with a free place holding one open row, so a pair is nameable once the pass is configured.
            seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                {"name": "seat-free", "project": "alpha", "room": 2, "running": 1, "cap": 3, "live": true}]}))),
            rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                    [json!({"id": "task/1", "owner": "seat-free", "status": "open", "title": "held", "project": "alpha"})]
                        .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                }))
            })),
            ..Reads::default()
        });
        tick.first_tick_s = 0.0;
        tick.pair_empty_s = 0.0;
        assert_eq!(tick.poll(&s, 1000.0), None, "unset plan_project must skip cleanly (not fail)");
        assert!(tick.skipped_unset_said);
        assert!(tick.last.as_ref().unwrap().1.contains("runnext.plan_project"));
        assert_eq!(tick.every_s(&s), 3600.0, "unset skip backs off to hourly tick_s");
        assert_eq!(tick.poll(&s, 4600.0), None);
        assert!(told.lock().unwrap().is_empty());

        // Configured plan_project sends to the project's lead and clears the skip latch.
        std::fs::write(
            dir.join(crate::settings::OVERRIDES),
            json!({"runnext.plan_project": "alpha"}).to_string(),
        )
        .unwrap();
        let s2 = Settings::load(&dir).unwrap();
        assert_eq!(tick.poll(&s2, 8200.0), Some(true));
        assert!(!tick.skipped_unset_said);
        assert_eq!(told.lock().unwrap().as_slice(), &["alpha-lead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether `row` names `seat` as a whole word (seat names are [A-Za-z0-9_-] runs), not as part of a path or hash.
    fn names_seat(row: &str, seat: &str) -> bool {
        row.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).any(|t| t == seat)
    }

    #[test]
    fn runnext_offers_go_to_each_projects_own_lead() {
        // The dir name holds "b1" on purpose: a row quotes its capacity record's path, so a substring check for a seat
        // name reads that path as the seat. Seats match as tokens.
        let dir = std::env::temp_dir().join(format!("g5-planlead-proj-xb1x-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::settings::OVERRIDES),
            json!({"runnext.tick_s": 3600, "runnext.plan_project": "alpha"}).to_string()).unwrap();
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let fail_beta = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reads = |told: &std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
                     fail_beta: &std::sync::Arc<std::sync::atomic::AtomicBool>| -> Reads {
            let told = told.clone();
            let fail_beta = fail_beta.clone();
            Reads {
                lead_of: Some(Arc::new(move |project: &str| match project {
                    "alpha" => Ok("alpha-lead".to_owned()),
                    "beta" if !fail_beta.load(std::sync::atomic::Ordering::Relaxed) => Ok("beta-lead".to_owned()),
                    _ => Err(format!("project {project} has no authored team")),
                })),
                tell: Some(Arc::new(move |seat: &str, row: &str, _key: &str| {
                    told.lock().unwrap().push((seat.to_owned(), row.to_owned()));
                    Ok(())
                })),
                // One free live seat per project, each holding one ready open row.
                seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                    {"name": "a1", "project": "alpha", "room": 2, "running": 1, "cap": 3, "live": true},
                    {"name": "b1", "project": "beta", "room": 2, "running": 0, "cap": 2, "live": true}]}))),
                rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                    Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                        [json!({"id": "task/1", "owner": "a1", "status": "open", "title": "alpha held", "project": "alpha"}),
                         json!({"id": "task/2", "owner": "b1", "status": "open", "title": "beta held", "project": "beta"})]
                            .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                    }))
                })),
                ..Reads::default()
            }
        };
        let mut tick = Tick::new(&dir, reads(&told, &fail_beta));
        tick.first_tick_s = 0.0;
        tick.pair_empty_s = 0.0;
        assert_eq!(tick.poll(&s, 1000.0), Some(true));
        {
            let dms = told.lock().unwrap();
            let alpha = dms.iter().find(|(to, _)| to == "alpha-lead").expect("alpha-lead is told");
            assert!(alpha.1.contains("a1 <- task/1"), "alpha's row names a1: {}", alpha.1);
            assert!(!names_seat(&alpha.1, "b1"), "alpha's row never names beta's seat: {}", alpha.1);
            let beta = dms.iter().find(|(to, _)| to == "beta-lead").expect("beta-lead is told its own project's row");
            assert!(beta.1.contains("b1 <- task/2"), "beta's row names b1: {}", beta.1);
            assert!(!names_seat(&beta.1, "a1"), "beta's row never names alpha's seat: {}", beta.1);
        }
        // beta's lead unresolvable: its group is dropped from every row, its why in `last`, never folded into alpha's.
        fail_beta.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        let mut tick = Tick::new(&dir, reads(&told, &fail_beta));
        tick.first_tick_s = 0.0;
        tick.pair_empty_s = 0.0;
        let before = told.lock().unwrap().len();
        assert_eq!(tick.poll(&s, 2000.0), Some(true), "alpha's group still goes out");
        {
            let dms = told.lock().unwrap();
            assert!(dms[before..].iter().all(|(_, row)| !names_seat(row, "b1")),
                "no DM names beta's seat once its lead is unread: {:?}", &dms[before..]);
            let alpha = dms[before..].iter().find(|(to, _)| to == "alpha-lead").expect("alpha-lead still told");
            assert!(alpha.1.contains("a1 <- task/1"), "{}", alpha.1);
        }
        let last = tick.last.as_ref().unwrap().1.clone();
        assert!(last.contains("beta") && last.contains("no authored team"), "the drop's why is in last: {last}");
        let beta_only = |forgotten: Forgotten| -> Reads {
            Reads {
                lead_of: Some(Arc::new(|project: &str| Err(format!("project {project} is not in the registry")))),
                tell: Some(Arc::new(|_seat, _row, _key| Ok(()))),
                seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                    {"name": "b1", "project": "beta", "room": 2, "running": 0, "cap": 2, "live": true}]}))),
                rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                    Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                        [json!({"id": "task/2", "owner": "b1", "status": "open", "title": "beta held", "project": "beta"})]
                            .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                    }))
                })),
                forgotten: Some(forgotten),
                ..Reads::default()
            }
        };
        let forgotten_true: Forgotten = Arc::new(|p| Ok(p == "beta"));
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        let mut kept_tick = Tick::new(&dir, beta_only(Arc::clone(&forgotten_true)));
        kept_tick.first_tick_s = 0.0;
        kept_tick.pair_empty_s = 0.0;
        assert_eq!(kept_tick.poll(&s, 3000.0), Some(false), "a forgotten project's drop sends no row");
        let note = kept_tick.last.as_ref().unwrap().1.clone();
        assert!(note.contains("beta") && note.contains("is in the registry only as forgotten"), "the forgotten drop is a note: {note}");
        assert!(kept_tick.forgotten_noted, "the pass is a note, not a failure");
        let forgotten_false: Forgotten = Arc::new(|_| Ok(false));
        let mut unknown_tick = Tick::new(&dir, beta_only(forgotten_false));
        unknown_tick.first_tick_s = 0.0;
        unknown_tick.pair_empty_s = 0.0;
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        assert_eq!(unknown_tick.poll(&s, 4000.0), Some(false));
        assert!(!unknown_tick.forgotten_noted, "a project neither listed nor forgotten stays a failure as before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier_fill_skips_unbriefed_and_floor_alarm_pages_once() {
        let dir = std::env::temp_dir().join(format!("g5-15046-lead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&dir, now - 10.0);
        let qwen = SeatRoom {
            name: "worker-q".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("qwen4".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let unbriefed = json!({
            "id": "task/9201", "kind": "task", "state": "open", "project": "project-a",
            "title": "Unbriefed job", "next": "fix it", "criteria": ["done"], "refs": ["rust/crates/foo/src/a.rs"],
            "created": now - 600.0, "due": now + 3600.0
        });
        let briefed = json!({
            "id": "task/9202", "kind": "task", "state": "open", "project": "project-a",
            "title": "Briefed job for parser", "next": "patch parser", "criteria": ["done"], "refs": ["rust/crates/foo/src/a.rs:10"],
            "created": now, "due": now + 7200.0,
            "comments": [{"by": "lead-a", "text": "wrong: hangs\ncause: rust/crates/foo/src/a.rs:10\nkeep: keep error codes\ntest: fab test --crate foo\nask: if format differs"}]
        });
        let m = match_pairs(std::slice::from_ref(&qwen), None, Some(&[unbriefed.clone(), briefed]), &s, &clear, 2, now + 5.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m.pairs.len(), 1);
        assert_eq!(m.pairs[0].id, "task/9202", "unbriefed task/9201 skipped on tier 2 qwen4");

        let no_brief = fleetd_tasks::brief::BriefCheck {
            read_only: false, has_wrong: false, has_cause_file_line: false, has_input_path: false,
            has_must_not_change: false, has_test_or_cmd: false, has_when_to_ask: false, has_draft_test: false,
            has_same_shape: false, self_brief_ignored: false,
        };
        fleetd_tasks::brief::record_code_start(&dir, now, "worker-q", "qwen4", "project-a", "task/9201", &no_brief, true).unwrap();
        let told = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let told_c = Arc::clone(&told);
        let tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|_| Ok("lead-a".into()))),
            tell: Some(Arc::new(move |to, line, _| {
                told_c.lock().unwrap().push((to.to_owned(), line.to_owned()));
                Ok(())
            })),
            ..Reads::default()
        });
        let cured = |id: &str| json!({"id": id, "kind": "task", "state": "open", "project": "project-a", "owner": "worker-q",
            "next": "cured on main by d88a8fb9c63: the pin now reads null", "criteria": ["green on main"], "created": now});
        let mut waits = cured("task/26302");
        waits["after"] = json!(["live:d88a8fb9c632dca79e51d5f7b3b049b3c1992ddc"]);
        let mut open = cured("task/9203");
        open["id"] = json!("task/9203");
        let mut unbriefed_held = unbriefed.clone();
        unbriefed_held["owner"] = json!("worker-q");
        let asked = Tick::new(&dir, Reads::default()).needs_brief_lines(&s, now + 5.0, std::slice::from_ref(&qwen), None,
            &[waits, open, unbriefed_held], &BTreeSet::new(), &fleetd_tasks::finished::Finished::empty(&dir, now + 5.0));
        assert_eq!(asked.iter().map(|(id, ..)| id.as_str()).collect::<Vec<_>>(), ["task/9201"], "a cured row is asked no brief");

        tick.check_tier_brief_floor(&s, now + 10.0);
        tick.check_tier_brief_floor(&s, now + 20.0);
        let dms = told.lock().unwrap();
        assert_eq!(dms.len(), 1, "below-80% floor alarm fires once per day: {dms:?}");
        assert!(dms[0].1.contains("under 80%"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_next_surfaces_oldest_look_owed_first_for_another_family() {
        let dir = std::env::temp_dir().join(format!("g5-15459-look-next-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let same_fam = SeatRoom {
            name: "peer-gem".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("gemini".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let codex_fam = SeatRoom {
            name: "rev-codex".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("codex".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let other_fam = SeatRoom {
            name: "rev-claude".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("claude".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let mk_owed = |id: &str, at: f64| json!({
            "id": id, "kind": "task", "state": "done", "project": "project-a", "title": id,
            "closed": {"look": {"state": "ended, look owed", "by": "seat-gem", "family": "gemini", "at": at, "due_by": at + 86_400.0}}
        });
        let open_row = json!({"id": "task/9300", "kind": "task", "state": "open", "owner": "rev-claude", "project": "project-a", "title": "open", "created": now, "due": now + 3600.0});
        let looks = [mk_owed("task/9302", now - 100.0), mk_owed("task/9301", now - 500.0)];
        let m_same = match_pairs_with_looks(&[same_fam], Some(&[]), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_same.look_pairs.is_empty(), "same-family seat must not be paired for look owed: {:?}", m_same.look_pairs);
        let m_codex = match_pairs_with_looks(&[codex_fam], Some(&[]), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_codex.look_pairs.is_empty(), "codex must get no look owed: {:?}", m_codex.look_pairs);
        let m_other = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_other.pairs.len(), 1);
        assert_eq!(m_other.pairs[0].id, "task/9300", "lead run-next keeps open work without looks: {:?}", m_other.pairs);
        assert_eq!(m_other.look_pairs[0].id, "task/9301", "oldest look-owed row must come first for another family: {:?}", m_other.look_pairs);
        assert_eq!(m_other.look_pairs[0].closer, "seat-gem", "must name closer from slimmed look.by: {:?}", m_other.look_pairs[0]);
        let p1 = json!({"id": "task/9309", "kind": "task", "state": "open", "owner": "rev-claude", "project": "project-a", "priority": "P1", "title": "urgent", "created": now, "due": now + 3600.0});
        let m_p1 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&p1)), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_p1.pairs[0].id, "task/9309");
        assert_eq!(m_p1.look_pairs[0].id, "task/9301");
        let ev = "waits for next real account switch";
        let ev_row = json!({"id": "task/9310", "kind": "task", "state": "done", "project": "project-a", "title": "switch",
            "closed": {"by": "seat-gem", "at": now, "look": {"state": "ended, look owed", "by": "seat-gem", "family": "gemini", "at": now, "due_by": now + 30.0 * 86_400.0, "look_event": ev}}});
        // Event-waiting row must NEVER be paired before "EVENT CAME: ..." or closer SEEN:.
        let m_29 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_row), &s, &clear, 2, now + 29.0 * 86_400.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_29.pairs.len() == 1 && m_29.pairs[0].id == "task/9300" && m_29.look_pairs.is_empty(), "{:?}", m_29.look_pairs);
        let mut ev_came = ev_row.clone();
        ev_came["comments"] = json!([{"by": "seat-gem", "at": now + 100.0, "text": "note\nevent came: switched to acct2"}]);
        let m_came = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_came), &s, &clear, 2, now + 200.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_came.look_pairs[0].id == "task/9310" && m_came.look_pairs[0].event.as_deref() == Some(ev), "{:?}", m_came.look_pairs);
        let mut ev_seen = ev_row.clone();
        ev_seen["comments"] = json!([{"by": "seat-gem", "at": now + 100.0, "text": "SEEN: I ran `fleet q switch`, it said \"wall rest ended\""}]);
        let m_seen = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_seen), &s, &clear, 2, now + 200.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_seen.look_pairs[0].id, "task/9310", "ending agent SEEN unlocks look pairing: {:?}", m_seen.look_pairs);
        let m_30 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(&[]), Some(&[]), std::slice::from_ref(&ev_row), &s, &clear, 2, now + 30.0 * 86_400.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_30.look_pairs.is_empty(), "{:?}", m_30.look_pairs);
        let mut prose = mk_owed("task/9311", now - 60.0);
        prose["comments"] = json!([{"by": "seat-gem", "at": now - 50.0, "text": "SEEN: I ran `fleet seat stop fleet-x` and `systemctl restart fleetd`"}]);
        assert!(extract_look_info(&prose).command.is_none() && !extract_look_info(&prose).qwen_devin_runnable);
        let mut explicit = mk_owed("task/9312", now - 60.0);
        explicit["look"] = json!("question stack");
        let ei = extract_look_info(&explicit);
        assert!(ei.command.as_deref() == Some("`fleet q stack`") && ei.qwen_devin_runnable);
        let mut moment = mk_owed("task/9313", now - 60.0);
        moment["look"] = json!("question idle-seat");
        moment["look_must"] = json!("seat idle now");
        let m_info = extract_look_info(&moment);
        assert!(m_info.command.as_deref() == Some("`fleet q idle-seat` (must hold \"seat idle now\")"), "{:?}", m_info.command);
        let mut by_name = moment.clone();
        by_name["look_must"] = json!("fleet-demotc-qwen-2");
        assert!(extract_look_info(&by_name).command.is_none(), "a must that is a seat's name proves the clock, not the work");
        // (2)(3)(4)(5)(6) Per-seat cap, single-seat retry/escalation, fail-closed full_rows & state, look settings.
        std::fs::write(dir.join(crate::settings::OVERRIDES), json!({"runnext.plan_project": "project-a"}).to_string()).unwrap();
        let sl = Settings::load(&dir).unwrap();
        let t1 = BTreeMap::from([("task/9301".into(), LookTry { last_at: now - 10.0, seats: vec!["rev-claude".into()], escalated: false })]);
        let f = std::slice::from_ref(&other_fam);
        let (e, b) = (BTreeSet::new(), BTreeMap::new());
        assert!(match_pairs_with_looks_and_tries(f, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now, &e, &e, &t1, None, &b, &Default::default(), None).look_pairs.is_empty());
        let again = match_pairs_with_looks_and_tries(f, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now + 10_800.0, &e, &e, &t1, None, &b, &Default::default(), None);
        let asked = |m: &Match| m.look_pairs.iter().map(|p| (p.seat.clone(), p.id.clone())).collect::<Vec<_>>();
        assert_eq!(asked(&again), [("rev-claude".into(), "task/9301".into())], "a try with no answer does not use up the only agent");
        let two = [other_fam.clone(), SeatRoom { name: "peer-claude".into(), ..other_fam.clone() }];
        let next = match_pairs_with_looks_and_tries(&two, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now + 10_800.0, &e, &e, &t1, None, &b, &Default::default(), None);
        assert_eq!(asked(&next), [("peer-claude".into(), "task/9301".into())], "another agent comes first");
        // Three looks left unanswered past the repeat time do not shut the agent's door: with one try no longer the end, they would forever.
        let stale: BTreeMap<String, LookTry> = ["task/1", "task/2", "task/3"].into_iter()
            .map(|id| (id.into(), LookTry { last_at: now - 11_000.0, seats: vec!["rev-claude".into()], escalated: false })).collect();
        let fresh = match_pairs_with_looks_and_tries(f, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now, &e, &e, &stale, None, &b, &Default::default(), None);
        assert_eq!(fresh.look_pairs.len(), 1, "an unanswered look past the repeat time holds no place");
        let told = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let tc = Arc::clone(&told);
        let mut tk = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|_| Ok("lead-a".into()))),
            tell: Some(Arc::new(move |to, r, _| { tc.lock().unwrap().push((to.into(), r.into())); Ok(()) })),
            seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [{"name": "rev-claude", "project": "project-a", "room": 1, "running": 0, "cap": 2, "live": true, "family": "claude"}]}))),
            rows: Some(Arc::new(move |sel| Ok(sel(&|k| [mk_owed("task/9301", now - 500.0)].into_iter().filter(|r| r.as_object().is_some_and(k)).collect())))),
            full_rows: Some(Arc::new(|_| Err("io".into()))),
            ..Reads::default()
        });
        tk.first_tick_s = 0.0;
        tk.pair_empty_s = 0.0;
        assert!(tk.poll(&sl, now).is_none() && told.lock().unwrap().is_empty() && tk.last.as_ref().unwrap().1.contains("look full rows UNKNOWN"));
        tk.kept.look_tries.insert("task/9301".into(), LookTry { last_at: now - 11_000.0, seats: vec!["rev-claude".into()], escalated: false });
        let row = mk_owed("task/9301", now - 500.0);
        tk.reads.full_rows = Some(Arc::new(move |_| Ok([("task/9301".to_owned(), row.clone())].into_iter().collect())));
        let free = tk.reads.seats.replace(Arc::new(|_| json!({"state": "ok", "seats": [{"name": "rev-claude", "project": "project-a", "room": 0, "running": 2, "cap": 2, "live": true, "family": "claude"}]})));
        assert!(tk.poll(&sl, now + 5.0) != Some(true) && told.lock().unwrap().is_empty(), "one try does not end the search: {:?}", told.lock().unwrap());
        tk.reads.seats = free;
        assert!(tk.poll(&sl, now + 10.0) == Some(true) && told.lock().unwrap().iter().all(|(to, _)| to == "rev-claude"), "the agent is asked again, the lead not yet: {:?}", told.lock().unwrap());
        assert_eq!(tk.kept.look_tries["task/9301"].seats, ["rev-claude", "rev-claude"]);
        assert!(tk.poll(&sl, now + 11_000.0) == Some(true) && told.lock().unwrap().iter().any(|(to, r)| to == "lead-a" && r.contains("task/9301 (ended by") && r.contains("unanswered after 2 tries: rev-claude, rev-claude")));
        // On money (and logins, deletes, the owner's asks) the lead still hears after one try.
        let mut money = mk_owed("task/9301", now - 500.0);
        money["title"] = json!("the money page");
        tk.reads.full_rows = Some(Arc::new(move |_| Ok([("task/9301".to_owned(), money.clone())].into_iter().collect())));
        tk.kept.look_tries.insert("task/9301".into(), LookTry { last_at: now + 19_000.0, seats: vec!["rev-claude".into()], escalated: false });
        assert!(tk.poll(&sl, now + 30_000.0) == Some(true) && told.lock().unwrap().iter().any(|(to, r)| to == "lead-a" && r.contains("nobody free after 1 try")));
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join(".state/actors.json"), json!({"by_name": {"gem-old": "g", "claude-old": "c"},
            "actors": {"g": {"canonical_name": "seat-gem"}, "c": {"canonical_name": "rev-claude"}}}).to_string()).unwrap();
        let mut renamed = mk_owed("task/9301", now - 500.0);
        renamed["title"] = json!("the money page");
        renamed["closed"]["look"]["by"] = json!("gem-old");
        tk.reads.full_rows = Some(Arc::new(move |_| Ok([("task/9301".to_owned(), renamed.clone())].into_iter().collect())));
        tk.kept.look_tries.insert("task/9301".into(), LookTry { last_at: now + 49_000.0, seats: vec!["claude-old".into()], escalated: false });
        told.lock().unwrap().clear();
        assert_eq!(tk.poll(&sl, now + 60_000.0), Some(true));
        let said = told.lock().unwrap().iter().map(|(_, r)| r.clone()).collect::<Vec<_>>().join("\n");
        assert!(said.contains("task/9301 (ended by seat-gem; nobody free after 1 try: rev-claude)") && !said.contains("-old"), "{said}");
        let non_owner_prop = json!({
            "id": "task/9320", "kind": "task", "state": "open", "owner": "seat-qwen", "project": "project-a",
            "title": "non-owner prop", "ev": "comment", "by": "seat-qwen",
            "close_proposal": {"by": "seat-gem", "project": "project-a", "at": now - 20_000.0, "reason": "met", "hold_until": now + 86_400.0}
        });
        let legacy_prop = json!({
            "id": "task/9321", "kind": "task", "status": "open", "owner": "seat-gem", "project": "project-a",
            "title": "legacy prop",
            "close_proposal": {"by": "seat-gem", "project": "project-a", "at": now - 20_000.0, "reason": "met", "hold_until": now + 86_400.0}
        });
        let claude_prop = json!({
            "id": "task/9322", "kind": "task", "state": "open", "owner": "rev-claude", "project": "project-a",
            "title": "claude prop", "ev": "close_proposal", "by": "rev-claude",
            "close_proposal": {"by": "rev-claude", "project": "project-a", "at": now - 20_000.0, "reason": "met", "hold_until": now + 86_400.0}
        });
        let ca = close_asks(&[non_owner_prop.clone(), legacy_prop.clone(), claude_prop.clone()], &dir, &b);
        let ca_ids: Vec<&str> = ca.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ca_ids, ["task/9320", "task/9321", "task/9322"], "non-owner and legacy close_proposals must enter close_asks: {ca_ids:?}");
        let gem_worker = SeatRoom {
            name: "peer-gem".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("gemini".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let m_prop = match_pairs_with_looks_and_tries(&[gem_worker, other_fam.clone()], Some(&[]), Some(&[]), std::slice::from_ref(&claude_prop), &sl, &clear, 2, now, &e, &e, &BTreeMap::new(), None, &b, &Default::default(), None);
        assert_eq!(m_prop.look_pairs.len(), 1, "claude proposal must route to cross-family FirstRank seat when no non-claude expert exists: {:?}", m_prop.look_pairs);
        assert_eq!((m_prop.look_pairs[0].seat.as_str(), m_prop.look_pairs[0].id.as_str()), ("peer-gem", "task/9322"));
        let cp = claude_prop.clone();
        tk.reads.rows = Some(Arc::new(move |sel| Ok(sel(&|k| [cp.clone()].into_iter().filter(|r| r.as_object().is_some_and(k)).collect()))));
        tk.kept.look_tries.clear();
        tk.kept.last_sent = None;
        told.lock().unwrap().clear();
        assert_eq!(tk.poll(&sl, now), Some(true));
        assert!(told.lock().unwrap().iter().any(|(to, r)| to == "lead-a" && r.contains("task/9322") && r.contains("Looks now yours") && r.contains("fab task comment ID 'SEEN: I ran ")), "0-try proposal standing >= look_repeat_s with nobody eligible must escalate to lead: {:?}", told.lock().unwrap());
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join(".state/planlead.json"), "{cut").unwrap();
        let mut bad = Tick::new(&dir, Reads { tell: Some(Arc::new(|_, _, _| panic!("no send"))), ..Reads::default() });
        bad.first_tick_s = 0.0;
        bad.pair_empty_s = 0.0;
        assert!(read_state(&dir).is_err() && bad.poll(&sl, now) == Some(false) && std::fs::read_to_string(dir.join(".state/planlead.json")).unwrap() == "{cut");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
