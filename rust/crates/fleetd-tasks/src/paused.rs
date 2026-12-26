
use crate::owner::py;
use crate::record::{owner_of, s, status, Record, Row};
use crate::settings::Settings;
use crate::verbs::CLAIM_REF;
use fleetd_infra::filecache::{hold_newest, touch, FileStamp};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const LANE_CONFIG_MAX_BYTES: u64 = 1 << 20;
const PACKED_REFS_MAX_BYTES: u64 = 16 << 20;
const LANE_BINDINGS_CACHE_CAP: usize = 256;
const PACKED_LANE_REFS_CACHE_CAP: usize = 32;

struct ConfigMeta {
    bindings: Arc<Vec<(String, String)>>,
    has_include: bool,
    truncated: bool,
}

struct LaneBindingsEntry {
    path: PathBuf,
    stamp: FileStamp,
    meta: Arc<ConfigMeta>,
    bytes: usize,
}

struct PackedLaneRefsEntry {
    path: PathBuf,
    stamp: FileStamp,
    refs: Arc<BTreeMap<String, String>>,
    bytes: usize,
}

static LANE_BINDINGS_CACHE: OnceLock<Mutex<Vec<LaneBindingsEntry>>> = OnceLock::new();
static PACKED_LANE_REFS_CACHE: OnceLock<Mutex<Vec<PackedLaneRefsEntry>>> = OnceLock::new();

fn lane_bindings_cache() -> &'static Mutex<Vec<LaneBindingsEntry>> {
    LANE_BINDINGS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "tasks.paused.lane_bindings",
                "paused.rs:LANE_BINDINGS_CACHE",
                "settled .git/config lane-binding and [include probe cache",
            )
            .bound(LANE_BINDINGS_CACHE_CAP);
            let Some(held) = LANE_BINDINGS_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: usize = c.iter().map(|e| e.bytes).sum();
                r.entries(c.len()).bytes(bytes as u64)
            })])
        });
        Mutex::new(Vec::new())
    })
}

fn packed_lane_refs_cache() -> &'static Mutex<Vec<PackedLaneRefsEntry>> {
    PACKED_LANE_REFS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "tasks.paused.packed_lane_refs",
                "paused.rs:PACKED_LANE_REFS_CACHE",
                "settled packed-refs lane-only cache",
            )
            .bound(PACKED_LANE_REFS_CACHE_CAP);
            let Some(held) = PACKED_LANE_REFS_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: usize = c.iter().map(|e| e.bytes).sum();
                r.entries(c.len()).bytes(bytes as u64)
            })])
        });
        Mutex::new(Vec::new())
    })
}

fn seat_family(state_root: &Path, global: &Path, seat: &str) -> Option<String> {
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), state_root.join("seats"));
    let from_memo = |root: &Path| {
        crate::custodyserve::slots_memo(root, seat, fleetd_infra::time::now_epoch(), 300.0)
            .0
            .and_then(|m| m.get("family").and_then(Value::as_str).map(str::to_owned))
    };
    match register.get_map(seat) {
        Ok(Some(map)) => {
            let record = Value::Object(map);
            fleetd_seats::identity::family_of(&record).or_else(|| from_memo(state_root).or_else(|| from_memo(global)))
        }
        // Unreadable or absent record: the slots memo is the only reader left, else UNKNOWN (None).
        _ => from_memo(state_root).or_else(|| from_memo(global)),
    }
}

fn family_dry(global: &Path, now: f64, family: &str) -> (bool, String, String) {
    let (pools, pools_why) = crate::custodyserve::pools_reading(global, now, "even-pace.json");
    let walled = pools.iter().any(|p| {
        p.get("family").and_then(Value::as_str) == Some(family) && p.get("wall").and_then(Value::as_str) == Some("WALL")
    });
    let zero = pools.iter().any(|p| {
        p.get("family").and_then(Value::as_str) == Some(family) && p.get("remaining_pct").and_then(Value::as_f64) == Some(0.0)
    });
    if walled || zero {
        return (true, if walled { "WALLED".into() } else { "zero supply".into() }, String::new());
    }
    if let Some(why) = pools_why {
        return (false, String::new(), why);
    }
    (false, String::new(), String::new())
}

pub const FAMILY_UNREAD: &str = "a seat whose family did not read is left UNKNOWN, never called dry";

const REMOTE: &str = "refs/remotes/origin/";

pub struct Holder {
    pub seat: String,
    pub family: String,
    pub mode: String,
    pub why: String,
    pub rows: Vec<String>,
    pub holds: Vec<Hold>,
}

