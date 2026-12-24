
pub use crate::agreement_pub::*;

use crate::error::{ChatError, Result};
use crate::holdclass::{self, HeardAgreed, Hold, RoomHoldsState};
use crate::meld::block::{self as meldblock, Outcome};
use crate::store::{canonical_json_bytes, now_ts, slug, ChatStore};
use fleetd_infra::crypto;
use fleetd_infra::fs::open_no_follow;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const SIGNATURE_NAMESPACE: &str = "fabd-agreement/1";
pub const SIGNATURE_NAMESPACE_V2: &str = "fabd-agreement/2";
pub const DELTA_ALGORITHM: &str = "git-diff-binary-full-index-no-renames-v1";
pub const MELD_BLOCK_FAMILY: &str = "meld_blocks";
const PATCH_FIELDS: [&str; 9] = ["binding", "target_ref", "base", "base_tree", "delta_algorithm", "delta_sha256", "patch_id", "files", "scope_digest"];
const RECORD_BASE_FIELDS: [&str; 13] = ["v", "domain", "agreement_id", "version", "state", "project", "repo", "tip", "tree", "seats", "authors", "room", "issued_at"];
const WORDED_FIELDS: [(&str, &str, usize); 4] = [("BAR", "bar", 0), ("FINDINGS", "findings", 1), ("NEXT", "next", 2), ("FALSIFIERS", "falsifiers", 3)];

/// `{FIELD: {seat: raw_words}}` for worded fields where seats differ on a code tip.
pub type WordingNotes = BTreeMap<String, BTreeMap<String, Option<String>>>;

#[derive(Debug, Clone, Copy)]
pub struct TargetContext<'a> { pub domain_id: &'a str, pub project_id: Option<&'a str>, pub repo_id: Option<&'a str> }

