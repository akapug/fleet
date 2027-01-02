
use crate::ackop_cache::{load_directive_acts, owner_matches, DirectiveActs};
use crate::address;
use crate::deliverable;
use crate::delivery;
use crate::names::{canonical, clip, recipient_matches, seat_label};
use crate::pending::{ack_acts, is_ask, recipients, record, Act, ASK_CLOSE};
use crate::post;
use crate::render::{ack_ids, launder, py_repr, truthy, Row, ID_SHOWN};
use crate::roster;
use crate::settings::Settings;
use crate::store::{dm_room, is_machine, now_ts, sign_row, slug, ChatStore, DM_PREFIX};
use crate::types::ChatRow;
use crate::wait::WakePlane;
use fleetd_infra::fs::{open_no_follow, read_regular};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const USAGE: &str = "usage: fleet chat ack <id> [<id> ...] [done|blocked] [--reply ROWID|--sha SHA|--task ID] [--note ...] [--seat S]  (a done on an [ACT] ask names its evidence; --note goes last, it takes the rest of the line)";
const RELAY_USAGE: &str =
    "usage: fleet chat ack <rel-id|owner-directive-id> done --sha SHA|--task ID|--reply TEXT | reopen | slug WORD";
const EVIDENCE: [(&str, &str); 3] = [("--reply", "reply"), ("--sha", "sha"), ("--task", "task")];
const DIRECTIVE_EVIDENCE: [&str; 3] = ["sha", "task", "reply"];
pub use fleetd_seats::foldswitch::{keeper_name, KEEPER_SUFFIX};

/// Result of settling an addressed row when an agent adds a reaction (`chat.react`).
pub(crate) struct ReactAck {
    pub acked: bool,
    pub note: Option<String>,
    pub warn: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AckAccess {
    Allowed,
    PrivateDm,
    Foreign(String),
    Unaddressed,
}

pub(crate) struct AckGate<'a> {
    store: &'a ChatStore,
    pub(crate) mine: Vec<String>,
    pub(crate) aliases: BTreeSet<String>,
    pub(crate) my_lanes: BTreeSet<String>,
    pub(crate) keys: BTreeMap<String, String>,
    pub(crate) roster_failed: bool,
}

impl<'a> AckGate<'a> {
    pub(crate) fn for_seat(store: &'a ChatStore, seat: &str) -> Self {
        let mine = mine_names(store, seat);
        let (known, roster_failed) = roster::roster_checked_shared(store);
        let now = crate::readop::now_epoch();
        let mut keys: BTreeMap<String, String> = known
            .keys()
            .filter_map(|k| canonical(k).map(|c| (c, k.clone())))
            .collect();
        for k in known.keys() {
            for old in roster::alias_names(k, &known, now) {
                if let Some(c) = canonical(&old) {
                    keys.entry(c).or_insert(old);
                }
            }
        }
        let aliases = roster::aliases_for(store, seat);
        for alias in &aliases {
            if let Some(c) = canonical(alias) {
                keys.entry(c).or_insert_with(|| alias.clone());
            }
        }
        let my_lanes: BTreeSet<String> = aliases.iter().map(|n| dm_room(n)).collect();
        Self { store, mine, aliases, my_lanes, keys, roster_failed }
    }

    pub(crate) fn check(&self, room: &str, m: &Row) -> AckAccess {
        let my_lane = room.starts_with(DM_PREFIX)
            && crate::readop::dm_lane_allowed_for(self.store, &self.my_lanes, room);
        if room.starts_with(DM_PREFIX)
            && !my_lane
            && !crate::readop::is_dm_sender(&self.aliases, m)
            && !crate::readop::is_dm_recipient(&self.aliases, m)
        {
            return AckAccess::PrivateDm;
        }
        let recips = recipients(m, &self.keys, false);
        if crate::pending::foreign(&recips, &self.mine) {
            let label = recips
                .iter()
                .map(|(_, shown)| seat_label(shown))
                .collect::<Vec<_>>()
                .join("/");
            return AckAccess::Foreign(label);
        }
        if recips.is_empty() {
            let lane_owned = my_lane
                && !truthy(m.get("dm"))
                && !(truthy(m.get("ack")) || truthy(m.get("react")) || truthy(m.get("ambient")));
            if !lane_owned {
                return AckAccess::Unaddressed;
            }
        }
        AckAccess::Allowed
    }

    pub(crate) fn allows(&self, room: &str, m: &Row) -> bool {
        self.check(room, m) == AckAccess::Allowed
    }
}

pub struct Acker<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
}

type Answer = (Vec<String>, Vec<String>, i64);

fn rstr<'a>(m: &'a Row, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn rstr_or<'a>(m: &'a Row, k: &str, d: &'a str) -> &'a str { rstr(m, k).unwrap_or(d) }
fn row_id(m: &Row) -> String { m.get("id").map(crate::render::py_str).unwrap_or_default() }
pub(crate) fn short_id(s: &str) -> String { s.chars().take(8).collect() }

fn err_ans(msg: impl Into<String>, usage: Option<&str>, rc: i64) -> Answer {
    let mut notes = vec![msg.into()];
    if let Some(u) = usage { notes.push(u.into()); }
    (Vec::new(), notes, rc)
}

fn push_skip(skipped: &mut Vec<Skip>, tid: String, kind: &'static str, label: String, private_dm: bool) {
    if !skipped.iter().any(|s| s.tid == tid) { skipped.push(Skip { tid, kind, label, private_dm }); }
}

/// `recut.led_names`: seats whose active recut has `lead_seat == seat` (excluding `seat` itself).
pub fn recut_led_names(global_dir: &Path, seat: &str) -> Vec<String> {
    let dir = fleetd_seats::foldswitch::record_dir(global_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in entries.flatten() {
        let fname = item.file_name().to_string_lossy().to_string();
        let Some(name) = fname.strip_suffix(".json") else {
            continue;
        };
        let Some(doc) = fleetd_seats::foldswitch::read(global_dir, name) else {
            continue;
        };
        if fleetd_seats::foldswitch::active(Some(&doc))
            && doc.get("lead_seat").and_then(Value::as_str) == Some(seat)
            && name != seat
        {
            out.push(name.to_string());
        }
    }
    out.sort();
    out
}

/// `recut.old_labels`: active led names plus `<seat>.keeper` when a recut record proves the move.
pub fn recut_old_labels(global_dir: &Path, seat: &str) -> Vec<String> {
    let mut names = recut_led_names(global_dir, seat);
    if fleetd_seats::foldswitch::read(global_dir, seat).is_some() {
        names.push(keeper_name(seat));
    }
    names
}

/// `ack._mine`: `seat` itself plus any recut old labels (`recut.old_labels`), read where the recut is written
/// (`<fleet global>/.state/recuts`, `ChatStore::fleet_global`), and every rename alias this seat owns.
pub fn mine_names(store: &ChatStore, seat: &str) -> Vec<String> {
    let scf = canonical(seat).unwrap_or_default();
    let base = if scf.is_empty() { seat } else { &scf };
    let mut out: Vec<String> = (!scf.is_empty()).then_some(scf.clone()).into_iter().collect();
    for n in recut_old_labels(store.fleet_global(), base) {
        if !n.is_empty() && !out.contains(&n) { out.push(n); }
    }
    for n in roster::seat_all_aliases(store, seat, crate::readop::now_epoch()) {
        if !n.is_empty() && !out.contains(&n) { out.push(n); }
    }
    out
}

use fleetd_infra::crypto::is_lower_hex_range as hexrun;

fn shape_ok(field: &str, v: &str) -> bool {
    match field {
        "reply" => hexrun(v, 6, 12),
        "sha" => hexrun(v, 7, 40) && !v.bytes().all(|b| b == b'0'),
        _ => fleetd_infra::taskid::row_id(v).is_some(),
    }
}

/// Does row `m`'s text name row `aid` (8 signs, printed in full as 8 to 12 signs)?
fn names_row(m: &Row, aid: &str) -> bool {
    let want = aid.to_lowercase();
    rstr_or(m, "text", "")
        .split(|c: char| !c.is_ascii_hexdigit())
        .any(|t| t.len() >= want.len() && t.len() <= 12 && t.to_lowercase().starts_with(&want))
}

type EvidencePairs = Vec<(String, String)>;

fn ev_get<'a>(ev: &'a [(String, String)], key: &str) -> Option<&'a str> {
    ev.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `ack.py _evidence_flags`.