pub struct Hold {
    pub id: String,
    pub why: String,
    pub until: Option<f64>,
}

pub fn held_until(row: &Row) -> Option<f64> {
    let instant = |k: &str| row.get(k).filter(|v| v.is_number()).and_then(Value::as_f64);
    instant("due").or_else(|| Some(instant("touched")? + instant("recheck_s")?))
}

pub fn proven_hold(row: &Row, now: f64) -> Option<(String, Option<f64>)> {
    let (why, unknown) = crate::actuator::row_block(&Value::Object(row.clone())).ok()??;
    if unknown {
        return None;
    }
    let until = held_until(row);
    if until.is_some_and(|u| now >= u) {
        return None;
    }
    Some((why, until))
}

pub fn held_text(seat: &str, holds: &[Hold]) -> String {
    let named = holds
        .iter()
        .take(8)
        .map(|h| {
            let when = h.until.map_or_else(
                || "none set".to_owned(),
                |u| format!("{}Z", &fleetd_infra::time::epoch_ts_f64(u)[..16]),
            );
            format!("{}: {}, recheck {when}", h.id, h.why.chars().take(160).collect::<String>())
        })
        .collect::<Vec<_>>()
        .join("; ");
    let more = if holds.len() > 8 { format!(" (+{} more)", holds.len() - 8) } else { String::new() };
    format!(
        "[status] held: {named}{more}. These rows of {seat} stand down on a proven block, so the paused-work row and the walled-seat offer leave them out until their clock comes round; said once per row and clock."
    )
}

pub(crate) fn holder_of(row: &Row) -> String {
    if let Some(refs) = row.get("refs").and_then(Value::as_array) {
        for r in refs {
            let text = py(Some(r));
            if let Some(rest) = text.strip_prefix(CLAIM_REF) {
                let seat = rest.trim();
                if !seat.is_empty() {
                    return seat.to_owned();
                }
            }
        }
    }
    owner_of(row).to_owned()
}

pub struct Stalled {
    pub id: String,
    pub seat: String,
    pub claimed_at: f64,
    pub why: String,
}

pub fn open_owned(rec: &Record) -> Vec<(&Row, String)> {
    rec.items(false)
        .into_iter()
        .filter(|r| matches!(status(r), "open" | "in_progress"))
        .filter_map(|r| {
            let holder = holder_of(r);
            (!holder.is_empty()).then_some((r, holder))
        })
        .collect()
}

pub(crate) fn merged_open_owned(rec: &Record, union: Option<&crate::union::Rows>) -> Vec<(Row, String)> {
    let Some(u) = union else {
        return open_owned(rec)
            .into_iter()
            .map(|(r, h)| (r.clone(), h))
            .collect();
    };
    let mut merged: BTreeMap<String, Row> = BTreeMap::new();
    let native_map: std::collections::HashMap<&str, &Row> =
        rec.records().map(|r| (s(r, "id"), r)).collect();
    for (id, row) in crate::union::current(u, &native_map) {
        merged.insert(id, (*row).clone());
    }
    for row in rec.records() {
        let id = s(row, "id");
        if !merged.contains_key(id) {
            merged.insert(id.to_owned(), crate::union::task_row(row));
        }
    }
    let mut rows: Vec<Row> = merged
        .into_values()
        .filter(|r| matches!(s(r, "status"), "open" | "in_progress"))
        .collect();
    rows.sort_by(|a, b| {
        let (ca, cb) = (
            a.get("created").and_then(Value::as_f64).unwrap_or(0.0),
            b.get("created").and_then(Value::as_f64).unwrap_or(0.0),
        );
        ca.total_cmp(&cb).then_with(|| s(a, "id").cmp(s(b, "id")))
    });
    rows.into_iter()
        .filter_map(|r| {
            let holder = holder_of(&r);
            (!holder.is_empty()).then_some((r, holder))
        })
        .collect()
}