impl Default for TargetContext<'static> {
    fn default() -> Self { Self { domain_id: "local", project_id: None, repo_id: None } }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedOutcomeBlock {
    pub outcome: String, pub tip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub bar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub findings: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub falsifiers: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeldBlockRow {
    pub seq: u64, pub ts: String, pub room: String, pub seat: String, pub author: bool, pub tree: String,
    pub text: String, pub block: ParsedOutcomeBlock,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub repo: Option<String>,
    #[serde(default = "default_v1")] pub agreement_v: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub patch: Option<Value>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, Value>,
}

fn default_v1() -> u8 { 1 }

#[derive(Debug, Clone)]
pub struct BlockSubmission {
    pub room: String, pub seat: String, pub author: bool, pub tree: String, pub text: String,
    pub key: Option<String>, pub project: Option<String>, pub repo: Option<String>,
    pub agreement_v: u8, pub patch: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignedAgreement {
    pub record: String, #[serde(default, skip_serializing_if = "Option::is_none")] pub signature: Option<String>,
    pub state: String, pub tip: String, pub publish: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgreementReply {
    pub room: String, pub seq: u64, pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tip: Option<String>,
    pub why: String, pub agreements: Vec<SignedAgreement>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub unchanged: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub follow_up_holds: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub blocking_holds: Vec<Value>,
}

pub(crate) fn is_hex(s: &str, len: usize) -> bool { s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) }

fn is_valid_name(s: &str, max: usize, extra: &[u8]) -> bool {
    !s.is_empty() && s.len() <= max && s.as_bytes()[0].is_ascii_alphanumeric() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

pub(crate) fn is_valid_room(s: &str) -> bool { is_valid_name(s, 128, b"._:/-") }
pub(crate) fn is_valid_project(s: &str) -> bool { is_valid_name(s, 64, b"._-") }
fn is_valid_word(s: &str) -> bool { is_valid_name(s, 128, b"._:/@-") }
fn mstr<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn bstr<'a>(block: &'a Outcome, k: &str) -> Option<&'a str> { block.get(k).map(String::as_str) }

fn blocks_scope(project_id: Option<&str>, room: &str) -> Option<String> {
    project_id.filter(|p| !p.trim().is_empty()).map(|pid| crypto::sha256_hex(format!("{pid}\0{room}").as_bytes())[..16].to_string())
}

fn blocks_path_for(store: &ChatStore, project_id: Option<&str>, room: &str) -> PathBuf {
    let s = slug(room);
    store.state_path(MELD_BLOCK_FAMILY, &blocks_scope(project_id, room).map_or_else(|| format!("{s}.jsonl"), |h| format!("{h}-{s}.jsonl")))
}

fn blocks_lock_key(project_id: Option<&str>, room: &str) -> String { format!("meld-block-{}", blocks_scope(project_id, room).unwrap_or_else(|| slug(room))) }

pub fn read_blocks_for(store: &ChatStore, project_id: Option<&str>, room: &str) -> Result<Vec<MeldBlockRow>> {
    let bytes = match fleetd_infra::filecache::read_bounded(&blocks_path_for(store, project_id, room), 16 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    bytes.split(|&b| b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)).map(|l| Ok(serde_json::from_slice::<MeldBlockRow>(l)?)).collect()
}

#[derive(Clone, Debug)]
pub struct JudgeRow {
    pub seat: String, pub block: Outcome, pub tree: Option<String>, pub author: bool,
    pub project: Option<String>, pub repo: Option<String>, pub agreement_v: u8, pub patch: Option<Value>,
}

impl JudgeRow {
    pub fn new(seat: String, block: Outcome, tree: Option<String>, author: bool) -> Self {
        Self { seat, block, tree, author, project: None, repo: None, agreement_v: 1, patch: None }
    }
    fn of(row: &MeldBlockRow) -> Self {
        Self {
            block: meldblock::reported_outcome(&row.text).unwrap_or_default(), project: row.project.clone(), repo: row.repo.clone(),
            agreement_v: row.agreement_v, patch: row.patch.clone(), ..Self::new(row.seat.clone(), Outcome::new(), Some(row.tree.clone()), row.author)
        }
    }
}

pub fn resolve_targets(settings: &AgreementSettings, ctx: &TargetContext<'_>, rows: &[JudgeRow]) -> Vec<JudgeRow> {
    let pick = |opts: [Option<&str>; 3], def: &str| Some(opts.into_iter().flatten().find(|v| !v.is_empty()).unwrap_or(def).to_string());
    rows.iter().map(|row| JudgeRow {
        project: pick([row.project.as_deref(), settings.project.as_deref(), ctx.project_id], "default"),
        repo: pick([row.repo.as_deref(), settings.repo.as_deref(), ctx.repo_id], "repo"), ..row.clone()
    }).collect()
}

fn consent(v: u8, patch: &Option<Value>) -> String {
    canonical_json_bytes(&json!({"v": v, "patch": patch})).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn wording(block: &Outcome) -> [String; 4] {
    [meldblock::normal("bar", bstr(block, "bar")), meldblock::normal("findings", bstr(block, "findings")),
     meldblock::normal("next", bstr(block, "next")), meldblock::falsifier_set(bstr(block, "falsifiers")).join("\u{1}")]
}

fn worded_diffs(last: &BTreeMap<&str, &JudgeRow>) -> (Vec<&'static str>, WordingNotes) {
    let said: BTreeMap<&str, [String; 4]> = last.iter().map(|(&s, r)| (s, wording(&r.block))).collect();
    let (mut order, mut notes) = (Vec::new(), WordingNotes::new());
    for (upper, lower, idx) in WORDED_FIELDS {
        if said.values().map(|w| w[idx].as_str()).collect::<BTreeSet<_>>().len() > 1 {
            order.push(upper);
            notes.insert(upper.into(), last.iter().map(|(&s, r)| (s.into(), r.block.get(lower).cloned())).collect());
        }
    }
    (order, notes)
}

#[derive(Clone, Debug, Default)]
pub struct Verdict {
    pub outcome: String, pub why: String, pub tip: Option<String>, pub tree: Option<String>,
    pub seats: Vec<String>, pub authors: Vec<String>, pub project: Option<String>, pub repo: Option<String>,
    pub agreement_v: u8, pub patch: Option<Value>, pub notes: WordingNotes,
    pub blocking_holds: Vec<Hold>, pub follow_up_holds: Vec<Hold>,
}

#[derive(Clone, Debug)]
pub struct AgreementEntry { pub state: String, pub verdict: Verdict }

fn outcome_of(row: &JudgeRow) -> &str { bstr(&row.block, "outcome").unwrap_or("") }

fn verdict_base(first: &JudgeRow, seats: Vec<String>, authors: Vec<String>) -> Verdict {
    Verdict {
        tip: first.block.get("tip").cloned(), tree: first.tree.clone(), seats, authors, project: first.project.clone(), repo: first.repo.clone(),
        agreement_v: first.agreement_v, patch: (first.agreement_v == 2).then(|| first.patch.clone()).flatten(), ..Verdict::default()
    }
}

pub fn judge(rows: &[JudgeRow], min_seats: usize, holds: &[Hold]) -> Verdict {
    let verdict = holdclass::evaluate_holds(holds);
    let (mut order, mut last): (Vec<&str>, BTreeMap<&str, &JudgeRow>) = (Vec::new(), BTreeMap::new());
    for row in rows {
        if !order.contains(&row.seat.as_str()) { order.push(&row.seat); }
        last.insert(&row.seat, row);
    }
    let v = |outcome: &str, why: String| Verdict { outcome: outcome.into(), why, agreement_v: 1, ..Verdict::default() };
    if last.is_empty() {
        return if verdict.blocked() { Verdict { blocking_holds: verdict.blocking, follow_up_holds: verdict.follow_ups, ..v("HOLD", verdict.why) } }
        else { v("WAITING", "no blocks".into()) };
    }
    let inorder: Vec<&JudgeRow> = order.iter().filter_map(|s| last.get(s).copied()).collect();
    if inorder.iter().any(|r| outcome_of(r) != "AGREED") {
        let why = last.iter().filter(|(_, r)| outcome_of(r) != "AGREED").map(|(seat, r)| match outcome_of(r) {
            "INVALID" => format!("{seat} says INVALID: {}", bstr(&r.block, "why").unwrap_or("")),
            w => format!("{seat} says {w}"),
        }).collect::<Vec<_>>().join("; ");
        return v("SPLIT", why);
    }
    let first = inorder[0];
    let (worded_order, notes) = worded_diffs(&last);
    let mut differ: Vec<&str> = if meldblock::code_tip(bstr(&first.block, "tip")).is_some() { Vec::new() } else { worded_order };
    type JudgeField = (&'static str, fn(&JudgeRow) -> String);
    let keys: [JudgeField; 5] = [
        ("TIP", |r| r.block.get("tip").cloned().unwrap_or_default()), ("TREE", |r| format!("{:?}", r.tree)),
        ("PROJECT", |r| format!("{:?}", r.project)), ("REPO", |r| format!("{:?}", r.repo)), ("AGREEMENT SCOPE", |r| consent(r.agreement_v, &r.patch)),
    ];
    differ.extend(keys.into_iter().filter(|(_, k)| inorder.iter().copied().map(*k).collect::<BTreeSet<_>>().len() > 1).map(|(l, _)| l));
    if !differ.is_empty() { return v("SPLIT", format!("the seats' blocks differ on {}", differ.join(", "))); }
    let seats: Vec<String> = last.keys().map(|s| (*s).into()).collect();
    let authors: Vec<String> = last.iter().filter(|(_, r)| r.author).map(|(s, _)| (*s).into()).collect();
    let blocked = verdict.blocked();
    let state = Verdict { notes, follow_up_holds: verdict.follow_ups, ..verdict_base(first, seats, authors) };
    if blocked { return Verdict { outcome: "HOLD".into(), why: verdict.why, blocking_holds: verdict.blocking, ..state }; }
    let (outcome, why) = if state.seats.len() < min_seats { ("WAITING", format!("{} of {min_seats} seats have agreed", state.seats.len())) }
        else if state.seats.iter().all(|s| state.authors.contains(s)) { ("WAITING", "every seat so far wrote this tip; it needs one that did not".into()) }
        else { ("AGREED", String::new()) };
    Verdict { outcome: outcome.into(), why, ..state }
}

type TargetKey = (Option<String>, Option<String>, String, Option<String>, String);
type NormKey = (Option<[String; 4]>, String, Option<String>, Option<String>, Option<String>, String);

fn target_key(v: &Verdict) -> TargetKey {
    (v.project.clone(), v.repo.clone(), v.tip.clone().unwrap_or_default(), (v.agreement_v == 2).then(|| v.tree.clone()).flatten(), consent(v.agreement_v, &v.patch))
}

fn norm_of(row: &JudgeRow) -> NormKey {
    let tip = row.block.get("tip").cloned().unwrap_or_default();
    (meldblock::code_tip(Some(&tip)).is_none().then(|| wording(&row.block)), tip, row.tree.clone(), row.project.clone(), row.repo.clone(), consent(row.agreement_v, &row.patch))
}

pub fn agreements_of(rows: &[JudgeRow], min_seats: usize, holds: &[Hold]) -> (Option<Verdict>, Vec<AgreementEntry>) {
    if rows.is_empty() { return (None, Vec::new()); }
    type LastRow<'a> = (&'a JudgeRow, NormKey, &'a str, bool);
    let (mut agreed, mut last): (Vec<(TargetKey, Verdict)>, BTreeMap<&str, LastRow<'_>>) = (Vec::new(), BTreeMap::new());
    let (mut norm_counts, mut non_agreed, mut non_authors) = (BTreeMap::new(), BTreeSet::new(), 0usize);
    for row in rows {
        let (seat, outcome, author, norm) = (row.seat.as_str(), outcome_of(row), row.author, norm_of(row));
        if let Some((_, pnorm, pout, pauth)) = last.get(seat) {
            if let Some(c) = norm_counts.get_mut(pnorm) { *c -= 1; if *c == 0 { norm_counts.remove(pnorm); } }
            if *pout != "AGREED" { non_agreed.remove(seat); }
            if !*pauth { non_authors -= 1; }
        }
        *norm_counts.entry(norm.clone()).or_insert(0) += 1;
        if outcome != "AGREED" { non_agreed.insert(seat); }
        if !author { non_authors += 1; }
        last.insert(seat, (row, norm, outcome, author));
        if non_agreed.is_empty() && norm_counts.len() == 1 && last.len() >= min_seats && non_authors > 0 {
            let first = last.values().next().expect("non-empty").0;
            let state = Verdict {
                outcome: "AGREED".into(),
                ..verdict_base(first, last.keys().map(|s| (*s).into()).collect(), last.iter().filter(|(_, it)| it.3).map(|(s, _)| (*s).into()).collect())
            };
            let tkey = target_key(&state);
            if let Some(slot) = agreed.iter_mut().find(|(k, _)| *k == tkey) { slot.1 = state; } else { agreed.push((tkey, state)); }
        }
    }
    let current = judge(rows, min_seats, holds);
    let cur_key = target_key(&current);
    let out = agreed.into_iter().map(|(target, state)| {
        let standing = current.outcome == "AGREED" && cur_key == target;
        AgreementEntry { state: if standing { "AGREED" } else { "RETRACTED" }.into(), verdict: if standing { current.clone() } else { state } }
    }).collect();
    (Some(current), out)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RoomRecord {
    pub outcome: String, pub why: String, pub tip: Option<String>, pub seats: Vec<String>, pub heard: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] pub notes: WordingNotes,
    #[serde(skip)] pub blocking_holds: Vec<Hold>, #[serde(skip)] pub follow_up_holds: Vec<Hold>,
}

const ROOM_HOLDS_CACHE_CAP: usize = 64;
const ROOM_HOLDS_MAX_BYTES: usize = 4 << 20;

#[derive(Default)]
struct CachedRoomHolds {
    dev: u64,
    ino: u64,
    off: u64,
    probe: Vec<u8>,
    state: RoomHoldsState,
    bytes: usize,
}

#[derive(Default)]
struct RoomHoldsCache {
    seq: u64,
    bytes: usize,
    by_path: BTreeMap<PathBuf, (u64, CachedRoomHolds)>,
}

impl RoomHoldsCache {
    fn evict(&mut self, path: &Path) -> Option<CachedRoomHolds> {
        let (_, entry) = self.by_path.remove(path)?;
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        Some(entry)
    }

    fn store(&mut self, path: PathBuf, entry: CachedRoomHolds) {
        self.evict(&path);
        if entry.bytes > ROOM_HOLDS_MAX_BYTES {
            return;
        }
        while self.by_path.len() >= ROOM_HOLDS_CACHE_CAP
            || self.bytes.saturating_add(entry.bytes) > ROOM_HOLDS_MAX_BYTES
        {
            let Some(victim) = self.by_path.iter().min_by_key(|(_, (s, _))| *s).map(|(k, _)| k.clone()) else {
                break;
            };
            self.evict(&victim);
        }
        self.seq = self.seq.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(entry.bytes);
        self.by_path.insert(path, (self.seq, entry));
    }
}

static ROOM_HOLDS_CACHE: OnceLock<Mutex<RoomHoldsCache>> = OnceLock::new();

fn room_holds_cache() -> &'static Mutex<RoomHoldsCache> {
    ROOM_HOLDS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let cache = ROOM_HOLDS_CACHE.get()?;
            let r = fleetd_infra::heap::Reading::new(
                "chat.agreement.room_holds",
                "agreement.rs:ROOM_HOLDS_CACHE",
                "ROOM_HOLDS_CACHE_CAP / ROOM_HOLDS_MAX_BYTES",
            )
            .bound(ROOM_HOLDS_CACHE_CAP)
            .bound_bytes(ROOM_HOLDS_MAX_BYTES as u64);
            Some(vec![r.read(cache, |r, c| r.entries(c.by_path.len()).bytes(c.bytes as u64))])
        });
        Mutex::new(RoomHoldsCache::default())
    })
}