fn evidence_flags(args: &[String]) -> Result<(Vec<String>, EvidencePairs), String> {
    let (mut rest, mut got, mut i) = (Vec::new(), Vec::new(), 0);
    while i < args.len() {
        let word = &args[i];
        let (flag, value) = word.split_once('=').map_or((word.as_str(), None), |(f, v)| (f, Some(v.to_string())));
        if let Some((_, field)) = EVIDENCE.iter().find(|(f, _)| *f == flag) {
            let value = match value {
                Some(v) => v,
                None => {
                    if i + 1 >= args.len() || args[i + 1].starts_with('-') { return Err(format!("{flag} needs a value")); }
                    i += 1;
                    args[i].clone()
                }
            };
            if ev_get(&got, field).is_some() { return Err(format!("{flag} given twice")); }
            let v = if *field == "sha" { value.trim().to_lowercase() } else { value.trim().to_string() };
            got.push((field.to_string(), v));
        } else {
            rest.push(word.clone());
        }
        i += 1;
    }
    Ok((rest, got))
}

/// The row a task evidence names, as the ledger writes its id: `task/12` for `12`, a project's own `avo/16` as it stands.
fn task_named(v: &str) -> String {
    fleetd_infra::taskid::row_id(v).unwrap_or_else(|| format!("task/{}", v.rsplit('/').next().unwrap_or(v)))
}

pub fn evidence_words(ev: &[(String, String)]) -> String {
    EVIDENCE.iter().filter_map(|(_, field)| {
        let v = ev_get(ev, field).filter(|v| !v.is_empty())?;
        Some(if *field == "task" { task_named(v) } else { format!("{field} {v}") })
    }).collect::<Vec<_>>().join(", ")
}

/// The row's own words for an ack answer: its text past the address lead (the leading `@names` and the `[ACT]`/`[FYI]`
/// mark, `tags::lead_end`), laundered and clipped to `most` as the note beside it is (`clip` + `launder`).
fn row_words(m: &Row, most: usize) -> String {
    let cs: Vec<char> = rstr_or(m, "text", "").chars().collect();
    clip(&crate::names::one_line(&cs[crate::tags::lead_end(&cs)..].iter().collect::<String>()), most)
}

/// `{sender}: "{the row's words}"` for an ack answer; the sender alone when the row carries no words of its own.
fn ack_row_label(m: &Row) -> String {
    let words = row_words(m, 40);
    if words.is_empty() {
        launder(rstr_or(m, "from", "?"))
    } else {
        format!("{}: \"{}\"", launder(rstr_or(m, "from", "?")), words)
    }
}

/// `unchanged.said`.
fn said(subject: &str, state: &str) -> String {
    format!("{subject}: already {state}: nothing was written and nobody was told")
}

/// `ack.py NUMBER`: `[n]` or a bare n shorter than a shown id.
fn number(t: &str) -> Option<String> {
    let inner = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(t);
    (!inner.is_empty() && inner.len() <= 7 && inner.bytes().all(|b| b.is_ascii_digit()) && (inner.len() != t.len() || t == inner))
        .then(|| inner.to_string())
}