pub fn dry_holders(
    open: &[(&Row, String)],
    family_of: impl Fn(&str) -> Option<String>,
    dry_of: impl Fn(&str) -> (bool, String, String),
    now: Option<f64>,
) -> (BTreeMap<String, Holder>, Vec<String>) {
    let (mut held, mut unread) = (BTreeMap::<String, Holder>::new(), Vec::new());
    let (mut families, mut modes) = (BTreeMap::new(), BTreeMap::new());
    for (row, seat) in open {
        let key = seat.to_lowercase();
        if !held.contains_key(&key) {
            let family = families
                .entry(seat.clone())
                .or_insert_with(|| family_of(seat))
                .clone();
            let Some(family) = family.filter(|f| !f.is_empty()) else {
                unread.push(format!("{seat}: no family read"));
                continue;
            };
            let (dry, mode, why) = modes
                .entry(family.clone())
                .or_insert_with(|| dry_of(&family))
                .clone();
            if !dry {
                continue;
            }
            let holder = Holder { seat: seat.clone(), family, mode, why, rows: Vec::new(), holds: Vec::new() };
            held.insert(key.clone(), holder);
        }
        let Some(h) = held.get_mut(&key) else { continue };
        let id = s(row, "id").to_owned();
        match now.and_then(|n| proven_hold(row, n)) {
            Some((why, until)) => h.holds.push(Hold { id, why, until }),
            None => h.rows.push(id),
        }
    }
    (held, unread)
}

pub fn stalled_claims(
    rec: &Record,
    open: &[(&Row, String)],
    now: f64,
    after_s: f64,
    tips: &Tips,
) -> (Vec<Stalled>, Vec<String>) {
    let (mut out, mut unread) = (Vec::new(), Vec::new());
    for (row, owner) in open {
        let id = s(row, "id");
        let refs = row.get("refs").and_then(Value::as_array);
        let Some(mark) = refs.and_then(|r| {
            r.iter()
                .map(|v| py(Some(v)))
                .find(|v| v.starts_with(CLAIM_REF))
        }) else {
            continue;
        };
        let seat = Some(mark[CLAIM_REF.len()..].to_owned())
            .filter(|x| !x.is_empty())
            .unwrap_or(owner.clone());
        let Some(at) = rec
            .claimed_at(id)
            .or_else(|| row.get("at").and_then(Value::as_f64))
        else {
            unread.push(format!("{id}: claim clock unread"));
            continue;
        };
        if now - at < after_s {
            continue;
        }
        match tips.tip_of(id) {
            (Some(_), _) => {}
            (None, Some(why)) => unread.push(format!("{id}: {why}")),
            (None, None) => out.push(Stalled {
                id: id.to_owned(),
                seat,
                claimed_at: at,
                why: format!(
                    "claimed {} min ago with no pushed lane tip",
                    ((now - at) / 60.0).floor() as i64
                ),
            }),
        }
    }
    (out, unread)
}

pub fn paused_text(
    h: &Holder,
    idle: &[(String, String, i64)],
    stalled: &[Stalled],
    repeat_min: u64,
) -> String {
    let seats = idle
        .iter()
        .take(8)
        .map(|(seat, _, lanes)| format!("{seat} {lanes} idle"))
        .collect::<Vec<_>>()
        .join("; ");
    let rows = h
        .rows
        .iter()
        .take(8)
        .map(|rid| match stalled.iter().find(|s| &s.id == rid) {
            Some(s) => format!("{rid} ({})", s.why),
            None => rid.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[ACT] paused work: {} holds {} open row{} in a dry family ({} {}: {}). Rows: {rows}. Idle seats of a family that can take them: {}. Move the row to one of them, or record a proven block with its reason (`fab task comment ID \"BLOCKED: <why>\"`, or `fab task standdown ID REASON --until WHEN`). Re-raised every {repeat_min} min while unmoved.",
        h.seat,
        h.rows.len(),
        if h.rows.len() != 1 { "s" } else { "" },
        h.family,
        h.mode,
        if h.why.is_empty() { "no room to take work" } else { &h.why },
        if seats.is_empty() { "none read" } else { &seats }
    )
}

pub fn paused_claim_text(
    seat: &str,
    stalled: &[&Stalled],
    idle: &[(String, String, i64)],
) -> String {
    let seats = idle
        .iter()
        .take(8)
        .map(|(s, _, lanes)| format!("{s} {lanes} idle"))
        .collect::<Vec<_>>()
        .join("; ");
    let rows = stalled
        .iter()
        .take(8)
        .map(|s| format!("{} ({})", s.id, s.why))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "[ACT] unpushed claim: {seat} holds {} claimed row{} with no pushed lane tip, so the work is stuck in one sandbox and cannot be handed off: {rows}. Push the lane branch (lane/<row>) so another seat can pick it up; idle seats that could take it: {}.",
        stalled.len(),
        if stalled.len() != 1 { "s" } else { "" },
        if seats.is_empty() { "none read" } else { &seats }
    )
}