fn folded_room_holds(store: &ChatStore, room: &str) -> RoomHoldsState {
    let Ok(resolved) = store.resolve_dm_target(room) else { return RoomHoldsState::default() };
    let path = store.room_path(&resolved);
    let Ok(Some(file)) = crate::read::open_room(&path) else {
        room_holds_cache().lock().unwrap_or_else(|e| e.into_inner()).evict(&path);
        return RoomHoldsState::default();
    };
    let Ok(meta) = file.metadata() else {
        room_holds_cache().lock().unwrap_or_else(|e| e.into_inner()).evict(&path);
        return RoomHoldsState::default();
    };
    let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
    let prior = room_holds_cache().lock().unwrap_or_else(|e| e.into_inner()).evict(&path);
    let mut cached = match prior {
        Some(c)
            if c.dev == dev
                && c.ino == ino
                && c.off <= len
                && crate::search_cache::file_probe(&file, c.off).as_deref() == Some(c.probe.as_slice()) =>
        {
            c
        }
        _ => CachedRoomHolds { dev, ino, ..CachedRoomHolds::default() },
    };
    let mut trailing: Option<RoomHoldsState> = None;
    if len > cached.off {
        let Ok(new_off) = crate::read::each_object_from(&file, cached.off, |terminated, obj| {
            if terminated {
                cached.state.feed_row(&obj);
            } else {
                trailing.get_or_insert_with(|| cached.state.clone()).feed_row(&obj);
            }
        }) else {
            return RoomHoldsState::default();
        };
        if new_off != cached.off {
            cached.off = new_off;
            cached.probe = crate::search_cache::file_probe(&file, cached.off).unwrap_or_default();
            cached.bytes = std::mem::size_of::<CachedRoomHolds>()
                + path.as_os_str().len()
                + cached.probe.capacity()
                + cached.state.approx_bytes();
        }
    }
    let out = trailing.unwrap_or_else(|| cached.state.clone());
    room_holds_cache().lock().unwrap_or_else(|e| e.into_inner()).store(path, cached);
    out
}