/// Whether a word could stand for a message id: 4 signs or more of hex, the shape a read prints.
fn id_shaped(t: &str) -> bool {
    t.len() >= 4 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

struct Skip { tid: String, kind: &'static str, label: String, private_dm: bool }

/// The record of the owner's own words (the rows an owner directive's id names), resolved as its writer resolves it
/// (`fleetd_infra::ownerwords`) under `ChatStore::fleet_global`, never the front's state root.
pub(crate) fn owner_record_path(store: &ChatStore, settings: &Settings) -> PathBuf {
    let raw = settings.foreign(fleetd_infra::ownerwords::RECORD_KEY);
    fleetd_infra::ownerwords::record_path(store.fleet_global(), raw.as_ref().and_then(Value::as_str), None)
}

fn append_directive_line(path: &Path, row: &Map<String, Value>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let mut data = crate::store::canonical_json_bytes(&Value::Object(row.clone())).map_err(std::io::Error::other)?;
    data.push(b'\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    open_no_follow(path, &mut opts, false)?.write_all(&data)
}

fn valid_directive_slug(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=24).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn write_directive(sidecar: &Path, act: &str, id: &str, seat: &str, extra: &[(&str, &str)]) -> Result<(), String> {
    let mut row = Map::from_iter([("act".into(), json!(act)), ("id".into(), json!(id)), ("by".into(), json!(seat)), ("at".into(), json!(now_ts()))]);
    for (k, v) in extra { row.insert((*k).into(), json!(v)); }
    append_directive_line(sidecar, &row).map_err(|e| e.to_string())
}

/// Dashed record ids belong to directives. The old 8+ hex prefix and the hook's six-hex
/// slug overlap chat, so neither may claim a chat hit, ambiguity or unreadable lane.
fn owner_directive_call(
    store: &ChatStore, settings: &Settings, rest: &[String], evidence: &[(String, String)], seat: &str,
) -> Option<Answer> {
    let id = rest.first()?;
    let short = id.len() == 6;
    if id.starts_with("rel-") || id.starts_with('-') || (!short && id.len() < 8) { return None; }
    let action = match rest.get(1).map(|w| w.to_lowercase()) {
        Some(w) => matches!(w.as_str(), "done" | "--done" | "reopen" | "slug"),
        None => !evidence.is_empty(),
    };
    if !action { return None; }
    let dashed = !short && id.contains('-');
    if !dashed && !id.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    if short && seat.trim().is_empty() { return None; }
    let record = owner_record_path(store, settings);
    if dashed { return Some(render_relay_directive(&record, rest, evidence, seat, None)); }
    let sidecar = fleetd_infra::ownerwords::acts_path(&record);
    let scoped = if short {
        if number(id).is_some() {
            // A number printed by the last read (even a cut row) still belongs to chat.
            let last = last_read(store, seat).ok()?;
            if ["rows", "cut"].iter().any(|k| last.get(*k).and_then(|v| v.get(id.as_str())).is_some()) { return None; }
        }
        Some(load_directive_acts(&sidecar).ok()?)
    } else {
        None
    };
    let matches = owner_matches(&record, id, scoped.as_deref().map(|acts| (seat, acts))).ok()?;
    if matches.is_empty() || (!short && matches.len() != 1) || !crate::locate::prefix_absent(store, id) { return None; }
    let acts = scoped.unwrap_or_else(|| load_directive_acts(&sidecar).unwrap_or_else(|_| Arc::new(DirectiveActs::default())));
    Some(render_relay_directive(&record, rest, evidence, seat, Some((matches, acts))))
}

fn render_relay_directive(
    record: &Path, rest: &[String], evidence: &[(String, String)], seat: &str,
    resolved: Option<(BTreeSet<String>, Arc<DirectiveActs>)>,
) -> Answer {
    // The router (`render_with`) sent this call here: a `rel-` id or what `owner_directive_call` read as an owner directive.
    let Some(tid) = rest.first() else {
        return err_ans("fleet chat: missing rel- or owner directive id", Some(RELAY_USAGE), 2);
    };
    let kind = if tid.starts_with("rel-") { "relayed" } else { "owner" };
    let tail = &rest[1..];
    let verb = tail.first().map(|s| s.to_lowercase()).unwrap_or_else(|| "done".into());
    let sidecar = fleetd_infra::ownerwords::acts_path(record);
    let (candidates, acts) = match resolved {
        Some((ids, acts)) => (Some(ids), acts),
        None => (None, load_directive_acts(&sidecar).unwrap_or_else(|_| Arc::new(DirectiveActs::default()))),
    };
    let relays = &acts.relays;
    let closed = &acts.closed;
    let resolve_checked = || -> Result<String, String> {
        if kind == "owner" {
            if seat.trim().is_empty() {
                return Err(format!("owner directive {tid} requires an authenticated seat command: fleet chat ack {tid} done --sha S|--task T|--reply R (or reopen | slug WORD)"));
            }
            let matches = match candidates {
                Some(ids) => ids,
                None => owner_matches(record, tid, None)?,
            };
            return match matches.len() {
                1 => Ok(matches.into_iter().next().unwrap_or_default()),
                0 => Err(format!("no owner directive matches {}", py_repr(&json!(tid)))),
                _ if tid.len() == 6 => {
                    let ids = matches.into_iter().collect::<Vec<_>>().join(", ");
                    Err(format!("owner directive prefix {} is ambiguous: {ids}", py_repr(&json!(tid))))
                }
                _ => Err(format!("owner directive prefix {} is ambiguous — use more of it", py_repr(&json!(tid)))),
            };
        }
        let ident = if relays.contains_key(tid) {
            tid.clone()
        } else {
            let matches: Vec<String> = relays.keys().filter(|k| k.starts_with(tid)).cloned().collect();
            match matches.len() {
                1 => matches[0].clone(),
                0 => return Err(format!("no relayed directive matches {}", py_repr(&json!(tid)))),
                _ => return Err(format!("relayed directive prefix {} is ambiguous — use more of it", py_repr(&json!(tid)))),
            }
        };
        if let Some(rec) = relays.get(&ident) {
            let (expected, actor) = (rstr_or(rec, "recipient", "").trim(), seat.trim());
            if actor.is_empty() {
                return Err(format!("relayed directive {ident} requires authenticated seat command: fleet chat ack {ident} done --sha S|--task T|--reply R (or reopen | slug WORD)"));
            }
            if actor != expected {
                let ar = py_repr(&json!(actor));
                return Err(format!("only authenticated recipient {} may mutate relayed directive {ident} (verified_actor={ar}, by={ar})", py_repr(&json!(expected))));
            }
        }
        Ok(ident)
    };
    let fail = |e: String| err_ans(format!("fleet chat: {e}"), None, 2);
    match verb.as_str() {
        "done" | "--done" => {
            if tail.len() > 1 { return err_ans("fleet chat: unexpected arguments for relayed directive close", Some(RELAY_USAGE), 2); }
            let given: BTreeMap<String, String> = evidence.iter()
                .filter(|(k, v)| DIRECTIVE_EVIDENCE.contains(&k.as_str()) && !v.trim().is_empty()).cloned().collect();
            if given.is_empty() { return err_ans("fleet chat: a close names what closed it: --sha, --task or --reply", None, 2); }
            let ident = match resolve_checked() { Ok(id) => id, Err(e) => return fail(e) };
            let extra: Vec<(&str, &str)> = given.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            if let Err(e) = write_directive(&sidecar, "close", &ident, seat, &extra) { return fail(e); }
            let proof = DIRECTIVE_EVIDENCE.iter().filter_map(|k| given.get(*k).map(|v| format!("{k} {v}"))).collect::<Vec<_>>().join(", ");
            (vec![format!("fleet chat: closed {kind} directive {ident} as {seat} ({proof})")], Vec::new(), 0)
        }
        "reopen" => {
            if tail.len() > 1 || !evidence.is_empty() { return err_ans("fleet chat: reopen takes no extra arguments", Some(RELAY_USAGE), 2); }
            let ident = match resolve_checked() { Ok(id) => id, Err(e) => return fail(e) };
            if !closed.contains(&ident) { return (vec![format!("fleet chat: {kind} directive {tid} has no close standing; nothing written")], Vec::new(), 0); }
            if let Err(e) = write_directive(&sidecar, "reopen", &ident, seat, &[]) { return fail(e); }
            (vec![format!("fleet chat: reopened {kind} directive {ident} as {seat}")], Vec::new(), 0)
        }
        "slug" => {
            if tail.len() != 2 || !evidence.is_empty() { return err_ans("fleet chat: slug wants one short word", Some(RELAY_USAGE), 2); }
            let new_slug = tail[1].trim().to_lowercase();
            if !valid_directive_slug(&new_slug) {
                return err_ans("fleet chat: a slug is one short word: letters, digits and dashes, 2 to 24 characters", None, 2);
            }
            let ident = match resolve_checked() { Ok(id) => id, Err(e) => return fail(e) };
            if let Err(e) = write_directive(&sidecar, "slug", &ident, seat, &[("slug", new_slug.as_str())]) { return fail(e); }
            (vec![format!("fleet chat: renamed {kind} directive {ident} to [{new_slug}] as {seat}")], Vec::new(), 0)
        }
        _ => err_ans(format!("fleet chat: unknown relayed directive action {}", py_repr(&json!(verb))), Some(RELAY_USAGE), 2),
    }
}

/// One state transition on an ask (a chat `[ACT]` ask, an `owner-asks.jsonl` row, or an
/// `owner-ask`-labelled task/goal) delivered to the asking seat via the `ask-close` machine sender.
#[derive(Debug, Clone, Copy)]
pub struct AskStateChange<'a> {
    pub ask_id: &'a str,
    pub asker: &'a str,
    pub from_state: &'a str,
    pub to_state: &'a str,
    pub by: &'a str,
    pub reason: &'a str,
    /// Optional idempotency disambiguator; defaults to `reason` when `None`.
    pub key_detail: Option<&'a str>,
}

/// Post one keyed, signed `ask-close` DM notice telling `change.asker` that `change.ask_id` moved
/// `from_state -> to_state`. Idempotent on `(ask_id, from_state, to_state, by, detail)`: repeat
/// calls or ticks write nothing and return `Ok(false)`. Leaves out `"closes"` so chat `[ACT]`
/// close consumers (`pending`, `books`, `resident::asks`) never misread non-close transitions.
pub fn tell_ask_state(
    store: &ChatStore,
    change: &AskStateChange<'_>,
    wake: Option<&WakePlane>,
) -> Result<bool, String> {
    let Some(asker_cf) = canonical(change.asker).filter(|s| s != "cli") else {
        return Ok(false);
    };
    let reason = change.reason.trim();
    let actor = seat_label(if change.by.trim().is_empty() { "fleet" } else { change.by.trim() });
    let text = if reason.is_empty() {
        format!("ask {} moved {} -> {} (by {actor})", change.ask_id, change.from_state, change.to_state)
    } else {
        format!(
            "ask {} moved {} -> {} (by {actor}): {}",
            change.ask_id,
            change.from_state,
            change.to_state,
            clip(&launder(reason), 240)
        )
    };
    let detail = change.key_detail.unwrap_or(reason).trim();
    let key = format!(
        "state:{}:{}:{}:{}:{detail}",
        change.ask_id,
        change.from_state,
        change.to_state,
        change.by.trim().to_lowercase(),
    );
    let target_room = dm_room(&asker_cf);
    let (resolved, inserted) = (|| -> crate::error::Result<(String, bool)> {
        let (seed, resolved, ts) = (
            crate::machinekey::ensure(&store.global_dir)?,
            store.resolve_dm_target(&target_room)?,
            now_ts(),
        );
        let mut row = ChatRow::new(&ts, ASK_CLOSE, &text);
        let new_id = post::keyed_id_for_room(&resolved, ASK_CLOSE, &key);
        let legacy_id = post::keyed_id(ASK_CLOSE, &key);
        row.id = Some(new_id.clone());
        row.origin = Some("fleetd".into());
        row.to = Some(vec![asker_cf.clone()]);
        row.extra.insert("dm".into(), json!(asker_cf));
        row.extra.insert(
            "ask_state".into(),
            json!({
                "ask": change.ask_id,
                "from": change.from_state,
                "to": change.to_state,
                "by": change.by,
                "reason": reason,
            }),
        );
        sign_row(&mut row, &seed)?;
        let _lock = store.room_lock(&resolved)?;
        let missing = !crate::span_index::has_row_id_fast(store, &resolved, &new_id)?
            && (legacy_id == new_id || !crate::span_index::has_row_id_fast(store, &resolved, &legacy_id)?);
        if missing {
            store.append_row_locked(&resolved, &mut row, true)?;
        }
        Ok((resolved, missing))
    })()
    .map_err(|e| e.to_string())?;
    if inserted {
        if let Some(plane) = wake {
            plane.notify_room(&resolved);
        }
    }
    Ok(inserted)
}

/// Every `task/N` `text` names.
fn tasks_named(text: &str) -> BTreeSet<String> {
    text.match_indices("task/")
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_ascii_alphanumeric()))
        .filter_map(|(at, mark)| {
            let n: String = text[at + mark.len()..].chars().take_while(char::is_ascii_digit).collect();
            (!n.is_empty()).then(|| format!("{mark}{n}"))
        })
        .collect()
}