pub struct Tips {
    roots: Vec<PathBuf>,
    indexes: Vec<BTreeMap<String, String>>,
    commons_read: bool,
}

impl Tips {
    pub fn of_registry(root: &Path) -> Tips {
        let roots = fleetd_infra::fs::shared_target(&root.join("registry.json"))
            .and_then(|target| fleetd_infra::fs::read_regular(&target))
            .ok()
            .and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok())
            .and_then(|doc| doc.get("projects").and_then(Value::as_object).cloned())
            .map(|projects| {
                projects
                    .values()
                    .filter_map(|p| p.get("path").and_then(Value::as_str))
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        Tips::of_roots(roots)
    }

    pub fn of_roots(roots: Vec<PathBuf>) -> Tips {
        let mut commons: Vec<PathBuf> = Vec::new();
        for root in &roots {
            if let Some(common) = common_of_checkout(root) {
                if !commons.contains(&common) {
                    commons.push(common);
                }
            }
        }
        Tips {
            commons_read: !commons.is_empty(),
            indexes: commons.iter().map(|c| tip_index(c)).collect(),
            roots,
        }
    }

    /// (the pushed lane tip of the row's lane, or None; why when no checkout read).
    pub fn tip_of(&self, rid: &str) -> (Option<String>, Option<String>) {
        if let Some(tip) = self.indexes.iter().find_map(|i| i.get(rid)) {
            return (Some(tip.clone()), None);
        }
        if !self.commons_read {
            let whys: Vec<String> = self
                .roots
                .iter()
                .filter(|r| common_of_checkout(r).is_none())
                .map(|r| format!("{}: no git checkout", r.display()))
                .collect();
            let whys = if whys.is_empty() {
                "no project path".to_owned()
            } else {
                whys.join("; ")
            };
            return (None, Some(format!("no checkout read ({whys})")));
        }
        (None, None)
    }
}

fn is_safe_rel_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', '\0'])
        && Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn read_bounded_no_follow(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    // fail-open-allow: best-effort git metadata probe (.git/commondir/packed-refs/loose ref/config); absent or unreadable file returns None for fallback
    match fleetd_infra::filecache::read_bounded(path, cap) {
        Ok(bytes) => return Some(bytes.to_vec()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {}
        Err(_) => return None,
    }
    // fail-open-allow: oversized git metadata fallback (> cap); unreadable or non-regular file returns None
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = Vec::new();
    file.take(cap).read_to_end(&mut out).ok()?;
    Some(out)
}

fn common_of_checkout(path: &Path) -> Option<PathBuf> {
    let mut here = path.to_path_buf();
    for _ in 0..8 {
        let dot = here.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot) {
            if meta.is_file() {
                let bytes = read_bounded_no_follow(&dot, 4096)?;
                let text = String::from_utf8(bytes).ok()?;
                let got = text.trim().strip_prefix("gitdir:")?.trim().to_owned();
                let gitdir = if got.starts_with('/') {
                    PathBuf::from(got)
                } else {
                    here.join(got)
                };
                let common_bytes = read_bounded_no_follow(&gitdir.join("commondir"), 4096).unwrap_or_default();
                let common = String::from_utf8_lossy(&common_bytes);
                let common = common.trim();
                return Some(if common.is_empty() {
                    gitdir
                } else if common.starts_with('/') {
                    PathBuf::from(common)
                } else {
                    gitdir.join(common)
                });
            }
            if meta.is_dir() {
                return Some(dot);
            }
        }
        here = here.parent()?.to_path_buf();
    }
    None
}

fn packed_refs(common: &Path) -> Arc<BTreeMap<String, String>> {
    let path = common.join("packed-refs");
    let Some(stamp) = FileStamp::of_file(&path) else {
        if let Ok(mut held) = packed_lane_refs_cache().lock() {
            held.retain(|e| e.path != path);
        }
        return Arc::new(BTreeMap::new());
    };
    if stamp.settled() {
        if let Ok(mut held) = packed_lane_refs_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == path && e.stamp == stamp) {
                let hit = Arc::clone(&held[pos].refs);
                touch(&mut held, pos);
                return hit;
            }
        }
    }
    // fail-open-allow: best-effort git metadata probe (.git/packed-refs); absent or unreadable file returns empty map
    let Ok(file) = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) else {
        return Arc::new(BTreeMap::new());
    };
    let Ok(meta) = file.metadata() else {
        return Arc::new(BTreeMap::new());
    };
    if !meta.file_type().is_file() {
        return Arc::new(BTreeMap::new());
    }
    let mut out = BTreeMap::new();
    let mut reader = BufReader::new(file.take(PACKED_REFS_MAX_BYTES));
    let mut buf = Vec::with_capacity(256);
    let mut read_ok = true;
    loop {
        buf.clear();
        let n = match reader.read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(_) => {
                read_ok = false;
                break;
            }
        };
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some((sha, name)) = line.split_once(' ') {
            let name = name.trim();
            if (name.starts_with("refs/heads/lane/") || name.starts_with("refs/remotes/origin/lane/"))
                && sha_like(sha)
            {
                out.entry(name.to_owned()).or_insert_with(|| sha.to_owned());
            }
        }
    }
    let file = reader.into_inner().into_inner();
    let refs = Arc::new(out);
    if read_ok
        && stamp.settled()
        && file.metadata().ok().is_some_and(|m| FileStamp::from_meta(&m) == stamp)
    {
        let bytes = path.as_os_str().len()
            + refs.iter().map(|(k, v)| k.len() + v.len() + 64).sum::<usize>()
            + 128;
        if let Ok(mut held) = packed_lane_refs_cache().lock() {
            hold_newest(
                &mut held,
                PACKED_LANE_REFS_CACHE_CAP,
                PackedLaneRefsEntry { path, stamp, refs: Arc::clone(&refs), bytes },
                |a, b| a.path == b.path,
            );
        }
    }
    refs
}