pub fn room_holds(store: &ChatStore, room: &str, rows: &[MeldBlockRow]) -> Vec<Hold> {
    let state = folded_room_holds(store, room);
    let heard: Vec<HeardAgreed> = rows.iter()
        .filter(|r| meldblock::reported_outcome(&r.text).and_then(|b| b.get("outcome").cloned()).as_deref() == Some("AGREED"))
        .map(|r| HeardAgreed { seat: r.seat.clone(), at: fleetd_infra::time::UtcTimestamp::parse_iso_utc(&r.ts).map(|t| t.as_unix_f64() as i64) }).collect();
    state.finish(&heard)
}

fn evaluate_rows(store: &ChatStore, settings: &AgreementSettings, ctx: &TargetContext<'_>, room: &str, rows: &[MeldBlockRow]) -> (Option<Verdict>, Vec<AgreementEntry>) {
    agreements_of(&resolve_targets(settings, ctx, &rows.iter().map(JudgeRow::of).collect::<Vec<_>>()), settings.min_seats, &room_holds(store, room, rows))
}

pub fn room_record_with(store: &ChatStore, state_root: &Path, ctx: &TargetContext<'_>, room: &str) -> Result<RoomRecord> {
    room_record_of_rows(store, state_root, ctx, room, &read_blocks_for(store, ctx.project_id, room)?)
}

/// The same record from block rows the caller already read: a reader walking `meld_blocks` itself, whose file names are
/// scoped by a caller project the rows do not record (`blocks_path_for`), judges each file it read by this one rule.
pub fn room_record_of_rows(store: &ChatStore, state_root: &Path, ctx: &TargetContext<'_>, room: &str, rows: &[MeldBlockRow]) -> Result<RoomRecord> {
    let settings = load_settings(state_root)?;
    if rows.is_empty() {
        return Ok(RoomRecord { outcome: "WAITING".into(), why: "fleetd has heard no block in this room".into(), ..RoomRecord::default() });
    }
    let cur = evaluate_rows(store, &settings, ctx, room, rows).0.unwrap_or_else(|| Verdict { outcome: "WAITING".into(), why: "fleetd has heard no block in this room".into(), ..Verdict::default() });
    Ok(RoomRecord {
        outcome: cur.outcome, why: cur.why, tip: cur.tip, seats: cur.seats,
        heard: rows.iter().map(|r| r.seat.clone()).collect::<BTreeSet<_>>().into_iter().collect(),
        notes: cur.notes, blocking_holds: cur.blocking_holds, follow_up_holds: cur.follow_up_holds,
    })
}

pub fn heard(store: &ChatStore, seat: &str, room: &str, block: &str) -> Result<bool> { heard_in(store, None, seat, room, block) }
pub fn heard_in(store: &ChatStore, project_id: Option<&str>, seat: &str, room: &str, block: &str) -> Result<bool> {
    Ok(read_blocks_for(store, project_id, room)?.iter().any(|r| r.seat == seat && r.text == block))
}

pub fn scope_digest(binding: &str, domain: &str, project: &str, repo: &str, target_ref: &str) -> String {
    crypto::sha256_hex(&canonical_json_bytes(&json!({"binding": binding, "domain": domain, "project": project, "repo": repo, "target_ref": target_ref})).unwrap_or_default())
}

pub(crate) fn encode_b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let t = ((c[0] as u32) << 16) | ((*c.get(1).unwrap_or(&0) as u32) << 8) | (*c.get(2).unwrap_or(&0) as u32);
        out.push(T[((t >> 18) & 63) as usize] as char); out.push(T[((t >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((t >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(t & 63) as usize] as char } else { '=' });
    }
    out
}

pub(crate) fn decode_b64_strict(input: &str) -> Option<Vec<u8>> {
    let (chunks, []) = input.as_bytes().as_chunks::<4>() else { return None; };
    if chunks.is_empty() { return None; }
    let val = |b: u8| match b {
        b'A'..=b'Z' => Some((b - b'A') as u32), b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32), b'+' => Some(62), b'/' => Some(63), _ => None,
    };
    let mut out = Vec::with_capacity(chunks.len() * 3);
    for (idx, &[c0, c1, c2, c3]) in chunks.iter().enumerate() {
        let (last, a, b) = (idx + 1 == chunks.len(), val(c0)?, val(c1)?);
        out.push(((a << 2) | (b >> 4)) as u8);
        match (c2, c3) {
            (b'=', b'=') if last && b & 15 == 0 => {}
            (c2, b'=') if last => { let c = val(c2)?; if c & 3 != 0 { return None; } out.push((((b & 15) << 4) | (c >> 2)) as u8); }
            (c2, c3) => { let (c, d) = (val(c2)?, val(c3)?); out.extend_from_slice(&[(((b & 15) << 4) | (c >> 2)) as u8, (((c & 3) << 6) | d) as u8]); }
        }
    }
    (encode_b64(&out) == input).then_some(out)
}