struct Proof { words: String, said: String, tasks: BTreeSet<String>, read: bool, note: String, reply_to_asker: bool }

/// The tasks the ask names, where the proof was read and names none of them.
fn names_other_tasks(ask: &Row, proof: &Proof) -> Option<String> {
    let asked = tasks_named(rstr_or(ask, "text", ""));
    (proof.read && !asked.is_empty() && asked.is_disjoint(&proof.tasks)).then(|| asked.into_iter().collect::<Vec<_>>().join(", "))
}

/// The sentence the asker is sent. The one who acks is answered with it where the proof looks wrong ([`tell_asker`]).
fn close_sentence(seat: &str, ask: &Row, proof: &Proof) -> String {
    let seat = seat_label(seat);
    let mut text = format!("{seat} closed your ask {}: {}; {seat} chose this proof", row_id(ask), proof.said);
    if let Some(asked) = names_other_tasks(ask, proof) {
        text.push_str(&format!(" (your ask names {asked}, this does not)"));
    }
    if !proof.note.is_empty() {
        text.push_str(&format!("; its note: \"{}\"", proof.note));
    }
    text
}

fn for_outside(store: &ChatStore, seat: &str) -> bool { fleetd_infra::outside::writes_for(&store.global_dir, seat, None).is_some() }

/// `ack.py _tell_asker`: post one keyed, signed `ask-close` machine row telling the asker their
/// ask was closed, and with what. Returns what to add to the ack's answer (none for a helper's row), or the warning on
/// failure: who was told, and the sentence itself where the proof did not read or names another task than the ask.
fn tell_asker(store: &ChatStore, seat: &str, room: &str, ask: &Row, proof: &Proof, wake: Option<&WakePlane>) -> Result<Option<String>, String> {
    if crate::deliverable::is_helper_dm(ask) {
        return Ok(None);
    }
    let (aid, asker) = (row_id(ask), rstr_or(ask, "from", ""));
    let words = proof.words.as_str();
    let text = if for_outside(store, seat) {
        let bare = Proof { words: String::new(), said: proof.words.clone(), tasks: proof.tasks.clone(), note: String::new(), ..*proof };
        format!("{}; somebody from outside asked in its turn, so its words are not repeated here", close_sentence(seat, ask, &bare))
    } else { close_sentence(seat, ask, proof) };
    let target_room = if room.starts_with(DM_PREFIX) && !crate::store::is_person_lane(room) { dm_room(asker) } else { room.to_string() };
    let res = (|| -> crate::error::Result<String> {
        let (seed, resolved, ts) = (crate::machinekey::ensure(&store.global_dir)?, store.resolve_dm_target(&target_room)?, now_ts());
        let mut row = ChatRow::new(&ts, ASK_CLOSE, &text);
        let close_key = format!("close:{aid}:{seat}");
        let new_id = post::keyed_id_for_room(&resolved, ASK_CLOSE, &close_key);
        let legacy_id = post::keyed_id(ASK_CLOSE, &close_key);
        row.id = Some(new_id.clone());
        row.origin = Some("fleetd".into());
        row.extra.insert("closes".into(), json!({"ask": aid, "by": seat, "room": room, "evidence": words}));
        if proof.reply_to_asker {
            row.extra.insert("ambient".into(), json!(true));
        }
        row.to = Some(vec![asker.to_lowercase()]);
        if room.starts_with(DM_PREFIX) {
            row.extra.insert("dm".into(), json!(asker));
        } else {
            row.reply_to = Some(aid.clone());
            row.rfrom = Some(asker.to_string());
            row.rts = rstr(ask, "ts").map(str::to_string);
            row.rtext = rstr(ask, "text").map(str::to_string);
        }
        sign_row(&mut row, &seed)?;
        let _lock = store.room_lock(&resolved)?;
        let missing = !crate::span_index::has_row_id_fast(store, &resolved, &new_id)?
            && (legacy_id == new_id || !crate::span_index::has_row_id_fast(store, &resolved, &legacy_id)?);
        if missing {
            store.append_row_locked(&resolved, &mut row, true)?;
        }
        Ok(resolved)
    })();
    match res {
        Ok(resolved) => {
            if let Some(plane) = wake { plane.notify_room(&resolved); }
            let why = if proof.read && names_other_tasks(ask, proof).is_none() { String::new() } else { format!(": {text}") };
            Ok(Some(format!("@{} is told{why}", launder(asker))))
        }
        Err(exc) => Err(format!(
            "fleet chat: the ack of {} is recorded, but @{} was not told (ChatError: {}); tell them yourself",
            short_id(&aid), launder(asker), launder(&exc.to_string())
        )),
    }
}

fn last_read(store: &ChatStore, seat: &str) -> std::io::Result<Row> {
    let path = store.state_path(delivery::LASTREAD_FAMILY, &format!("{}.json", crate::store::seat_key(seat)));
    match read_regular(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Row::new()),
        Err(e) => Err(e),
    }
}