fn sha_like(s: &str) -> bool {
    (40..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn ref_sha(common: &Path, packed: &BTreeMap<String, String>, name: &str) -> Option<String> {
    let loose = is_safe_rel_ref(name)
        .then(|| read_bounded_no_follow(&common.join(name), 128))
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned());
    match loose {
        Some(sha) if sha_like(&sha) => Some(sha),
        _ => packed.get(name).cloned(),
    }
}

fn tip_index(common: &Path) -> BTreeMap<String, String> {
    let packed = packed_refs(common);
    let mut bound: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (lane, task) in lane_bindings(common).iter() {
        bound.entry(task.clone()).or_default().push(lane.clone());
    }
    let mut literal: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut branches: Vec<String> = std::fs::read_dir(common.join("refs/heads/lane"))
        .map(|d| {
            d.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    branches.retain(|n| ref_sha(common, &packed, &format!("refs/heads/lane/{n}")).is_some());
    for name in packed
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/lane/"))
    {
        if !branches.iter().any(|b| b == name) {
            branches.push(name.to_owned());
        }
    }
    for name in branches {
        let branch = format!("lane/{name}");
        if let Some(task) = literal_task(&format!("lane/{branch}")) {
            literal.entry(task).or_default().push(branch);
        }
    }
    let mut out = BTreeMap::new();
    let tasks: std::collections::BTreeSet<&String> = bound.keys().chain(literal.keys()).collect();
    for task in tasks {
        let names = bound
            .get(task)
            .or_else(|| literal.get(task))
            .cloned()
            .unwrap_or_default();
        if let Some(sha) = names
            .iter()
            .find_map(|n| ref_sha(common, &packed, &format!("{REMOTE}lane/{n}")))
        {
            out.insert(task.clone(), sha);
        }
    }
    out
}

fn load_config_meta(common: &Path) -> Option<Arc<ConfigMeta>> {
    let path = common.join("config");
    let Some(stamp) = FileStamp::of_file(&path) else {
        if let Ok(mut held) = lane_bindings_cache().lock() {
            held.retain(|e| e.path != path);
        }
        return None;
    };
    if stamp.settled() {
        if let Ok(mut held) = lane_bindings_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == path && e.stamp == stamp) {
                let hit = Arc::clone(&held[pos].meta);
                touch(&mut held, pos);
                return Some(hit);
            }
        }
    }
    // fail-open-allow: best-effort git metadata probe (.git/config); absent or unreadable file returns None
    let file = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let truncated = meta.len() > LANE_CONFIG_MAX_BYTES;
    let mut raw_bytes = Vec::new();
    let mut limited = file.take(LANE_CONFIG_MAX_BYTES);
    limited.read_to_end(&mut raw_bytes).ok()?;
    let file = limited.into_inner();
    let has_include = raw_bytes
        .windows(8)
        .any(|w| w.eq_ignore_ascii_case(b"[include"));
    let text = String::from_utf8_lossy(&raw_bytes);
    let (mut out, mut lane): (Vec<(String, String)>, Option<String>) = (Vec::new(), None);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(head) = line.strip_prefix('[') {
            let head = head.trim_end_matches(']').trim();
            lane = head
                .strip_prefix("branch")
                .filter(|r| r.starts_with(char::is_whitespace))
                .map(str::trim)
                .and_then(|r| r.strip_prefix('"')?.strip_suffix('"'))
                .and_then(|r| {
                    let lower = r.to_ascii_lowercase();
                    lower.starts_with("lane/").then(|| r[5..].to_owned())
                })
                .filter(|n| !n.is_empty());
            continue;
        }
        let (Some(name), Some((key, value))) = (&lane, line.split_once('=')) else {
            continue;
        };
        if matches!(
            key.trim().to_ascii_lowercase().as_str(),
            "fabtask" | "fleettask"
        ) && !out.iter().any(|(l, _)| l == name)
        {
            out.push((name.clone(), value.trim().to_owned()));
        }
    }
    let parsed = Arc::new(ConfigMeta {
        bindings: Arc::new(out),
        has_include,
        truncated,
    });
    if stamp.settled()
        && file.metadata().ok().is_some_and(|m| FileStamp::from_meta(&m) == stamp)
    {
        let bytes = path.as_os_str().len()
            + parsed
                .bindings
                .iter()
                .map(|(l, t)| l.len() + t.len() + 48)
                .sum::<usize>()
            + 128;
        if let Ok(mut held) = lane_bindings_cache().lock() {
            hold_newest(
                &mut held,
                LANE_BINDINGS_CACHE_CAP,
                LaneBindingsEntry { path, stamp, meta: Arc::clone(&parsed), bytes },
                |a, b| a.path == b.path,
            );
        }
    }
    Some(parsed)
}