fn valid_target_ref(r: &str) -> bool {
    r.starts_with("refs/heads/") && !r.ends_with(['/', '.'])
        && !["..", "@{", "//", "\\", "~", "^", ":", "?", "*", "["].iter().any(|b| r.contains(b))
        && !r.bytes().any(|b| b <= 32 || b == 127) && !r.split('/').any(|p| p.starts_with('.') || p.ends_with(".lock"))
}

fn has_exact_keys(m: &Map<String, Value>, expected: &[&str]) -> bool { m.len() == expected.len() && expected.iter().all(|k| m.contains_key(*k)) }

fn validate_record_inner(text: &str, require_v2: bool) -> Result<(u64, Value)> {
    let bad = |d: &str| ChatError::MeldProtocol(d.into());
    let doc = fleetd_infra::json::decode_strict(text.as_bytes()).map_err(|_| bad("the record is not valid JSON or has duplicate fields"))?;
    let obj = doc.as_object().ok_or_else(|| bad("the record is not an object"))?;
    let check_all = |fields: &[&str], pred: fn(&str) -> bool, suffix: &str| -> Result<()> {
        for &f in fields { if !mstr(obj, f).is_some_and(pred) { return Err(bad(&format!("{f} {suffix}"))); } }
        Ok(())
    };
    let v = obj.get("v").and_then(Value::as_u64).filter(|&v| if require_v2 { v == 2 } else { v == 1 || v == 2 })
        .ok_or_else(|| bad(if require_v2 { "record version must be 2" } else { "record version must be 1 or 2" }))?;
    let expected: BTreeSet<&str> = RECORD_BASE_FIELDS.into_iter().chain((v == 2).then_some(PATCH_FIELDS).into_iter().flatten()).collect();
    if let Some(extra) = obj.keys().map(String::as_str).find(|k| !expected.contains(k)) { return Err(bad(&format!("unknown field {extra}"))); }
    if let Some(miss) = expected.iter().find(|f| !obj.contains_key(**f)) { return Err(bad(&format!("the record lacks {miss}"))); }
    check_all(&["domain", "agreement_id", "project", "repo", "room"], is_valid_word, "is not a name")?;
    if obj.get("version").and_then(Value::as_u64).is_none_or(|n| n < 1) { return Err(bad("version must be a whole number from 1")); }
    if !matches!(mstr(obj, "state"), Some("AGREED" | "RETRACTED")) { return Err(bad("state is not AGREED or RETRACTED")); }
    check_all(&["tip", "tree"], |s| is_hex(s, 40), "must be full lowercase 40-hex")?;
    for f in ["seats", "authors"] {
        let arr = obj.get(f).and_then(Value::as_array).ok_or_else(|| bad(&format!("{f} must be a list of names")))?;
        let mut seen = BTreeSet::new();
        for item in arr {
            let n = item.as_str().filter(|s| is_valid_word(s)).ok_or_else(|| bad(&format!("{f} must be a list of names")))?;
            if !seen.insert(n) { return Err(bad(&format!("{f} names one seat twice"))); }
        }
    }
    if v == 2 {
        check_all(&["base", "base_tree", "patch_id"], |s| is_hex(s, 40), "must be full lowercase 40-hex")?;
        check_all(&["delta_sha256", "scope_digest"], |s| is_hex(s, 64), "must be lowercase SHA256")?;
        if mstr(obj, "binding") != Some("lane-patch") || mstr(obj, "delta_algorithm") != Some(DELTA_ALGORITHM) {
            return Err(bad("v2 requires lane-patch and the canonical delta algorithm"));
        }
        let target_ref = mstr(obj, "target_ref").filter(|s| valid_target_ref(s)).ok_or_else(|| bad("target_ref must be a valid full branch ref"))?;
        if mstr(obj, "scope_digest") != Some(scope_digest("lane-patch", mstr(obj, "domain").unwrap_or(""), mstr(obj, "project").unwrap_or(""), mstr(obj, "repo").unwrap_or(""), target_ref).as_str()) {
            return Err(bad("scope_digest differs from static signature scope"));
        }
        let files = obj.get("files").and_then(Value::as_array).filter(|a| !a.is_empty() && obj["base"] != obj["tip"] && obj["base_tree"] != obj["tree"])
            .ok_or_else(|| bad("an empty patch cannot authorize a LAND"))?;
        let (zero, mut prev) = ("0".repeat(40), None::<Vec<u8>>);
        for entry in files {
            let eo = entry.as_object().filter(|eo| has_exact_keys(eo, &["path_b64", "old_mode", "new_mode", "old_oid", "new_oid"]))
                .ok_or_else(|| bad("file entries must contain exactly path_b64, old/new mode and old/new oid"))?;
            let path = eo["path_b64"].as_str().and_then(decode_b64_strict).ok_or_else(|| bad("path_b64 is not standard base64"))?;
            if path.is_empty() || path[0] == b'/' || path.contains(&0) || path.split(|&b| b == b'/').any(|p| p.is_empty() || p == b"." || p == b".." || p.eq_ignore_ascii_case(b".git")) {
                return Err(bad("file path must be a nonempty safe raw Git path"));
            }
            if prev.as_ref().is_some_and(|p| p.as_slice() >= path.as_slice()) { return Err(bad("file paths must be unique and sorted by decoded bytes")); }
            prev = Some(path);
            let [om, nm, oo, no] = ["old_mode", "new_mode", "old_oid", "new_oid"].map(|k| eo[k].as_str().unwrap_or(""));
            for (m, o) in [(om, oo), (nm, no)] {
                if !matches!(m, "000000" | "100644" | "100755" | "120000" | "160000") || !is_hex(o, 40) { return Err(bad("file modes and full object ids are malformed")); }
                if (m == "000000") != (o == zero) { return Err(bad("absent file must have zero mode and zero object id")); }
            }
            if (om, oo) == (nm, no) { return Err(bad("file entry changes nothing")); }
        }
    }
    Ok((v, doc))
}

pub fn validate_v2_record(text: &str) -> Result<Value> { Ok(validate_record_inner(text, true)?.1) }