impl Acker<'_> {
    /// `ack.py by_number`: each `[n]` replaced by the row id the seat's last read printed there.
    fn by_number(&self, tids: &[String], seat: &str) -> Result<Vec<String>, String> {
        if !tids.iter().any(|t| number(t).is_some()) { return Ok(tids.to_vec()); }
        let last = last_read(self.store, seat).unwrap_or_default();
        let rows = last.get("rows").and_then(Value::as_object).cloned().unwrap_or_default();
        let cut = last.get("cut").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for t in tids {
            let Some(n) = number(t) else { out.push(t.clone()); continue; };
            if let Some(id) = rows.get(&n) { out.push(crate::render::py_str(id)); continue; }
            if let Some(id) = cut.get(&n) {
                return Err(format!(
                    "{} is a row your last read cut, so you have not seen it whole: fleet chat read --id {} prints it, and then {t} acks it",
                    py_repr(&json!(t)), launder(&crate::render::py_str(id))
                ));
            }
            let why = if last.is_empty() {
                "no `fleet chat read` of yours recorded any [n]".to_string()
            } else if truthy(last.get("delegate")) {
                "your last read ran while a delegate of this session was reading chat, so its [n] cannot be told from the delegate's; ack the id printed beside [n]".into()
            } else {
                let mut got: Vec<i64> = rows.keys().chain(cut.keys()).filter_map(|k| k.parse().ok()).collect();
                got.sort();
                got.dedup();
                let printed = match (got.first(), got.last()) { (Some(a), Some(b)) => format!("[{a}]..[{b}]"), _ => "no [n]".into() };
                let room = last.get("room").map(crate::render::py_str).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into());
                format!("your last `fleet chat read` did not print [{n}] (it printed {printed} of room {})", launder(&room))
            };
            return Err(format!("{} is a row number: {why}", py_repr(&json!(t))));
        }
        Ok(out)
    }

    fn row_of(&self, rid: &str, room: &str) -> Option<Row> {
        crate::span_index::find_first_obj_by_id_fast(self.store, room, rid)
            .ok()
            .flatten()
    }

    /// The id a row replies to, when it names one.
    fn reply_parent(m: &Row) -> Option<String> {
        m.get("reply_to")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// `ack.py _checked_evidence`. `asks` are the rows this evidence closes: a `--reply` that is itself a
    /// reply must answer one of them (that ask's id standing in the replied-to row), never a third row's ask.
    fn checked_evidence(&self, ev: &[(String, String)], mine: &[String], asks: &[(String, Row)]) -> Result<(), String> {
        for (flag, field) in EVIDENCE {
            if let Some(v) = ev_get(ev, field).filter(|v| !shape_ok(field, v)) {
                let what = match field {
                    "reply" => "a row id (hex, as fleet chat read prints it)",
                    "sha" => "a commit sha (7-40 hex, not all zeros), or --task ID, --reply ROWID",
                    _ => "a task id (N, task/N or a project's own, as avo/N)",
                };
                return Err(format!("{flag} {} is not {what}", py_repr(&json!(v))));
            }
        }
        if let Some(reply) = ev_get(ev, "reply") {
            let seat_hint = mine.first().map(String::as_str).unwrap_or("");
            match crate::locate::locate_rows_for_seat(self.store, &[reply.to_string()], "ack", seat_hint).into_iter().next() {
                Some(Ok((rid, room))) => {
                    let row = self.row_of(&rid, &room);
                    let from = row.as_ref().and_then(|m| rstr(m, "from").map(str::to_string)).unwrap_or_default();
                    if !mine.iter().any(|n| recipient_matches(n, &from)) {
                        return Err(format!(
                            "--reply {reply} is a row by {}; the evidence a done carries is a row you wrote",
                            seat_label(if from.is_empty() { "?" } else { &from })
                        ));
                    }
                    // A row that is no reply at all answers nothing, so it owes no id.
                    if let (Some(m), Some(parent)) = (row.as_ref(), row.as_ref().and_then(Self::reply_parent)) {
                        for (_, ask) in asks {
                            let aid = short_id(&row_id(ask));
                            let answers = |ask_id: &str| {
                                parent == ask_id
                                    || (parent.len() >= ID_SHOWN
                                        && parent.len() <= ask_id.len()
                                        && ask_id.starts_with(&parent))
                            };
                            if !answers(&row_id(ask)) && !names_row(m, &aid) {
                                return Err(format!(
                                    "--reply {reply} answers {parent}, not {aid}: reply to {parent}, or ack {aid} with a row naming {aid}"
                                ));
                            }
                        }
                    }
                }
                Some(Err(e)) => return Err(format!("--reply {reply}: {e}")),
                None => {}
            }
        }
        Ok(())
    }

    /// `ack.py render_ack` -> `(lines, notes, rc)`.
    pub fn render(&self, args: &[String], seat: &str, note: Option<&str>, session: Option<&str>) -> Answer {
        self.render_rows(args, seat, note, session, None, None)
    }

    /// [`Self::render`] with the wake plane it tells and the task record a `--task` proof is described from.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_rows(
        &self, args: &[String], seat: &str, note: Option<&str>, session: Option<&str>,
        wake: Option<&WakePlane>, rows: Option<&crate::whose::RowReader>,
    ) -> Answer {
        let relay = args.first().is_some_and(|a| a.starts_with("rel-"));
        let (args, evidence) = match evidence_flags(args) {
            Ok(got) => got,
            Err(e) if relay => return err_ans(format!("fleet chat: {e} — nothing was updated"), None, 2),
            Err(e) => return err_ans(format!("fleet chat: {e} — nothing was acked"), None, 2),
        };
        if relay {
            return render_relay_directive(&owner_record_path(self.store, self.settings), &args, &evidence, seat, None);
        }
        if let Some(answer) = owner_directive_call(self.store, self.settings, &args, &evidence, seat) {
            return answer;
        }
        let state_word = |a: &str| match a.to_lowercase().as_str() {
            "done" | "--done" => Some("done"),
            "blocked" | "--blocked" => Some("blocked"),
            _ => None,
        };
        let states: Vec<&str> = args.iter().filter_map(|a| state_word(a)).collect();
        let mut tids: Vec<String> = args.iter().filter(|a| state_word(a).is_none()).cloned().collect();
        while let Some(i) = tids.iter().position(|t| t == "--id") {
            if i + 1 >= tids.len() { break; }
            let val = tids.remove(i + 1);
            tids.remove(i);
            for (k, part) in val.split(',').enumerate() { tids.insert(i + k, part.to_string()); }
        }
        if tids.is_empty() { return (vec!["fleet chat: no ids, nothing to ack".into()], Vec::new(), 0); }
        if states.len() > 1 || tids.iter().any(|t| t.starts_with('-')) {
            return err_ans(format!("fleet chat: ack takes ids, one state word and --note (got {})", args.join(" ")), Some(USAGE), 2);
        }
        let tids = match self.by_number(&tids, seat) {
            Ok(t) => t,
            Err(e) => return err_ans(format!("fleet chat: {e} — nothing was acked"), None, 1),
        };
        let state = states.first().copied().unwrap_or("done");
        match self.ack_many(&tids, state, note, seat, session, evidence, wake, rows) {
            Err(e) => err_ans(format!("fleet chat: {e} — nothing was acked"), None, 1),
            Ok((results, skipped, heard, warned)) => self.lines(results, skipped, &heard, warned, state, note, seat),
        }
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn ack_many(
        &self, tids: &[String], state: &str, note: Option<&str>, seat: &str, session: Option<&str>,
        evidence: EvidencePairs, wake: Option<&WakePlane>,
        record: Option<&crate::whose::RowReader>,
    ) -> Result<(Vec<(String, Vec<Row>, Vec<String>, Vec<String>)>, Vec<Skip>, Vec<String>, Vec<String>), String> {
        let mut note = note.map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
        let scf = canonical(seat).unwrap_or_default();
        let gate = AckGate::for_seat(self.store, seat);
        let (mut rooms, mut skipped): (Vec<(String, Vec<Row>)>, Vec<Skip>) = (Vec::new(), Vec::new());
        let for_later = crate::look::ForLater::of(self.store, self.settings, seat);
        for got in crate::locate::locate_rows_for_ack(self.store, tids, "ack", seat, &gate) {
            let (rid, room) = match got {
                Err(why) => {
                    // Only the plain no-match ("no message matches id 'word'") is read as a word that is
                    // no id: a lane that could not be read refuses with its own repair-and-retry warning,
                    // which stands as it is.
                    let word = tids.iter().find(|t| why.starts_with(&format!("no message matches id {}", py_repr(&json!(*t)))));
                    return Err(match word {
                        Some(w) if !id_shaped(w) => format!(
                            "{} is no id (fleet chat read shows ids) — the state words are done and blocked",
                            py_repr(&json!(w))
                        ),
                        _ => why,
                    });
                }
                Ok(pair) => pair,
            };
            let Some(m) = self.row_of(&rid, &room) else {
                return Err(format!("no message matches id {} (fleet chat read)", py_repr(&json!(rid))));
            };
            match gate.check(&room, &m) {
                AckAccess::Allowed => if let Some(kept) = for_later.as_ref().filter(|kept| kept.keeps(&m)) {
                    return Err(format!("{} {}", short_id(&rid), kept.said_of_ack()));
                },
                AckAccess::PrivateDm => {
                    push_skip(&mut skipped, rid, "foreign", String::new(), true);
                    continue;
                }
                AckAccess::Foreign(label) => {
                    push_skip(&mut skipped, rid, "foreign", label, false);
                    continue;
                }
                AckAccess::Unaddressed => {
                    if gate.roster_failed {
                        return Err(format!("cannot prove {} is addressed to no one — the roster could not be read, and a mention of you would hide there; repair that and retry", short_id(&rid)));
                    }
                    let from = rstr_or(&m, "from", "?");
                    push_skip(&mut skipped, rid, "unaddressed", seat_label(if from.is_empty() { "?" } else { from }), false);
                    continue;
                }
            }
            match rooms.iter_mut().find(|(r, _)| *r == room) {
                Some((_, rows)) => if !rows.iter().any(|x| x.get("id") == m.get("id")) { rows.push(m); },
                None => rooms.push((room, vec![m])),
            }
        }
        let mine = gate.mine;
        if rooms.is_empty() {
            let (s, short) = (&skipped[0], short_id(&skipped[0].tid));
            return Err(if s.private_dm {
                format!("{short} is a DM in a private lane, not yours ({}) — no id in this call is yours to ack", seat_label(seat))
            } else if s.kind == "foreign" {
                let keeper = keeper_name(if scf.is_empty() { seat } else { &scf });
                if recipient_matches(&keeper, &s.label) {
                    format!("{short} is addressed to {}, a keeper label this seat has no recut record for — not you ({}) — no id in this call is yours to ack", s.label, seat_label(seat))
                } else {
                    format!("{short} is addressed to {}, not you ({}) — no id in this call is yours to ack", s.label, seat_label(seat))
                }
            } else {
                format!("{short} is not an addressed message — nothing to ack (from {})", s.label)
            });
        }
        let evidence: EvidencePairs = evidence.into_iter().filter(|(_, v)| !v.is_empty()).collect();
        let sc = delivery::seat_scope(self.store, seat);
        let mut asked = mine.clone();
        for n in deliverable::seat_names(seat, &sc) {
            if !n.is_empty() && !asked.contains(&n) { asked.push(n); }
        }
        let act_asks: Vec<(String, Row)> = if matches!(state, "done" | "blocked") {
            rooms.iter().flat_map(|(room, rows)| rows.iter().map(move |m| (room.clone(), m.clone())))
                .filter(|(_, m)| address::declared_act(fleetd_infra::chat_lead::heard(m).unwrap_or_default()) && !is_machine(rstr_or(m, "from", "")) && is_ask(m, &asked))
                .collect()
        } else { Vec::new() };
        let asks: Vec<(String, Row)> = if state == "done" { act_asks.clone() } else { Vec::new() };
        let blocked_asks: Vec<(String, Row)> = if state == "blocked" { act_asks } else { Vec::new() };
        if !asks.is_empty() && evidence.is_empty() {
            let aid = row_id(&asks[0].1);
            return Err(format!(
                "{} is an [ACT] ask from @{}, and a done on it says what was done: it needs --reply ROWID (your row that answers it), --sha SHA or --task task/N — fleet chat ack {aid} done --reply ROWID|--sha SHA|--task task/N; if it is not done: fleet chat ack {aid} blocked --note WHY",
                short_id(&aid), launder(rstr_or(&asks[0].1, "from", "?"))
            ));
        }
        if asks.len() > 1 {
            let ids = asks.iter().map(|(_, m)| short_id(&row_id(m))).collect::<Vec<_>>().join(", ");
            return Err(format!("a done closes ONE [ACT] ask with its own evidence; this call names {} ({ids}): ack each with its own --reply/--sha/--task", asks.len()));
        }
        let said = note.as_deref().map(|n| clip(&crate::names::one_line(n), 400)).unwrap_or_default();
        let evidence = if !evidence.is_empty() && state == "done" {
            self.checked_evidence(&evidence, &mine, &asks)?;
            note = Some(format!("evidence: {}{}", evidence_words(&evidence), note.as_deref().map(|n| format!("; {n}")).unwrap_or_default()));
            evidence
        } else { Vec::new() };
        // Read before any room lock: git and the task record answer outside it.
        let asker_of = |ask: &Row| rstr_or(ask, "from", "").to_string();
        let proof = (!asks.is_empty()).then(|| {
            let asker = asker_of(&asks[0].1);
            Proof { note: said, ..self.proof(&evidence, &mine, record, &asker) }
        });
        let delegated = delivery::delegate_marked(self.settings, self.store, session);
        let stamp: Option<String> = session.filter(|s| !s.is_empty() && !delegated).map(|s| short_id(&slug(s)));
        let (mut out, mut heard, mut warned) = (Vec::new(), Vec::new(), Vec::new());
        for (room, targets) in rooms {
            let lock = self.store.room_lock(&room).map_err(|e| format!("the ack in #{room} was not recorded (the room stayed locked: {e}); nothing in that room was acked, retry"))?;
            let ids: Vec<String> = targets.iter().map(row_id).collect();
            let (acts, _) = ack_acts(self.store, &room);
            let mut latest: BTreeMap<String, Row> = BTreeMap::new();
            for x in &acts {
                let from = rstr_or(x, "from", "");
                if mine.iter().any(|n| recipient_matches(from, n)) {
                    for a in ack_ids(x) { latest.insert(a, x.clone()); }
                }
            }
            let note_s = note.clone().unwrap_or_default();
            let already: Vec<String> = ids.iter().filter(|t| {
                latest.get(*t).is_some_and(|p| rstr(p, "ackstate") == Some(state) && rstr(p, "session").map(str::to_string) == stamp && rstr_or(p, "text", "") == note_s)
            }).cloned().collect();
            let fresh: Vec<String> = ids.iter().filter(|t| !already.contains(t)).cloned().collect();
            if !fresh.is_empty() {
                let act = Act { seat, keys: &fresh, state, session: stamp.as_ref().and(session), note: note.as_deref(), evidence: (!evidence.is_empty()).then_some(evidence.as_slice()) };
                crate::pending::record(self.store, &room, &act).map_err(|e| {
                    format!("the ack of {} in #{room} was not recorded (ack state unwritable ({})); nothing in that room was acked, retry", short_id(&fresh[0]), crate::readop::py_exc_name(&e))
                })?;
            }
            drop(lock);
            for (ask_room, m) in &asks {
                let aid = row_id(m);
                if *ask_room == room && (fresh.contains(&aid) || already.contains(&aid)) {
                    let Some(proof) = &proof else { continue };
                    match tell_asker(self.store, seat, &room, m, proof, wake) {
                        Ok(told) => heard.extend(told.filter(|_| fresh.contains(&aid))),
                        Err(warn) => warned.push(warn),
                    }
                }
            }
            for (ask_room, m) in &blocked_asks {
                let aid = row_id(m);
                if *ask_room == room && !crate::deliverable::is_helper_dm(m) && (fresh.contains(&aid) || already.contains(&aid)) {
                    let asker = rstr_or(m, "from", "");
                    let change = AskStateChange {
                        ask_id: &aid,
                        asker,
                        from_state: "open",
                        to_state: "blocked",
                        by: seat,
                        reason: if for_outside(self.store, seat) { "its reason is not repeated here, somebody from outside asked in its turn; ask it" } else { note.as_deref().unwrap_or("") },
                        key_detail: note.as_deref(),
                    };
                    if let Err(exc) = tell_ask_state(self.store, &change, wake) {
                        warned.push(format!(
                            "fleet chat: the ack of {} is recorded, but @{} was not told (ChatError: {}); tell them yourself",
                            short_id(&aid), launder(asker), launder(&exc)
                        ));
                    }
                }
            }
            out.push((room, targets, fresh, already));
        }
        Ok((out, skipped, heard, warned))
    }

    /// What each evidence pair is, read once for the call: a commit by its subject, a task by its title and state, a reply by its first words.
    fn proof(&self, ev: &[(String, String)], mine: &[String], rows: Option<&crate::whose::RowReader>, asker: &str) -> Proof {
        let quoted = |s: &str| format!("\"{}\"", clip(&crate::names::one_line(s), 80));
        let (mut said, mut tasks, mut read, mut reply_to_asker) = (Vec::new(), BTreeSet::new(), true, false);
        for (_, field) in EVIDENCE {
            let Some(v) = ev_get(ev, field) else { continue };
            said.push(match field {
                "sha" => match crate::landing::message_of(&self.store.global_dir, self.settings, v) {
                    Some(message) => {
                        let subject = message.lines().next().unwrap_or("");
                        let named = tasks_named(&message);
                        let task = match named.iter().find(|t| !subject.contains(t.as_str())) {
                            Some(t) => format!(" (names {t})"),
                            None if named.is_empty() => " (names no task)".into(),
                            None => String::new(),
                        };
                        tasks.extend(named);
                        format!("sha {v} {}{task}", quoted(subject))
                    }
                    None => {
                        read = false;
                        format!("sha {v} (no project checkout here shows it)")
                    }
                },
                "task" => {
                    let id = task_named(v);
                    tasks.insert(id.clone());
                    match rows.and_then(|rows| rows(&id)) {
                        Some(row) => {
                            let text = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
                            let state = text("state").or_else(|| text("status")).unwrap_or("state unknown");
                            format!("{id} {} ({})", quoted(text("title").unwrap_or("")), launder(state))
                        }
                        None => id,
                    }
                }
                _ => {
                    let seat_hint = mine.first().map(String::as_str).unwrap_or("");
                    let row = crate::locate::locate_rows_for_seat(self.store, &[v.to_string()], "ack", seat_hint)
                        .into_iter().next().and_then(Result::ok)
                        .and_then(|(rid, room)| self.row_of(&rid, &room).map(|row| (row, room)));
                    match row {
                        Some((row, room)) => {
                            tasks.extend(tasks_named(rstr_or(&row, "text", "")));
                            reply_to_asker = self.reply_addressed_to(&row, asker, &room);
                            // One written for somebody outside bears that mark; a quote of it would not.
                            if fleetd_infra::outside::wished(&row).is_some() { format!("reply {v}") } else { format!("reply {v} {}", quoted(&row_words(&row, 80))) }
                        }
                        None => {
                            read = false;
                            format!("reply {v}")
                        }
                    }
                }
            });
        }
        Proof { words: evidence_words(ev), said: said.join(", "), tasks, read, note: String::new(), reply_to_asker }
    }

    fn reply_addressed_to(&self, row: &Row, asker: &str, room: &str) -> bool {
        let asker = canonical(asker);
        let Some(asker) = asker else { return false };
        if recipient_matches(rstr_or(row, "from", ""), &asker) {
            return true;
        }
        // Match unread delivery: a name inside a code example never reaches the asker.
        if !crate::address::mentions_any(fleetd_infra::chat_lead::heard(row).unwrap_or_default(), std::slice::from_ref(&asker)) {
            return false;
        }
        // A mention only counts when the asker can read the room: a DM lane must belong to the asker
        // (own_dm_lanes + dm_lane_allowed_for), a public room always reads.
        let lanes = crate::readop::own_dm_lanes(self.store, &asker);
        crate::readop::dm_lane_allowed_for(self.store, &lanes, room)
    }

    /// Validate evidence pairs (`reply`, `sha`, `task`) against the same shape and authorship checks as `chat.ack`.
    pub(crate) fn validate_evidence(&self, ev: &[(String, String)], seat: &str) -> Result<(), String> {
        let mine = mine_names(self.store, seat);
        self.checked_evidence(ev, &mine, &[])
    }

    /// Settle an addressed row as `done` on an additive reaction (`chat.react`), reusing `chat.ack`'s
    /// addressee check, done-evidence guard, `record`, and `tell_asker`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ack_on_react(
        &self,
        room: &str,
        target: &Row,
        emoji: &str,
        seat: &str,
        session: Option<&str>,
        evidence: &[(String, String)],
        wake: Option<&WakePlane>,
        rows: Option<&crate::whose::RowReader>,
    ) -> Result<ReactAck, String> {
        let mine = mine_names(self.store, seat);
        let (known, rfailed) = roster::roster_checked(self.store);
        let now = crate::readop::now_epoch();
        let mut keys: BTreeMap<String, String> = known.keys().filter_map(|k| canonical(k).map(|c| (c, k.clone()))).collect();
        for k in known.keys() {
            for old in roster::alias_names(k, &known, now) {
                if let Some(c) = canonical(&old) {
                    keys.entry(c).or_insert(old);
                }
            }
        }
        let aliases = roster::aliases_for(self.store, seat);
        for alias in &aliases {
            if let Some(c) = canonical(alias) {
                keys.entry(c).or_insert_with(|| alias.clone());
            }
        }
        let recips = recipients(target, &keys, false);
        let dm_lane_implied = room.starts_with(DM_PREFIX)
            && !truthy(target.get("dm"))
            && !(truthy(target.get("ack")) || truthy(target.get("react")) || truthy(target.get("ambient")))
            && !mine.iter().any(|n| recipient_matches(rstr_or(target, "from", ""), n))
            && {
                let my_lanes: BTreeSet<String> = aliases.iter().map(|n| dm_room(n)).collect();
                crate::readop::dm_lane_allowed_for(self.store, &my_lanes, room)
                    || crate::readop::is_dm_recipient(&aliases, target)
            };
        if !dm_lane_implied {
            if recips.is_empty() {
                let note = rfailed.then(|| "roster unreadable; ack skipped".to_owned());
                return Ok(ReactAck { acked: false, note, warn: None });
            }
            if crate::pending::foreign(&recips, &mine) {
                return Ok(ReactAck { acked: false, note: None, warn: None });
            }
        }
        if let Some(kept) = crate::look::ForLater::of(self.store, self.settings, seat).filter(|kept| kept.keeps(target)) {
            return Ok(ReactAck { acked: false, note: Some(format!("{} {}", short_id(&row_id(target)), kept.said_of_ack())), warn: None });
        }
        let sc = delivery::seat_scope(self.store, seat);
        let mut asked = mine.clone();
        for n in deliverable::seat_names(seat, &sc) {
            if !n.is_empty() && !asked.contains(&n) { asked.push(n); }
        }
        let is_evidenced_act = address::declared_act(fleetd_infra::chat_lead::heard(target).unwrap_or_default())
            && !is_machine(rstr_or(target, "from", ""))
            && (dm_lane_implied || is_ask(target, &asked));
        let aid = row_id(target);
        if is_evidenced_act && evidence.is_empty() {
            return Ok(ReactAck {
                acked: false,
                note: Some(format!(
                    "[ACT] ask {} still needs evidence (--sha/--task/--reply) to close done",
                    short_id(&aid)
                )),
                warn: None,
            });
        }
        let note_text = if !evidence.is_empty() {
            self.checked_evidence(evidence, &mine, std::slice::from_ref(&(room.to_string(), target.clone())))?;
            format!("evidence: {}; react {emoji}", evidence_words(evidence))
        } else {
            format!("react {emoji}")
        };
        let delegated = delivery::delegate_marked(self.settings, self.store, session);
        let stamp: Option<String> = session.filter(|s| !s.is_empty() && !delegated).map(|s| short_id(&slug(s)));
        let lock = self.store.room_lock(room).map_err(|e| format!("the ack in #{room} was not recorded (room lock: {e})"))?;
        let (acts, _) = ack_acts(self.store, room);
        let mut latest: Option<Row> = None;
        for x in &acts {
            let from = rstr_or(x, "from", "");
            if mine.iter().any(|n| recipient_matches(from, n)) && ack_ids(x).iter().any(|a| a == &aid) {
                latest = Some(x.clone());
            }
        }
        let already = latest.is_some_and(|p| {
            rstr(&p, "ackstate") == Some("done")
                && rstr(&p, "session").map(str::to_string) == stamp
                && rstr_or(&p, "text", "") == note_text
        });
        if !already {
            let keys_slice = [aid.clone()];
            let act = Act {
                seat,
                keys: &keys_slice,
                state: "done",
                session: stamp.as_ref().and(session),
                note: Some(&note_text),
                evidence: (!evidence.is_empty()).then_some(evidence),
            };
            record(self.store, room, &act).map_err(|e| {
                format!("the ack of {} in #{room} was not recorded ({})", short_id(&aid), crate::readop::py_exc_name(&e))
            })?;
        }
        drop(lock);
        let warn = if is_evidenced_act {
            let asker = rstr_or(target, "from", "").to_string();
            let proof = self.proof(evidence, &mine, rows, &asker);
            match tell_asker(self.store, seat, room, target, &proof, wake) {
                Ok(told) => told.filter(|_| !already).map(|told| format!("fleet chat: {told}")),
                Err(warn) => Some(warn),
            }
        } else {
            None
        };
        Ok(ReactAck { acked: true, note: None, warn })
    }

    #[allow(clippy::type_complexity)]
    fn lines(
        &self, results: Vec<(String, Vec<Row>, Vec<String>, Vec<String>)>, skipped: Vec<Skip>,
        heard: &[String], warned: Vec<String>, state: &str, note: Option<&str>, seat: &str,
    ) -> Answer {
        let lbl = state.to_uppercase();
        let targets: Vec<&Row> = results.iter().flat_map(|(_, t, _, _)| t.iter()).collect();
        let written: Vec<&String> = results.iter().flat_map(|(_, _, w, _)| w.iter()).collect();
        let mut lines = Vec::new();
        for (kind, named) in [("foreign", " addressed to another seat (not yours to ack)"), ("unaddressed", " not-addressed")] {
            let group: Vec<&Skip> = skipped.iter().filter(|s| s.kind == kind).collect();
            if group.is_empty() { continue; }
            let tail = if kind == "unaddressed" { format!(" — a read or catchup clears {}, an ack cannot", if group.len() == 1 { "it" } else { "them" }) } else { String::new() };
            let list = group.iter().map(|s| {
                let short = short_id(&s.tid);
                if s.private_dm { format!("{short} (private lane)") } else { format!("{short} ({} {})", if kind == "foreign" { "to" } else { "from" }, s.label) }
            }).collect::<Vec<_>>().join(", ");
            lines.push(format!("fleet chat: skipped {} row{}{named}: {list}{tail}", group.len(), if group.len() == 1 { "" } else { "s" }));
        }
        if written.is_empty() {
            let subject = if targets.len() == 1 { format!("fleet chat ack {}", short_id(&row_id(targets[0]))) } else { format!("fleet chat ack of {} rows", targets.len()) };
            lines.push(said(&subject, &format!("acked {lbl} by {}", seat_label(seat))));
            return (lines, warned, 0);
        }
        let rows = results.iter().filter(|(_, _, w, _)| !w.is_empty()).count();
        let what = if written.len() == 1 { short_id(written[0]) } else { format!("{} rows", written.len()) };
        let quoted = note.map(str::trim).filter(|n| !n.is_empty()).map(|n| format!(": \"{}\"", clip(&crate::names::one_line(n), 80))).unwrap_or_default();
        let in_acks = if targets.len() > 1 { format!(" in {rows} ack{}", if rows == 1 { "" } else { "s" }) } else { String::new() };
        let already = if targets.len() > written.len() { format!(" ({} already acked)", targets.len() - written.len()) } else { String::new() };
        let asked = [seat.to_owned()];
        let wanted = |m: &&Row| crate::pending::waits_for_answer(m, &asked) || crate::pending::waits_for_read(m, &asked, &|t: &str| crate::needs_act::asks(self.settings, t));
        let tail = if lbl == "DONE" && !targets.iter().any(wanted) {
            " — asked nothing of you: a row that only tells needs no ack, reading it is enough".to_owned()
        } else {
            heard.iter().map(|h| format!("; {h}")).collect()
        };
        let head = format!("fleet chat: acked {what} {lbl}{quoted}{in_acks}{already}");
        // The answer carries the row it closed, so a seat that acked the wrong id sees what it settled and not only
        // who sent it. ONE row names it on the answer itself; several get one short line each, at most 5.
        if targets.len() == 1 {
            lines.push(format!("{head}, {}{tail}", ack_row_label(targets[0])));
            return (lines, warned, 0);
        }
        lines.push(format!("{head}{tail}"));
        for (i, m) in targets.iter().enumerate().take(5) {
            let more =
                if targets.len() > 5 && i == 4 { format!(" — and {} more", targets.len() - 5) } else { String::new() };
            lines.push(format!("fleet chat: acked {} {lbl}, {}{more}", short_id(&row_id(m)), ack_row_label(m)));
        }
        (lines, warned, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_words_parse_numbers_and_evidence_flags() {
        assert_eq!(number("[3]"), Some("3".into()));
        assert_eq!(number("12"), Some("12".into()));
        assert_eq!(number("aaaaaaaa"), None);
        let (rest, ev) =
            evidence_flags(&["abc".into(), "--sha".into(), "DEADBEEF".into(), "--task=task/12".into()])
                .unwrap();
        assert_eq!(rest, vec!["abc".to_string()]);
        assert_eq!(evidence_words(&ev), "sha deadbeef, task/12");
        assert!(evidence_flags(&["--sha".into()]).is_err());
    }
}