/// Whether `<common>/config` carries an `[include` section, served from the settled `LANE_BINDINGS_CACHE`
/// without re-reading `.git/config`. Returns `None` (fail-closed) when absent, unreadable, non-regular,
/// or larger than `LANE_CONFIG_MAX_BYTES`.
pub(crate) fn config_has_include(common: &Path) -> Option<bool> {
    let meta = load_config_meta(common)?;
    (!meta.truncated).then_some(meta.has_include)
}

pub(crate) fn lane_bindings(common: &Path) -> Arc<Vec<(String, String)>> {
    load_config_meta(common)
        .map(|m| Arc::clone(&m.bindings))
        .unwrap_or_else(|| Arc::new(Vec::new()))
}

fn literal_task(lane: &str) -> Option<String> {
    let mut cited: Vec<String> = Vec::new();
    for (i, _) in lane.match_indices("task/") {
        let digits: String = lane[i + 5..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n) = digits.parse::<u64>() {
            let t = format!("task/{n}");
            if !cited.contains(&t) {
                cited.push(t);
            }
        }
    }
    let last = lane.rsplit('/').next().unwrap_or(lane);
    let lead: String = last.chars().take_while(char::is_ascii_digit).collect();
    let after = last[lead.len()..].chars().next();
    let numbers = digit_runs(last)
        .into_iter()
        .filter(|r| (5..=6).contains(&r.len()))
        .collect::<std::collections::BTreeSet<_>>();
    if (5..=6).contains(&lead.len()) && matches!(after, None | Some('-')) && numbers.len() == 1 {
        let t = format!("task/{}", lead.parse::<u64>().ok()?);
        if !cited.contains(&t) {
            cited.push(t);
        }
    }
    (cited.len() == 1).then(|| cited.remove(0))
}

fn digit_runs(s: &str) -> Vec<&str> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|r| !r.is_empty())
        .collect()
}

/// `fleet q paused-work`: the dry holders' and the unpushed claims' [ACT] lines as the lane-capacity tick would page them,
/// then every UNKNOWN with its why.
pub fn book(rec: &Record, st: &Settings, root: &Path, state_root: &Path, now: f64) -> Vec<String> {
    book_with_union(rec, None, st, root, state_root, now)
}