pub fn build_record(domain: &str, room: &str, project: Option<&str>, repo: Option<&str>, seq: u64, issued_at: &str, entry: &AgreementEntry) -> Result<String> {
    let (judged, version) = (&entry.verdict, if entry.verdict.agreement_v == 2 { 2u8 } else { 1u8 });
    let tip = judged.tip.as_deref().unwrap_or("");
    let mut identity = format!("{domain}\0{room}\0{tip}");
    if version == 2 { identity.push('\0'); identity.push_str(&serde_json::to_string(&json!([project, repo, judged.tree, consent(version, &judged.patch)]))?); }
    let agr_id = format!("agr_{}", &crypto::sha256_hex(identity.as_bytes())[..24]);
    let mut doc = Map::from_iter([
        ("v".into(), json!(version)), ("domain".into(), json!(domain)), ("agreement_id".into(), json!(agr_id)),
        ("version".into(), json!(seq)), ("state".into(), json!(entry.state)), ("project".into(), json!(project)),
        ("repo".into(), json!(repo)), ("tip".into(), json!(tip)), ("tree".into(), json!(judged.tree)),
        ("seats".into(), json!(judged.seats)), ("authors".into(), json!(judged.authors)), ("room".into(), json!(room)), ("issued_at".into(), json!(issued_at)),
    ]);
    if let (2, Some(Value::Object(pm))) = (version, &judged.patch) { doc.extend(pm.clone()); }
    let text = String::from_utf8_lossy(&canonical_json_bytes(&Value::Object(doc))?).into_owned();
    if version == 2 { validate_v2_record(&text)?; }
    Ok(text)
}

#[allow(clippy::too_many_arguments)]
fn build_reply_with(store: &ChatStore, state_root: &Path, ctx: &TargetContext<'_>, room: &str, rows: &[MeldBlockRow], publisher: Option<&Publisher>, wait: bool, force: bool, sign: bool, unchanged: Option<String>) -> Result<AgreementReply> {
    let settings = load_settings(state_root)?;
    let (cur_opt, entries) = evaluate_rows(store, &settings, ctx, room, rows);
    let current = cur_opt.unwrap_or_else(|| Verdict { outcome: "WAITING".into(), why: "no blocks".into(), ..Verdict::default() });
    let (seq, issued_at) = rows.last().map_or((0, "1970-01-01T00:00:00Z"), |r| (r.seq, r.ts.as_str()));
    let mut items = entries.iter().map(|entry| {
        let (proj, repo) = (entry.verdict.project.as_deref(), entry.verdict.repo.as_deref());
        Ok(PublishItem { project: proj.unwrap_or("").into(), repo: repo.unwrap_or("repo").into(), record: build_record(ctx.domain_id, room, proj, repo, seq, issued_at, entry)?, first: entry.state == "AGREED", ahead: false })
    }).collect::<Result<Vec<_>>>()?;
    let budget = if wait { settings.publish_wait_s } else { 0.0 };
    let got: Vec<(String, String)> = match publisher {
        Some(p) => { p.submit(&settings, &mut items, force); p.wait(&settings, &items, budget) }
        None if settings.client_root.as_deref().is_none_or(str::is_empty) => items.iter().map(|i| (format!("failed: no client_root in {SETTINGS_FILE}; carry the record yourself"), i.record.clone())).collect(),
        None => { let eph = Publisher::new(state_root); eph.submit(&settings, &mut items, force); let res = eph.wait(&settings, &items, budget); eph.stop(); res }
    };
    let agreements = got.into_iter().zip(entries).map(|((publish, record), entry)| {
        let signature = sign.then(|| sign_record_for_root(state_root, &record)).transpose()?;
        Ok(SignedAgreement { record, signature, state: entry.state, tip: entry.verdict.tip.unwrap_or_default(), publish })
    }).collect::<Result<Vec<_>>>()?;
    Ok(AgreementReply {
        room: room.into(), seq, outcome: current.outcome, tip: current.tip, why: current.why, agreements, unchanged,
        follow_up_holds: current.follow_up_holds.iter().map(Hold::json).collect(), blocking_holds: current.blocking_holds.iter().map(Hold::json).collect(),
    })
}

/// Validate a block submission, returning `(prior_error_code, detail)` on refusal.
pub(crate) fn validate_block_submission_coded(ctx: &TargetContext<'_>, sub: &BlockSubmission) -> std::result::Result<ParsedOutcomeBlock, (&'static str, String)> {
    let scope_err = |msg: &str| Err(("invalid_agreement_scope", msg.to_string()));
    if !is_valid_room(&sub.room) { return Err(("invalid_room", "room must be a plain name".into())); }
    let parsed = match meldblock::parse_outcome(&sub.text) { (Some(p), _) => p, (None, why) => return Err(("block_refused", why.unwrap_or_default())) };
    let Some(tip) = meldblock::code_tip(bstr(&parsed, "tip")) else {
        return Err(("block_refused", format!("TIP {} is not a commit: an agreement to land binds one full commit id", bstr(&parsed, "tip").unwrap_or("").chars().take(40).collect::<String>())));
    };
    if !is_hex(&sub.tree, 40) { return Err(("invalid_tree", "tree must be the tip's full tree id".into())); }
    if sub.project.as_deref().is_some_and(|p| !is_valid_project(p)) || sub.repo.as_deref().is_some_and(|r| !is_valid_project(r)) {
        return Err(("invalid_target", "project and repo are the names fabd has for them".into()));
    }
    if sub.agreement_v != 1 && sub.agreement_v != 2 { return scope_err("agreement_v must be 1 or 2"); }
    if sub.agreement_v == 1 && sub.patch.is_some() { return scope_err("patch requires explicit agreement_v: 2"); }
    if sub.agreement_v == 2 {
        let (Some(proj), Some(repo)) = (&sub.project, &sub.repo) else { return scope_err("v2 requires explicit project and repo on every block"); };
        if !sub.patch.as_ref().and_then(Value::as_object).is_some_and(|pm| has_exact_keys(pm, &PATCH_FIELDS)) {
            return Err(("invalid_agreement_scope", format!("patch must name exactly {}", PATCH_FIELDS.join(", "))));
        }
        let probe = AgreementEntry {
            state: "AGREED".into(),
            verdict: Verdict {
                outcome: "AGREED".into(), tip: Some(tip.clone()), tree: Some(sub.tree.clone()), seats: vec![sub.seat.clone()],
                authors: if sub.author { vec![sub.seat.clone()] } else { Vec::new() }, project: Some(proj.clone()), repo: Some(repo.clone()),
                agreement_v: 2, patch: sub.patch.clone(), ..Verdict::default()
            },
        };
        build_record(ctx.domain_id, &sub.room, Some(proj), Some(repo), 1, "0", &probe).map_err(|e| ("invalid_agreement_scope", e.to_string()))?;
    }
    let field = |k: &str| parsed.get(k).cloned().filter(|v| !v.is_empty());
    Ok(ParsedOutcomeBlock { outcome: parsed.get("outcome").cloned().unwrap_or_default(), tip, bar: field("bar"), findings: field("findings"), next: field("next"), falsifiers: field("falsifiers") })
}

pub fn submit_block_with(store: &ChatStore, state_root: &Path, ctx: &TargetContext<'_>, sub: &BlockSubmission, publisher: Option<&Publisher>) -> Result<AgreementReply> {
    let parsed = validate_block_submission_coded(ctx, sub).map_err(|(code, msg)| if code == "block_refused" { ChatError::MeldProtocol(msg) } else { ChatError::InvalidInput(msg) })?;
    let _lock = store.room_lock(&blocks_lock_key(ctx.project_id, &sub.room))?;
    let mut rows = read_blocks_for(store, ctx.project_id, &sub.room)?;
    let same_payload = |r: &MeldBlockRow| r.seat == sub.seat && r.author == sub.author && r.tree == sub.tree && r.text == sub.text
        && r.project == sub.project && r.repo == sub.repo && r.agreement_v == sub.agreement_v && r.patch == sub.patch;
    let reply = |rows: &[MeldBlockRow], u| build_reply_with(store, state_root, ctx, &sub.room, rows, publisher, true, false, false, u);
    if let Some((k, prior)) = sub.key.as_deref().and_then(|k| rows.iter().find(|r| r.key.as_deref() == Some(k)).map(|p| (k, p))) {
        if same_payload(prior) { return reply(&rows, None); }
        return Err(ChatError::KeyReused(format!("meld.block key {k:?} was already used with a different payload")));
    }
    if rows.iter().rfind(|r| r.seat == sub.seat).is_some_and(same_payload) { return reply(&rows, Some(format!("{}'s block at tree {}, word for word", sub.seat, &sub.tree[..12]))); }
    let row = MeldBlockRow {
        seq: rows.last().map(|r| r.seq + 1).unwrap_or(1), ts: now_ts(), room: sub.room.clone(), seat: sub.seat.clone(),
        author: sub.author, tree: sub.tree.clone(), text: sub.text.clone(), block: parsed, key: sub.key.clone(),
        project: sub.project.clone(), repo: sub.repo.clone(), agreement_v: sub.agreement_v, patch: sub.patch.clone(), extra: BTreeMap::new(),
    };
    let path = blocks_path_for(store, ctx.project_id, &sub.room);
    if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
    let mut line = serde_json::to_vec(&row)?;
    line.push(b'\n');
    let mut fh = open_no_follow(&path, OpenOptions::new().create(true).append(true), false)?;
    fh.write_all(&line)?;
    fh.flush()?;
    rows.push(row);
    reply(&rows, None)
}

pub fn room_agreement_with(store: &ChatStore, state_root: &Path, ctx: &TargetContext<'_>, room: &str, publisher: Option<&Publisher>) -> Result<AgreementReply> {
    if !is_valid_room(room) { return Err(ChatError::InvalidInput("room must be a plain name".into())); }
    build_reply_with(store, state_root, ctx, room, &read_blocks_for(store, ctx.project_id, room)?, publisher, true, true, true, None)
}

pub fn load_machine_seed(store: &ChatStore) -> Result<Option<[u8; 32]>> { crate::machinekey::seed(&store.global_dir) }

pub(crate) fn ssh_str(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

pub(crate) fn read_ssh_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let end_len = pos.checked_add(4)?;
    let end = end_len.checked_add(u32::from_be_bytes(buf.get(*pos..end_len)?.try_into().ok()?) as usize)?;
    let slice = buf.get(end_len..end)?;
    *pos = end;
    Some(slice)
}

fn ssh_pack(prefix: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + parts.iter().map(|p| 4 + p.len()).sum::<usize>());
    out.extend_from_slice(prefix);
    for part in parts { ssh_str(&mut out, part); }
    out
}

pub(crate) fn openssh_ed25519_blob(pk: &[u8; 32]) -> Vec<u8> { ssh_pack(b"", &[b"ssh-ed25519", pk.as_slice()]) }
pub fn openssh_public_key_for_pk(pk: &[u8; 32]) -> String { format!("ssh-ed25519 {}", encode_b64(&openssh_ed25519_blob(pk))) }
pub fn signer_name_for_pk(pk: &[u8; 32]) -> String { format!("resident-{}", &crypto::sha256_hex(&openssh_ed25519_blob(pk))[..12]) }
pub fn fingerprint_for_pk(pk: &[u8; 32]) -> String { format!("SHA256:{}", encode_b64(&crypto::sha256(&[&openssh_ed25519_blob(pk)])).trim_end_matches('=')) }

fn sshsig_signing_data(ns: &str, msg: &[u8]) -> Vec<u8> {
    ssh_pack(b"SSHSIG", &[ns.as_bytes(), b"", b"sha512", crypto::sha512(&[msg]).as_slice()])
}

pub fn sshsig_sign_ed25519(seed: &[u8; 32], namespace: &str, msg: &[u8]) -> String {
    let pk_blob = openssh_ed25519_blob(&crypto::ed25519_public_key(seed));
    let sig_blob = ssh_pack(b"", &[b"ssh-ed25519", crypto::ed25519_sign(seed, &sshsig_signing_data(namespace, msg)).as_slice()]);
    let b64 = encode_b64(&ssh_pack(b"SSHSIG\x00\x00\x00\x01", &[pk_blob.as_slice(), namespace.as_bytes(), b"", b"sha512", sig_blob.as_slice()]));
    let mut pem = String::from("-----BEGIN SSH SIGNATURE-----\n");
    for c in b64.as_bytes().chunks(70) { if let Ok(l) = std::str::from_utf8(c) { pem.push_str(l); pem.push('\n'); } }
    pem.push_str("-----END SSH SIGNATURE-----\n");
    pem
}

pub fn record_namespace(text: &str) -> Result<&'static str> {
    Ok(if validate_record_inner(text, false)?.0 == 2 { SIGNATURE_NAMESPACE_V2 } else { SIGNATURE_NAMESPACE })
}