pub(crate) fn book_with_union(
    rec: &Record,
    union: Option<&crate::union::Rows>,
    st: &Settings,
    root: &Path,
    state_root: &Path,
    now: f64,
) -> Vec<String> {
    let owned = merged_open_owned(rec, union);
    let open: Vec<(&Row, String)> = owned.iter().map(|(r, h)| (r, h.clone())).collect();
    let (holders, family_unread) =
        dry_holders(&open, |seat| seat_family(state_root, root, seat), |family| family_dry(root, now, family), Some(now));
    let tips = Tips::of_registry(root);
    let (stalled, tip_unread) =
        stalled_claims(rec, &open, now, st.lanecap_claim_tip_after_s as f64, &tips);
    let mut by_seat: BTreeMap<String, Vec<&Stalled>> = BTreeMap::new();
    for item in &stalled {
        by_seat
            .entry(item.seat.to_lowercase())
            .or_default()
            .push(item);
    }
    let mut out = vec![format!(
        "paused work: {} dry holder(s), {} unpushed claim(s) on {} seat(s) past bones.lanecap.claim_tip_after_s {}s, {} UNKNOWN",
        holders.len(),
        stalled.len(),
        by_seat.len(),
        st.lanecap_claim_tip_after_s,
        family_unread.len() + tip_unread.len()
    )];
    for h in holders.values() {
        if !h.holds.is_empty() {
            out.push(format!("  {}", held_text(&h.seat, &h.holds)));
        }
        if h.rows.is_empty() {
            continue; // every row it holds stands down on a proven block: nothing to move
        }
        out.push(format!(
            "  {}",
            paused_text(h, &[], &stalled, st.lanecap_alert_repeat_s / 60)
        ));
    }
    for items in by_seat.values() {
        out.push(format!(
            "  {}",
            paused_claim_text(&items[0].seat, items, &[])
        ));
    }
    if !family_unread.is_empty() {
        out.push(format!("  dry holders UNKNOWN: {FAMILY_UNREAD}"));
        out.extend(family_unread.iter().map(|w| format!("    {w}")));
    }
    out.extend(tip_unread.iter().map(|w| format!("  UNKNOWN {w}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_name_cites_one_task_or_none() {
        assert_eq!(
            literal_task("lane/lane/22023-preview-retire").as_deref(),
            Some("task/22023")
        );
        assert_eq!(
            literal_task("lane/lane/22023").as_deref(),
            Some("task/22023")
        );
        assert_eq!(literal_task("lane/lane/22023-and-22024"), None);
        assert_eq!(literal_task("lane/lane/2026-11-13-fix"), None);
        assert_eq!(
            literal_task("lane/lane/fix-task/77").as_deref(),
            Some("task/77")
        );
    }

    #[test]
    fn live_native_record_owner_wins_in_paused_work_sweep() {
        let dir = std::env::temp_dir().join(format!("g5-paused-native-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&serde_json::json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        // Union still has stale walled-seat owner for hl/25.
        let union_row = serde_json::json!({
            "id": "hl/25", "status": "open", "title": "moved task",
            "owner": "walled-seat", "created": 1.0
        });
        std::fs::write(global.join("tasks.jsonl"), format!("{union_row}\n")).unwrap();
        // Native clock record has live hl/25 moved to claude-seat.
        let native_row = serde_json::json!({
            "id": "hl/25", "kind": "task", "state": "open", "title": "moved task",
            "owner": "claude-seat", "next": "finish", "due": 1_800_000_000.0,
            "created": 1.0, "rev": 2, "ev": "handoff", "by": "walled-seat", "at": 200.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{native_row}\n")).unwrap();

        let st = Settings::load(&dir).unwrap();
        let rec = Record::open(&dir, st.clone()).unwrap();
        let paths = crate::union::Paths::of(&st).unwrap();
        let mut reader = crate::union::Union::default();
        let union_rows = reader.read(&paths, st.ledger).unwrap();
        let owned = merged_open_owned(&rec, Some(&union_rows));
        let open: Vec<(&Row, String)> = owned.iter().map(|(r, h)| (r, h.clone())).collect();
        let (dry, _) = dry_holders(
            &open,
            |seat| Some(if seat == "walled-seat" { "codex" } else { "claude" }.into()),
            |fam| (fam == "codex", if fam == "codex" { "WALLED" } else { "OK" }.into(), String::new()),
            None,
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].1, "claude-seat", "live native record owner must win over stale union owner");
        assert!(!dry.contains_key("walled-seat"), "walled union owner must NOT be paged once live native record moved");
    }

    #[test]
    fn claimed_row_is_claimants_not_owners_paused_work() {
        let dir = std::env::temp_dir().join(format!("g5-paused-claimant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "id": "demo/101", "kind": "task", "state": "open", "title": "claimed row",
            "owner": "walled-seat", "refs": ["claimed:claude-seat"],
            "next": "do it", "due": 1_800_000_000.0, "created": 1.0, "rev": 1, "ev": "add", "by": "walled-seat", "at": 100.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let st = Settings::load(&dir).unwrap();
        let rec = Record::open(&dir, st).unwrap();
        let open = open_owned(&rec);
        let (dry, _) = dry_holders(
            &open,
            |seat| Some(if seat == "walled-seat" { "codex" } else { "claude" }.into()),
            |fam| (fam == "codex", if fam == "codex" { "WALLED" } else { "OK" }.into(), String::new()),
            None,
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].1, "claude-seat", "claimed row must group under claimant, not walled owner");
        assert!(!dry.contains_key("walled-seat"), "walled owner must not be paged for a row another seat claimed");
    }

    #[test]
    fn book_with_union_names_a_dry_holder_and_keeps_unread_seats_unknown() {
        let dir = std::env::temp_dir().join(format!("g5-paused-wire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();

        // The capacity snapshot: the `claude` family is WALLED, the `codex` family is fine.
        let now = fleetd_infra::time::now_epoch();
        let snapshot = serde_json::json!({
            "ts": now,
            "fresh_until": now + 3600.0,
            "pools": [
                {"name": "claude pool", "family": "claude", "state": "AHEAD", "wall": "WALL", "remaining_pct": 50.0},
                {"name": "codex pool", "family": "codex", "state": "AHEAD", "wall": "OK", "remaining_pct": 80.0}
            ]
        });
        std::fs::write(global.join(".state").join("even-pace.json"), serde_json::to_vec(&snapshot).unwrap()).unwrap();

        // The seat records: `claude-seat` names family `claude` (dry), `codex-seat` names `codex` (not dry).
        std::fs::write(
            state_root.join("seats").join("claude-seat.json"),
            serde_json::to_vec(&serde_json::json!({"seat": "claude-seat", "family": "claude"})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            state_root.join("seats").join("codex-seat.json"),
            serde_json::to_vec(&serde_json::json!({"seat": "codex-seat", "family": "codex"})).unwrap(),
        )
        .unwrap();

        // One open row each: the dry seat holds it, the fine seat does not.
        let row = serde_json::json!({
            "id": "demo/201", "kind": "task", "state": "open", "title": "a row",
            "owner": "claude-seat", "next": "do it", "due": 1_800_000_000.0, "created": 1.0,
            "rev": 1, "ev": "add", "by": "claude-seat", "at": 100.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();

        let st = Settings::load(&dir).unwrap();
        let rec = Record::open(&dir, st.clone()).unwrap();
        let lines = book_with_union(&rec, None, &st, &global, &state_root, now);
        let _ = std::fs::remove_dir_all(&dir);

        // The dry holder is named: the seat's family read, the family dry, the row paged.
        let holder = lines
            .iter()
            .find(|l| l.contains("claude-seat"))
            .unwrap_or_else(|| panic!("the dry holder must be named, lines: {lines:?}"));
        assert!(holder.contains("claude"), "the holder's family must be read, got {holder:?}");
        assert!(holder.contains("WALLED"), "the holder's dry mode must be WALLED, got {holder:?}");
        // The codex seat's family is fine, so it is NOT a holder; no "no family read" for it either.
        assert!(!lines.iter().any(|l| l.contains("codex-seat") && l.contains("no family read")), "the fine seat must not read UNKNOWN: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("claude-seat") && l.contains("no family read")), "the dry seat must not read UNKNOWN: {lines:?}");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn paused_ref_sha_rejects_path_traversal() {
        let pid = std::process::id();
        let outer = std::env::temp_dir().join(format!("g5-paused-w2-trav-{pid}"));
        let _ = std::fs::remove_dir_all(&outer);
        let common = outer.join("repo/.git");
        std::fs::create_dir_all(common.join("refs/remotes/origin/lane")).unwrap();
        std::fs::write(outer.join("secret"), format!("{}\n", "a".repeat(40))).unwrap();
        let got = ref_sha(&common, &BTreeMap::new(), "refs/remotes/origin/lane/../../../../../../secret");
        let _ = std::fs::remove_dir_all(&outer);
        assert_eq!(got, None, "ref_sha must reject .. traversal outside common dir");
    }

    #[test]
    fn paused_lane_bindings_rejects_fifo_without_hanging() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-paused-w2-fifo-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("config");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let dir_bg = dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(lane_bindings(&dir_bg));
        });
        let got = rx.recv_timeout(Duration::from_secs(1));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        let rows = got.expect("lane_bindings must not hang on a FIFO config");
        assert!(rows.is_empty());
    }
}