pub fn sign_record_for_root(root: &Path, text: &str) -> Result<String> {
    let seed = crate::machinekey::ensure(root).inspect_err(|_| crate::machinekey::note_failure())?;
    Ok(sshsig_sign_ed25519(&seed, record_namespace(text)?, text.as_bytes()))
}

pub fn signer_public_key_for_root(root: &Path) -> Result<String> {
    Ok(openssh_public_key_for_pk(&crypto::ed25519_public_key(&crate::machinekey::ensure(root)?)))
}

#[cfg(all(test, target_os = "linux"))]
mod room_holds_rchar_tests {
    use super::*;

    #[test]
    fn room_holds_scans_room_incrementally_across_meld_blocks() {
        let root = std::env::temp_dir().join(format!("g5-chat-room-holds-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat_dir, global_dir) = (root.join("chat"), root.join("global"));
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(&global_dir).unwrap();
        // Cap rows::read_checked at 256 KiB so the 3 MiB fixture mirrors an oversized live room.
        std::fs::write(global_dir.join("settings.json"), r#"{"chat.rows_hold_bytes":262144}"#).unwrap();
        let store = ChatStore::new(&chat_dir, &global_dir);
        let room_path = store.room_path("work-room");

        let pad = "z".repeat(1200);
        let append_row = |path: &Path, from: &str, ts: &str, text: &str, marker: Option<&str>| {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).append(true);
            let mut f = fleetd_infra::fs::open_no_follow(path, &mut opts, false).unwrap();
            let mut obj = json!({"from": from, "ts": ts, "text": text});
            if let Some(m) = marker {
                obj["meld_marker"] = json!(m);
            }
            writeln!(f, "{obj}").unwrap();
        };
        {
            let mut f = std::fs::File::create(&room_path).unwrap();
            for i in 0..2500u64 {
                writeln!(
                    f,
                    "{}",
                    json!({"from": "seat-a", "ts": "2026-12-23T10:00:00Z", "text": format!("chatter {i} {pad}")})
                )
                .unwrap();
            }
        }
        append_row(&room_path, "seat-a", "2026-12-23T11:00:00Z", "@seat-b [MELD e:5] PROBLEM: review x [HOLD]", None);
        append_row(&room_path, "seat-b", "2026-12-23T11:01:00Z", "@seat-a [MELD e:5] HOLD class=silent: missing check [HOLD]", Some("HOLD"));
        let len = std::fs::metadata(&room_path).unwrap().len();
        assert!(len > 3_000_000, "fixture too small: {len}");

        let cold = room_holds(&store, "work-room", &[]);
        assert_eq!(cold.len(), 1);
        assert!(cold[0].blocking && cold[0].hold_class == holdclass::SILENT);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        // 2 unchanged warm calls
        assert_eq!(room_holds(&store, "work-room", &[]), cold);
        assert_eq!(room_holds(&store, "work-room", &[]), cold);
        // Append follow-up hold
        append_row(&room_path, "seat-c", "2026-12-23T11:02:00Z", "@seat-a [MELD e:5] HOLD class=follow-up: tidy later [HOLD]", Some("HOLD"));
        let after_fu = room_holds(&store, "work-room", &[]);
        assert_eq!(after_fu.len(), 2);
        // Append DONE AGREED from seat-b -> clears blocking hold, keeps follow-up
        append_row(&room_path, "seat-b", "2026-12-23T11:03:00Z", "@seat-a [MELD e:5] MELD OUTCOME: AGREED | BAR: ok [DONE]", Some("DONE"));
        let after_done = room_holds(&store, "work-room", &[]);
        assert_eq!(after_done.len(), 1);
        assert!(!after_done[0].blocking && after_done[0].hold_class == holdclass::FOLLOW_UP);
        // Append new PROBLEM seed + new IRREVERSIBLE hold -> resets prior follow-up
        append_row(&room_path, "seat-a", "2026-12-23T11:04:00Z", "@seat-b [MELD e:6] PROBLEM: new topic [HOLD]", None);
        append_row(&room_path, "seat-b", "2026-12-23T11:05:00Z", "@seat-a [MELD e:6] HOLD class=irreversible: drops data [HOLD]", Some("HOLD"));
        let after_seed = room_holds(&store, "work-room", &[]);
        assert_eq!(after_seed.len(), 1);
        assert!(after_seed[0].blocking && after_seed[0].hold_class == holdclass::IRREVERSIBLE);

        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 256 * 1024,
            "5 incremental room_holds calls over {len}-byte room read {warm_rchar} B (must be < 256 KiB)"
        );

        // Truncation/rewrite must reset cached holds cleanly.
        std::fs::write(&room_path, "").unwrap();
        append_row(&room_path, "seat-a", "2026-12-23T12:00:00Z", "@seat-b [MELD e:7] PROBLEM: fresh [HOLD]", None);
        assert!(room_holds(&store, "work-room", &[]).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settled_blocks_and_agreement_settings_hit_cache() {
        let root = std::env::temp_dir().join(format!("g5-chat-agree-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat = root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        let store = ChatStore::new(&chat, &root);
        let bp = blocks_path_for(&store, None, "work-room");
        std::fs::create_dir_all(bp.parent().unwrap()).unwrap();
        let pad = "p".repeat(16_384);
        let row = json!({
            "seq": 1, "ts": "2026-12-23T10:00:00Z", "room": "work-room", "seat": "a",
            "author": true, "tree": "0".repeat(40), "text": pad,
            "block": {"outcome": "AGREED", "tip": "0".repeat(40)}
        });
        std::fs::write(&bp, format!("{row}\n")).unwrap();
        std::fs::write(root.join("agreement.json"), json!({"min_seats": 2}).to_string()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        assert_eq!(read_blocks_for(&store, None, "work-room").unwrap().len(), 1);
        assert_eq!(load_settings(&root).unwrap().min_seats, 2);
        if let Some(r0) = fleetd_infra::proc::thread_read_bytes() {
            for _ in 0..10 {
                assert_eq!(read_blocks_for(&store, None, "work-room").unwrap().len(), 1);
                assert_eq!(load_settings(&root).unwrap().min_seats, 2);
            }
            let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(r0).saturating_sub(r0);
            assert!(delta < 32_768, "10 settled agreement reads must hit cache (read {delta} B)");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
