//! The pools, the seats' free-slots memos and the modes ledger's last rows are read once per resident round (`Room`, held
//! in `resident::Held`); the reading is computed from them at the call, with the call's now, and the running count is the
//! census's for the calling session. Nothing is rescanned per call.

use fleetd_infra::filecache::FileStamp;
use crate::capacity::Inputs;
use crate::modes::{self, family_word, hours, RosterSeat, Spender};
use crate::pools::{read_pools, vendor_pools, Pool};
use crate::settings::Settings;
use crate::{orcaread, stated, vendorread};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use fleetd_infra::json::truthy;

pub const MEMO_PREFIX: &str = "stopguard-slots-";

pub fn memo_path(dir: &Path, seat: &str) -> PathBuf {
    let safe: String = seat.to_lowercase().chars().filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_')).collect();
    dir.join(format!("{MEMO_PREFIX}{}.json", if safe.is_empty() { "seat" } else { &safe }))
}

/// A card's per-minute families: each family's name and the model it names, if any.
pub(crate) type Families = Vec<(String, Option<String>)>;

/// Each family's (uncached input, output) limits per minute.
pub(crate) type AxisLimits = BTreeMap<String, (Option<f64>, Option<f64>)>;

pub(crate) fn card_axes(path: &Path, max_bytes: u64) -> Result<Option<(Families, AxisLimits)>, String> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, max_bytes) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} did not read ({e})", path.display())),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| format!("{} does not read ({e})", path.display()))?;
    let (mut known, mut limits) = (Families::new(), AxisLimits::new());
    let positive = |v: Option<&Value>| v.filter(|v| v.is_number()).and_then(Value::as_f64).filter(|n| *n > 0.0);
    for (name, row) in doc.get("limits").and_then(|l| l.get("per_minute")).and_then(Value::as_object).into_iter().flatten() {
        let Some(row) = row.as_object() else { continue };
        known.push((name.clone(), row.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned)));
        limits.insert(name.clone(), (positive(row.get("uncached_input_tokens")), positive(row.get("output_tokens"))));
    }
    Ok(Some((known, limits)))
}

fn card_families(path: &Path, max_bytes: u64) -> Result<Option<Families>, String> {
    Ok(card_axes(path, max_bytes)?.map(|card| card.0))
}

/// The MODEL FAMILY a usage row or model belongs to: the provider card's family naming that model, else the family whose
/// name is in the model's (`flash` in `morph-dsv41flash-1017`), else the model itself.
pub(crate) fn card_model_family(model: &str, known: &[(String, Option<String>)]) -> String {
    if let Some((name, _)) = known.iter().find(|(_, m)| m.as_deref() == Some(model)) {
        return name.clone();
    }
    let lower = model.to_lowercase();
    if let Some((name, _)) = known.iter().find(|(n, _)| !n.is_empty() && lower.contains(&n.to_lowercase())) {
        return name.clone();
    }
    if model.is_empty() { "unknown".into() } else { model.to_owned() }
}
const MEMO_VERSION: i64 = 1;

/// One seat's free-slots memo as it read.
#[derive(Clone, Debug)]
pub struct Memo {
    pub name: String,
    pub family: Option<String>,
    pub project: Option<String>,
    pub free: Option<i64>,
    pub running: Option<i64>,
    /// How many of `running` only wait for a machine; None where the memo does not say.
    pub waiting: Option<i64>,
    /// How many of `running` fleet itself started (`Resident::helpers`); the rest are the seat's own subagents.
    pub helpers: i64,
    pub cap: Value,
    pub at: f64,
    pub session_id: Option<String>,
    pub transcript_path: Option<String>,
}

impl Memo {
    /// The places its helpers take, as the spawn door judges them; None when the count did not read.
    pub fn taken(&self, s: &Settings) -> Option<i64> {
        let px = crate::ceilings::parked_x(s, Some(&self.name), self.family.as_deref());
        Some(crate::ceilings::places_taken(self.cap.as_i64(), self.running?, self.waiting, px))
    }

    /// The count of a memo too old to be read as now, with its age: said beside UNKNOWN, never taken for a free place.
    pub fn last_said(&self, now: f64) -> Option<String> {
        let alive = self.running?;
        Some(format!("the last count, {:.0} min old: {alive} alive, {} of them only waiting", ((now - self.at) / 60.0).max(0.0), self.waiting.unwrap_or(0)))
    }
}

/// Per `(base_family, project)` `(at, running_child_subagents)` series loaded from `.state/lane-capacity.jsonl`.
pub(crate) type FamilyLaneSamples = BTreeMap<(String, String), Vec<(f64, f64)>>;
/// Each seat's `(at, running_helpers)` series from the same ledger rows.
pub(crate) type SeatHelperSamples = BTreeMap<String, Vec<(f64, f64)>>;

/// One round's capacity inputs: the record's pools, the memos (or the state and why they did not read), the ledger's last
/// row per family (an absent ledger has none; one that does not read is UNKNOWN, its holds unread).
pub struct Room {
    pub pools: Result<Vec<Pool>, String>,
    pub memos: Result<Vec<Memo>, (&'static str, String)>,
    pub prev: Result<BTreeMap<String, Value>, String>,
    pub gone: BTreeSet<String>,
    pub unread: Vec<String>,
    /// The pools `capacity.offboarded_meters` removed, each with its record (offboard.rs): the surfaces name them once.
    pub offboarded: Vec<crate::offboard::Dropped>,
    /// The pane-host accounts no seat ever drew, set aside by `capacity.hide_unused_accounts` (offboard.rs drop_unused).
    pub unused_accounts: Vec<String>,
    /// Live active ambient account name from a fresh Orca `agy-usage.json`, when present.
    pub agy_ambient_account: Option<String>,
    /// Seats with a fresh stated wall, before the family fold. True if every wall names a reset.
    pub stated_seat_walls: BTreeMap<String, Option<f64>>,
    /// Seats with an open walldoor hold at `now` (`seat -> refusal reason`), loaded once per round from `wall-door.json`.
    pub wall_door_refusals: BTreeMap<String, String>,
    /// Recent `(at, running_child_lanes)` samples per `(base_family, project)` from `.state/lane-capacity.jsonl`,
    /// used for both window-average lane counts and marginal `Δburn / Δlanes` without re-reading the ledger.
    pub(crate) lane_samples: Arc<FamilyLaneSamples>,
    pub(crate) seat_helpers: Arc<SeatHelperSamples>,
    /// The state root this room read, so a reader that needs a directory the room does not carry (a seat's rest record)
    /// reads it where the room did.
    pub root: PathBuf,
}

impl Room {
    /// The round's records under `settings`; settings that do not read leave every record unread (UNKNOWN naming why),
    /// never read under the defaults.
    pub fn load(root: &Path, settings: &Result<Settings, String>, now: f64) -> Room {
        Self::load_with_shared(root, settings, now, None)
    }

    pub(crate) fn load_with_shared(
        root: &Path,
        settings: &Result<Settings, String>,
        now: f64,
        shared: Option<crate::capacity::SharedRoundReads>,
    ) -> Room {
        Self::load_with_shared_opts(root, settings, now, shared, true)
    }

    pub(crate) fn load_with_shared_opts(
        root: &Path,
        settings: &Result<Settings, String>,
        now: f64,
        shared: Option<crate::capacity::SharedRoundReads>,
        load_prev: bool,
    ) -> Room {
        let s = match settings {
            Ok(s) => s,
            Err(why) => {
                let why = format!("settings unread ({why})");
                return Room { pools: Err(why.clone()), memos: Err(("UNKNOWN", why.clone())), prev: Err(why.clone()), gone: BTreeSet::new(), unread: vec![why],
                              offboarded: Vec::new(), unused_accounts: Vec::new(), agy_ambient_account: None, stated_seat_walls: BTreeMap::new(), wall_door_refusals: BTreeMap::new(), lane_samples: Arc::default(), seat_helpers: Arc::default(), root: PathBuf::new() };
            }
        };
        let bound = |k: &str| s.number(k).unwrap_or_default() as u64;
        let reader = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, now));
        let max_age = crate::vendorread::MAX_AGE_S;
        let (published, shared_agy, shared_register, slots) = match shared {
            Some(pre) => (pre.published_pools, Some(pre.agy_doc), Some(pre.raw_register), pre.memos),
            None => (read_pools(&s.path(root, "planner.pace_record"), now, bound("planner.pace_record_max_bytes"), max_age, Some(&reader)),
                     None, None, memos(&s.path(root, "planner.slots_dir"), s)),
        };
        let pane = orcaread::pools(orcaread::load(root, s).as_ref(), s, now);
        let vendor = match vendorread::load(root, s) {
            Ok(record) => vendor_pools(record.as_ref(), None, now, max_age),
            Err(why) => (Vec::new(), Some(why)),
        };
        let (rows, stated_why) = stated::load_at(&stated::path(root));
        let most = 43_200.0;
        // A family pool reports the best account and the newest sample across *all*
        // accounts. Neither identifies which seat is blocked. Resolve that before merging.
        let ttl = stated::ttl_s(s).min(most);
        let wall_pct = 100.0;
        let mut stated_seat_walls: BTreeMap<String, Option<f64>> = BTreeMap::new();
        let members = stated::account_seats(&rows);
        for ((family, account, _), row) in stated::pool_rows(&rows) {
            let resets_at = row.resets_at.filter(|t| t.is_finite() && *t > 0.0);
            let active = if resets_at.is_some() {
                stated::standing(row, now, wall_pct, ttl) == Some(stated::Standing::Wall)
            } else {
                row.used_pct >= wall_pct && now - row.read_at <= ttl
            };
            if active {
                for seat in members.get(&(family, account)).into_iter().flatten() {
                    stated_seat_walls
                        .entry(seat.clone())
                        .and_modify(|cur| {
                            *cur = match (*cur, resets_at) {
                                (Some(a), Some(b)) => Some(a.max(b)),
                                _ => None,
                            };
                        })
                        .or_insert(resets_at);
                }
            }
        }
        let stated = match rows.is_empty() {
            true => Vec::new(),
            false => {
                let prog: Vec<String> = published.as_ref().map(|v| v.iter().map(|p| family_word(&p.family, s)).collect()).unwrap_or_default();
                stated::pools(&rows, now, &|fam| stated::covered_by(fam, &prog, s))
                    .into_iter()
                    .map(|mut sp| {
                        if let Some(age) = sp["age_s"].as_f64().filter(|a| *a > most) {
                            sp["expired"] = json!(true);
                            sp["why"] = json!(format!("its newest stated reading is {} old, past {}s: a stated reading that old never stands in for a meter",
                                                      crate::pools::span(age), most as i64));
                        }
                        sp
                    })
                    .collect()
            }
        };
        // A pane-host account no seat ever drew is not a pool (offboard.rs): reuse the round's register when shared.
        let register = match shared_register {
            Some(pre) => pre,
            None => crate::capacity::read_register_with_front(root, s).ok(),
        };
        let named: Vec<String> = vendor.0.iter().chain(stated.iter()).filter_map(|r| r["name"].as_str().map(str::to_owned)).collect();
        let (pane_rooms, unused_accounts) = crate::offboard::drop_unused(pane.0, register.as_ref(), &named, s);
        let pane = (pane_rooms, pane.1);
        let (pools, mut unread) = match crate::pools::assemble(published, pane, vendor, stated, now) {
            Ok((pools, why)) => (Ok(pools), why),
            Err(why) => (Err(why), Vec::new()),
        };
        let agy_loaded = match shared_agy {
            Some(pre) => pre,
            None => crate::agymeter::load(root, s),
        };
        let agy_ambient_account = agy_loaded
            .as_ref()
            .ok()
            .and_then(|opt| opt.as_ref())
            .and_then(|doc| crate::agymeter::ambient_account(doc, s, now));
        let pools = match agy_loaded {
            Ok(Some(doc)) => match pools {
                Ok(p) => Ok(crate::agymeter::account_pools(p, &doc, s, now)),
                Err(why) => {
                    let agy = crate::agymeter::account_pools(Vec::new(), &doc, s, now);
                    if agy.is_empty() {
                        Err(why)
                    } else {
                        unread.push(why);
                        Ok(agy)
                    }
                }
            },
            Ok(None) => pools,
            Err(why) => {
                unread.push(why);
                pools
            }
        };
        let pools = pools.map(|p| crate::pools::burst_paced(p, s, now));
        // A cancelled meter leaves the pool list every reader of this Room judges: the board, the modes, the lane plan.
        let (pools, offboarded) = match pools {
            Ok(p) => { let (keep, gone) = crate::offboard::drop_pools(p, s); (Ok(keep), gone) }
            Err(why) => (Err(why), Vec::new()),
        };
        unread.extend(stated_why.into_iter().filter(|w| !w.is_empty()));
        let prev = if load_prev { modes_ledger(root, s) } else { Ok(BTreeMap::new()) };
        let (lane_samples, seat_helpers) = match lane_capacity_samples(root, s, now) {
            Ok(samples) => samples,
            Err(why) => {
                unread.push(why);
                Default::default()
            }
        };
        let wall_door_refusals = fleetd_seats::walldoor::Door::new(root)
            .held_shared()
            .map(|held| {
                held.iter()
                    .filter_map(|(seat, val)| {
                        let entry = val.as_object()?;
                        if entry.get("resumed").is_some_and(|v| !v.is_null()) || entry.get("released").is_some_and(|v| !v.is_null()) {
                            return None;
                        }
                        let end = entry.get("resume_at").and_then(Value::as_f64)
                            .or_else(|| entry.get("until").and_then(Value::as_f64))
                            .filter(|u| u.is_finite() && *u > now)?;
                        let id = fleetd_seats::walldoor::Door::episode_id_of(seat, entry);
                        let hold = entry.get("hold").and_then(Value::as_str).unwrap_or("watch");
                        Some((seat.clone(), format!("seat wall door {id} ({hold}) holds it until {}; unpark releases only this machine hold", fleetd_seats::wake::rest::epoch_ts(end))))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Room { pools, memos: slots, prev, gone: BTreeSet::new(), unread, offboarded, unused_accounts, agy_ambient_account, stated_seat_walls, wall_door_refusals, lane_samples, seat_helpers, root: root.to_path_buf() }
    }

    /// The memos that are fresh at `now` (`stopguard.slots_memo_s`), sorted by seat, or the state and why none is.
    pub fn fresh(&self, s: &Settings, now: f64) -> Result<Vec<&Memo>, (&'static str, String)> {
        let memos = self.memos.as_ref().map_err(Clone::clone)?;
        if memos.is_empty() {
            return Err(("empty", "no resident slots memo".into()));
        }
        let window = s.number("stopguard.slots_memo_s").unwrap_or_default();
        let mut fresh: Vec<&Memo> = memos.iter().filter(|m| (0.0..window).contains(&(now - m.at))).collect();
        fresh.sort_by(|a, b| a.name.cmp(&b.name));
        if fresh.is_empty() {
            return Err(("stale", "resident slots memos stale".into()));
        }
        Ok(fresh)
    }

    /// The next instant a fresh memo ages out: the reading moves then with no input moving.
    pub fn next_expiry(&self, s: &Settings, now: f64) -> Option<f64> {
        let window = s.number("stopguard.slots_memo_s").unwrap_or_default();
        self.memos.as_ref().ok()?.iter().map(|m| m.at + window).filter(|t| *t > now).reduce(f64::min)
    }
}

const LEDGER_CACHE_CAP: usize = 16;
const MEMO_CACHE_CAP: usize = 512;
type MemoCacheMap = HashMap<PathBuf, (FileStamp, u64, Memo)>;

/// Where one append-only ledger's whole read stands: the file it read (device, inode), the bytes consumed (whole lines
/// only), and what the lines so far folded into, under the reader's `key` (a fold of other settings starts again).
pub(crate) struct LineCursor<T> {
    path: PathBuf,
    key: String,
    file: (u64, u64),
    stamp: Option<FileStamp>,
    offset: u64,
    /// The consumed bytes' first and last (up to FINGERPRINT each): a file rewritten in place keeps its inode, and only
    /// these say the bytes the fold stands on are gone.
    marks: (Vec<u8>, Vec<u8>),
    state: T,
}

const FINGERPRINT: u64 = 256;

/// `len` bytes of `f` at `at`, or None when they do not read.
fn bytes_at(f: &mut std::fs::File, at: u64, len: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = vec![0u8; usize::try_from(len).ok()?];
    f.seek(SeekFrom::Start(at)).ok()?;
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// The marks of the first `offset` bytes of `f`.
fn marks(f: &mut std::fs::File, offset: u64) -> Option<(Vec<u8>, Vec<u8>)> {
    let n = offset.min(FINGERPRINT);
    Some((bytes_at(f, 0, n)?, bytes_at(f, offset - n, n)?))
}

/// An append-only ledger read WHOLE, cheaply: the first read in a process walks the file once in bounded chunks, and each
/// later read folds only the lines appended since (a cursor per path in `cache`). A file replaced or cut short is read
/// again from its start, and so is one rewritten in place (its consumed bytes' first and last no longer match). `fold` takes each whole line with the offset it ends at. -> the fold and the file's length;
/// Ok(None) when the file is absent.
pub(crate) fn fold_appended<T: Clone + Default>(cache: &Mutex<Vec<LineCursor<T>>>, path: &Path, key: &str,
                                                fold: &mut dyn FnMut(&mut T, u64, &[u8])) -> Result<Option<(T, u64)>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    let at = held.iter().position(|c| c.path == path);
    if let Some((stamp, true)) = fleetd_infra::filecache::settled_file(path) {
        if let Some(i) = at {
            if held[i].stamp == Some(stamp) && held[i].key == key {
                let state = held[i].state.clone();
                fleetd_infra::filecache::touch(&mut held, i);
                return Ok(Some((state, stamp.len)));
            }
        }
    }
    // fail-open-allow: an absent file is no rows (Ok(None)); any other failure is returned, said, and drops the cursor
    let opened = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .and_then(|f| f.metadata().map(|m| (f, m)));
    let (mut f, meta) = match opened {
        Ok(got) => got,
        Err(e) => {
            if let Some(i) = at { held.remove(i); }
            return match e.kind() {
                std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(format!("{} did not read ({e})", path.display())),
            };
        }
    };
    if !meta.is_file() {
        if let Some(i) = at { held.remove(i); }
        return Err(format!("{} did not read (not a regular file)", path.display()));
    }
    #[cfg(unix)]
    let file = { use std::os::unix::fs::MetadataExt; (meta.dev(), meta.ino()) };
    #[cfg(not(unix))]
    let file = (0, 0);
    let len = meta.len();
    let pre_stamp = FileStamp::from_meta(&meta);
    let mut cur = match at.map(|i| held.remove(i)) {
        Some(c) if c.file == file && c.key == key && c.offset <= len && marks(&mut f, c.offset).as_ref() == Some(&c.marks) => c,
        _ => LineCursor { path: path.to_path_buf(), key: key.to_owned(), file, stamp: None, offset: 0, marks: Default::default(), state: T::default() },
    };
    if len > cur.offset {
        f.seek(SeekFrom::Start(cur.offset)).map_err(|e| format!("{} did not read ({e})", path.display()))?;
        let (mut rest, mut chunk) = (Vec::new(), vec![0u8; 1 << 20]);
        let (mut pos, mut left) = (cur.offset, len - cur.offset);
        while left > 0 {
            let want = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = f.read(&mut chunk[..want]).map_err(|e| format!("{} did not read ({e})", path.display()))?;
            if n == 0 { break; }
            left -= n as u64;
            rest.extend_from_slice(&chunk[..n]);
            // Whole lines only: a line the writer has not finished waits for its newline.
            let Some(end) = rest.iter().rposition(|b| *b == b'\n') else { continue };
            let mut line_end = pos;
            for line in rest[..end].split(|b| *b == b'\n') {
                line_end += line.len() as u64 + 1;
                if !line.iter().all(u8::is_ascii_whitespace) {
                    fold(&mut cur.state, line_end, line);
                }
            }
            pos += end as u64 + 1;
            rest.drain(..=end);
        }
        cur.offset = pos;
        cur.marks = marks(&mut f, pos).ok_or_else(|| format!("{} did not read back", path.display()))?;
    }
    cur.stamp = f
        .metadata()
        .ok()
        .map(|post| FileStamp::from_meta(&post))
        .filter(|post| *post == pre_stamp);
    let state = cur.state.clone();
    while held.len() >= LEDGER_CACHE_CAP { held.remove(0); }
    held.push(cur);
    Ok(Some((state, len)))
}

/// The modes ledger's newest row per family (`planner.modes_ledger`), as the board's holds and the API-credit fallback read it.
pub(crate) fn modes_ledger(root: &Path, s: &Settings) -> Result<BTreeMap<String, Value>, String> {
    ledger(&s.path(root, "planner.modes_ledger"), s.number("planner.modes_tail_bytes").unwrap_or_default() as u64, s)
}

const LANE_CAPACITY_TAIL_BYTES: u64 = 4 << 20;
const LANE_CAPACITY_KEEP_S: f64 = 2.0 * crate::agymeter::PACE_DAY_S;
const LANE_CAPACITY_CACHE_CAP: usize = 16;

struct LaneCursor {
    path: PathBuf,
    key: String,
    file: (u64, u64),
    stamp: Option<FileStamp>,
    offset: u64,
    tail_mark: Vec<u8>,
    samples: Arc<FamilyLaneSamples>,
    seats: Arc<SeatHelperSamples>,
}

/// The samples' second series per family: its lead sessions at work (a seat's own turn), under a family word no pool has.
pub(crate) fn lead_key(family: &str) -> String {
    format!("{family} lead")
}

/// Recent `(at, total_child_subagents)` samples per `(base_family, project)` from `<root>/.state/lane-capacity.jsonl`.
/// Cold start reads at most `LANE_CAPACITY_TAIL_BYTES` (4 MiB) from the tail; warm calls hit a settled `FileStamp`
/// with zero file reads and fold only appended bytes via an inode/offset/tail-mark cursor. Absent files return
/// `Ok(empty)`; symlinks or I/O errors return `Err`.
pub(crate) fn lane_capacity_samples(root: &Path, s: &Settings, now: f64) -> Result<(Arc<FamilyLaneSamples>, Arc<SeatHelperSamples>), String> {
    use std::io::{Read, Seek, SeekFrom};
    static CACHE: OnceLock<Mutex<Vec<LaneCursor>>> = OnceLock::new();
    let path = root.join(".state").join("lane-capacity.jsonl");
    let key = s.words("capacity.provider_families").join("\n");
    let mut held = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let at = held.iter().position(|c| c.path == path);
    if let Some((stamp, true)) = fleetd_infra::filecache::settled_file(&path) {
        if let Some(i) = at {
            if held[i].stamp == Some(stamp) && held[i].key == key {
                let out = (Arc::clone(&held[i].samples), Arc::clone(&held[i].seats));
                fleetd_infra::filecache::touch(&mut held, i);
                return Ok(out);
            }
        }
    }
    // fail-open-allow: NotFound is an absent optional ledger (Ok(empty)); any other I/O error or non-file returns Err to Room::unread
    let opened = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true)
        .and_then(|f| f.metadata().map(|m| (f, m)));
    let (mut f, meta) = match opened {
        Ok(got) if got.1.is_file() => got,
        Ok(_) => {
            if let Some(i) = at { held.remove(i); }
            return Err(format!("{} did not read (not a regular file)", path.display()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(i) = at { held.remove(i); }
            return Ok(Default::default());
        }
        Err(e) => {
            if let Some(i) = at { held.remove(i); }
            return Err(format!("{} did not read ({e})", path.display()));
        }
    };
    #[cfg(unix)]
    let file = { use std::os::unix::fs::MetadataExt; (meta.dev(), meta.ino()) };
    #[cfg(not(unix))]
    let file = (0, 0);
    let len = meta.len();
    let pre_stamp = FileStamp::from_meta(&meta);
    let tail_ok = |f: &mut std::fs::File, offset: u64, mark: &[u8]| -> bool {
        let n = offset.min(FINGERPRINT);
        n as usize == mark.len() && bytes_at(f, offset - n, n).as_deref() == Some(mark)
    };
    let mut cur = match at.map(|i| held.remove(i)) {
        Some(c) if c.file == file && c.key == key && c.offset <= len && tail_ok(&mut f, c.offset, &c.tail_mark) => c,
        _ => {
            let start = len.saturating_sub(LANE_CAPACITY_TAIL_BYTES);
            LaneCursor { path: path.clone(), key, file, stamp: None, offset: start, tail_mark: Vec::new(), samples: Arc::default(), seats: Arc::default() }
        }
    };
    if len > cur.offset {
        let seek_start = cur.offset;
        f.seek(SeekFrom::Start(seek_start)).map_err(|e| format!("{} did not read ({e})", path.display()))?;
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 1 << 20];
        let mut left = len - seek_start;
        let mut pos = seek_start;
        let map = Arc::make_mut(&mut cur.samples);
        let each = Arc::make_mut(&mut cur.seats);
        let mut skip_partial = seek_start > 0 && map.is_empty();
        while left > 0 {
            let want = chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = f.read(&mut chunk[..want]).map_err(|e| format!("{} did not read ({e})", path.display()))?;
            if n == 0 { break; }
            left -= n as u64;
            buf.extend_from_slice(&chunk[..n]);
            let Some(end) = buf.iter().rposition(|b| *b == b'\n') else { continue };
            for line in buf[..end].split(|b| *b == b'\n') {
                if skip_partial {
                    skip_partial = false;
                    continue;
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(row) = fleetd_infra::json::decode::<Value>(line) else { continue };
                let Some(ts) = row["at"].as_f64().filter(|t| t.is_finite()) else { continue };
                let mut totals: BTreeMap<(String, String), i64> = BTreeMap::new();
                for seat in row["seats"].as_array().into_iter().flatten() {
                    let Some(arr) = seat.as_array() else { continue };
                    let Some(raw_fam) = arr.get(2).and_then(Value::as_str).filter(|f| !f.is_empty() && *f != "-") else { continue };
                    let Some(subs) = fleetd_bones::lanecap_sample::helpers_of(seat) else { continue };
                    if let Some(name) = arr.first().and_then(Value::as_str) {
                        each.entry(name.to_owned()).or_default().push((ts, subs as f64));
                    }
                    let proj = arr.get(1).and_then(Value::as_str).unwrap_or_default().to_owned();
                    let fam = family_word(raw_fam, s);
                    // A row's running count is its own turn and its helpers.
                    let turns = arr.get(3).and_then(Value::as_i64).map_or(0, |run| (run - subs).max(0));
                    *totals.entry((lead_key(&fam), proj.clone())).or_insert(0) += turns;
                    *totals.entry((fam, proj)).or_insert(0) += subs;
                }
                for (key, subs) in totals {
                    map.entry(key).or_default().push((ts, subs as f64));
                }
            }
            pos += end as u64 + 1;
            buf.drain(..=end);
        }
        cur.offset = pos;
        let mark_len = pos.min(FINGERPRINT);
        cur.tail_mark = bytes_at(&mut f, pos - mark_len, mark_len).unwrap_or_default();
        let cutoff = now - LANE_CAPACITY_KEEP_S;
        for pts in map.values_mut().chain(each.values_mut()) {
            pts.retain(|(t, _)| *t >= cutoff);
        }
    }
    cur.stamp = f
        .metadata()
        .ok()
        .map(|post| FileStamp::from_meta(&post))
        .filter(|post| *post == pre_stamp);
    let out = (Arc::clone(&cur.samples), Arc::clone(&cur.seats));
    held.push(cur);
    if held.len() > LANE_CAPACITY_CACHE_CAP {
        held.remove(0);
    }
    Ok(out)
}

/// The modes ledger's last row per family, read WHOLE (`fold_appended`), so a family whose last row is old keeps
/// it. A row that does not read could be a family's last: inside the trailing `planner.modes_tail_bytes` the holds
/// are then UNKNOWN, never the row before it; an older one was outlived by the rows after it. An absent ledger has
/// no rows; any other failure is the ledger's, said.
fn ledger(path: &Path, tail_bytes: u64, s: &Settings) -> Result<BTreeMap<String, Value>, String> {
    type Rows = (BTreeMap<String, Value>, Vec<(u64, String)>);
    static CACHE: OnceLock<Mutex<Vec<LineCursor<Rows>>>> = OnceLock::new();
    let key = s.words("capacity.provider_families").join("\n");
    let got = fold_appended(CACHE.get_or_init(Default::default), path, &key, &mut |(rows, bad): &mut Rows, end, line| {
        match fleetd_infra::json::decode::<Value>(line) {
            Ok(mut row) => if let Some(fam) = row["family"].as_str().filter(|f| !f.is_empty()).map(|f| family_word(f, s)) {
                row["family"] = json!(fam);
                rows.insert(fam, row);
            },
            Err(e) => bad.push((end, e.to_string())),
        }
    })?;
    let Some(((rows, bad), len)) = got else { return Ok(BTreeMap::new()) };
    match bad.iter().rev().find(|(end, _)| len.saturating_sub(*end) < tail_bytes) {
        Some((_, e)) => Err(format!("{} holds a row that does not read ({e})", path.display())),
        None => Ok(rows),
    }
}

/// [`memo_at`]'s per-file cache.
static CACHE: OnceLock<Mutex<MemoCacheMap>> = OnceLock::new();

/// Every memo in the state dir, each through the base crate's no-follow bounded read.
fn memos(dir: &Path, s: &Settings) -> Result<Vec<Memo>, (&'static str, String)> {
    read_memos(dir, s, |_, _| {})
}

/// The room needs a complete set. Let the family cap see each individual reading even if the set is incomplete.
pub(crate) fn read_memos(dir: &Path, s: &Settings, mut visit: impl FnMut(&str, Option<&Memo>)) -> Result<Vec<Memo>, (&'static str, String)> {
    let unread = |why: String| ("UNKNOWN", why);
    let listed = |e: std::io::Error| unread(format!("resident slots memos unreadable: {}", e.kind()));
    let mut names: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(listed)? {
        let entry = entry.map_err(listed)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(MEMO_PREFIX) && name.ends_with(".json") {
            names.push((name, entry.path()));
        }
    }
    const SLOTS_MEMO_MAX: usize = 512;
    if names.len() > SLOTS_MEMO_MAX {
        return Err(unread(format!("resident slots memos over budget: {} files", names.len())));
    }
    let max = s.number("planner.slots_memo_max_bytes").unwrap_or_default() as u64;
    let cache = CACHE.get_or_init(Default::default);
    let live_paths: BTreeSet<&Path> = names.iter().map(|(_, p)| p.as_path()).collect();
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|p, _| p.parent() != Some(dir) || live_paths.contains(p.as_path()));
    }
    let mut out = Vec::with_capacity(names.len());
    let mut first_error = None;
    for (name, path) in &names {
        match memo_at(path, max) {
            Ok(Some(memo)) => {
                visit(&memo.name, Some(&memo));
                out.push(memo);
            }
            Ok(None) => continue,
            Err(why) => {
                visit(&name[MEMO_PREFIX.len()..name.len() - ".json".len()], None);
                first_error.get_or_insert_with(|| unread(format!("resident slots memo {name} {why}")));
            }
        }
    }
    first_error.map_or(Ok(out), Err)
}

/// One seat's memo file as every reader of it reads it: None when there is none, why when it does not read. Cached by
/// the file's stamp.
pub fn memo_at(path: &Path, max: u64) -> Result<Option<Memo>, String> {
    let int = |v: &Value| v.as_i64().filter(|_| v.is_i64() || v.is_u64());
    let text = |v: &Value| v.as_str().filter(|t| !t.is_empty()).map(str::to_owned);
    let cache = CACHE.get_or_init(Default::default);
    let before = fleetd_infra::filecache::settled_file(path);
    if let Some((stamp, true)) = before {
        if stamp.len <= max {
            let held = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_stamp, cached_max, memo)) = held.get(path) {
                if *cached_stamp == stamp && *cached_max == max {
                    return Ok(Some(memo.clone()));
                }
            }
        }
    }
    let bytes = match fleetd_infra::fs::read_no_follow(path, max, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
            return Ok(None);
        }
        Err(e) => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
            return Err(format!("did not read ({e})"));
        }
    };
    let doc: Value = match fleetd_infra::json::decode(&bytes) {
        Ok(doc) => doc,
        Err(e) => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
            return Err(format!("does not read ({e})"));
        }
    };
    let Some(at) = doc["at"]
        .as_f64()
        .filter(|_| fleetd_infra::json::py_eq_int(doc.get("v"), MEMO_VERSION))
    else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        return Err(format!("is not a version-{MEMO_VERSION} memo with a time"));
    };
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let stem = name.strip_prefix(MEMO_PREFIX).and_then(|n| n.strip_suffix(".json")).unwrap_or_default();
    let memo = Memo {
        name: text(&doc["seat"]).unwrap_or_else(|| stem.to_owned()),
        // The stop-guard writes the literal UNKNOWN when it read no family: that is no family, and the register's stands.
        family: text(&doc["family"]).filter(|f| f != "UNKNOWN"),
        project: text(&doc["project"]),
        free: int(&doc["free"]),
        running: int(&doc["running"]),
        waiting: int(&doc["waiting"]),
        helpers: int(&doc["helpers"]).unwrap_or(0),
        cap: doc["effective"].clone(),
        at,
        session_id: doc.get("subagents").and_then(|s| text(&s["session_id"])),
        transcript_path: doc.get("subagents").and_then(|s| text(&s["transcript_path"])),
    };
    if let Some((stamp, true)) = before {
        if fleetd_infra::filecache::settled_file(path).is_some_and(|(after, settled)| settled && after == stamp) {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            if held.len() >= MEMO_CACHE_CAP && !held.contains_key(path) {
                held.clear();
            }
            held.insert(path.to_path_buf(), (stamp, max, memo.clone()));
        } else {
            cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        }
    } else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }
    Ok(Some(memo))
}

/// The idle-lane sample's reading of a tick's seats (fleetd-tasks cannot name this crate, so the front binds it): loads
/// planner settings once per tick (failing the pass when they do not read, never appending an empty row), then reads each
/// seat's fresh or stale memo, the places its helpers take as the door and the board judge them (ceilings `taken_of`),
/// and whether it is told to finish first.
pub fn lane_places(global: &Path) -> fleetd_tasks::resident::lanecap::Places {
    let global = global.to_path_buf();
    std::sync::Arc::new(move |seats: &[String]| {
        let s = Settings::load(&global)?;
        let dir = s.path(&global, "planner.slots_dir");
        let max = s.number("planner.slots_memo_max_bytes").unwrap_or_default() as u64;
        let mut out = BTreeMap::new();
        for seat in seats {
            let Some(memo) = memo_at(&memo_path(&dir, seat), max).ok().flatten() else { continue };
            let (Some(taken), Some(effective)) = (memo.taken(&s), memo.cap.as_i64()) else { continue };
            out.insert(seat.clone(), fleetd_tasks::resident::lanecap::SeatPlaces {
                project: memo.project.unwrap_or_else(|| "-".to_string()),
                taken,
                effective,
                at: memo.at,
                finishing: crate::board::finish_first(memo.running, memo.waiting, &s).is_some(),
            });
        }
        Ok(out)
    })
}

fn model_family(record: &Value, root: &Path, s: &Settings, cards: &Cards) -> Result<Option<String>, String> {
    if let Some(model) = record["upstream_model"].as_str().filter(|m| !m.is_empty()) {
        let Some(provider) = record["provider"].as_str().filter(|p| !p.is_empty() && !p.contains('/') && !p.starts_with('.')) else {
            return Ok(None);
        };
        let mut held = cards.lock().unwrap_or_else(|p| p.into_inner());
        let card = held.entry(provider.to_owned()).or_insert_with(|| {
            let max = s.number("planpace.record_max_bytes").unwrap_or_default() as u64;
            card_families(&root.join("providers").join(provider).join("config.json"), max)
        });
        return card.clone().map(|card| card.map(|card| card_model_family(model, &card)));
    }
    let native = record["harness"].as_str() == s.get("seats.native_harness").as_str();
    Ok(record["family"].as_str().filter(|f| !f.is_empty()).or(native.then_some("anthropic")).map(|f| family_word(f, s)))
}

/// The provider cards one look read, by provider.
type Cards = Mutex<BTreeMap<String, Result<Option<Families>, String>>>;

/// The reading when the settings do not read: every figure UNKNOWN naming why, none computed under the defaults.
fn unread(seat: &str, now: f64, why: &str, record: Value) -> Value {
    json!({"at": now, "seat": seat, "running": {"count": null, "why": why, "working": null, "waiting": null},
           "limit": null, "limit_why": why, "limit_bound": null, "pools": {"rooms": null, "why": why}, "own": null,
           "seats_room": {"count": null, "why": why, "state": "UNKNOWN"}, "family_lanes": null, "modes": null,
           "modes_why": why, "mode": null, "mode_why": why, "seat_record": record})
}

/// `capacity.read(seat)` at `now`: `running` is the census's `{live, why, parts}` for the calling session.
pub fn read(inputs: &Inputs, room: &Room, root: &Path, seat: &str, census: &Value, now: f64) -> Value {
    read_with(inputs, room, root, seat, census, now, None)
}

/// Hosted `capacity.read(seat)` for `rules/capacity_note.ts`: identical to [`read`] on every field
/// retained by [`crate::facts::capacity_note_read`].
pub(crate) fn read_for_capacity_note(
    inputs: &Inputs,
    room: &Room,
    root: &Path,
    seat: &str,
    census: &Value,
    now: f64,
) -> Value {
    let record = inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.record.clone()).unwrap_or(Value::Null);
    let s = match &inputs.settings {
        Ok(s) => s,
        Err(why) => return unread(seat, now, &format!("settings unread ({why})"), record),
    };
    let look = Look::new(inputs, room, root, s, now, None);
    let mut out = look.seat(seat, census, now);
    let shared = look.shared();
    for key in ["pools", "seats_room"] {
        out.insert(key.into(), shared[key].clone());
    }
    Value::Object(out)
}

/// `read`, over the burn modes this look already read (`look_modes`), or reading them here when `look` is None.
pub fn read_with(inputs: &Inputs, room: &Room, root: &Path, seat: &str, census: &Value, now: f64,
                 look: Option<&BTreeMap<String, modes::Mode>>) -> Value {
    let record = inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.record.clone()).unwrap_or(Value::Null);
    let s = match &inputs.settings {
        Ok(s) => s,
        Err(why) => return unread(seat, now, &format!("settings unread ({why})"), record),
    };
    let look = Look::new(inputs, room, root, s, now, look);
    let mut out = look.seat(seat, census, now);
    let shared = look.shared();
    for key in ["pools", "seats_room"] {
        out.insert(key.into(), shared[key].clone());
    }
    out.insert("modes".into(), json!(look.modes.values().map(modes::Mode::to_json).collect::<Vec<_>>()));
    out.insert("modes_why".into(), json!(room.prev.as_ref().err()));
    Value::Object(out)
}

pub fn look_modes(inputs: &Inputs, room: &Room, now: f64) -> Option<BTreeMap<String, modes::Mode>> {
    let s = inputs.settings.as_ref().ok()?;
    let fresh = room.fresh(s, now);
    let roster = fresh.is_ok().then(|| spend_roster(inputs, room, s)).flatten();
    let refused: Vec<Option<String>> = fresh.as_ref().map_or_else(|_| vec![], |m| m.iter().map(|m| refused_of(room, &m.name)).collect());
    let spenders = fresh.as_ref().map_or_else(|_| vec![], |m| spenders(m, &refused, s));
    let pools: &[Pool] = room.pools.as_deref().unwrap_or_default();
    Some(modes::modes_with_lanes(&room.root, pools, &spenders, roster.as_deref(), room.prev.as_ref().map_err(String::as_str), &inputs.budgets, Some(room.lane_samples.as_ref()), s, now))
}

type ModeMap = BTreeMap<String, modes::Mode>;
type ModesRead = Result<(ModeMap, Option<f64>), String>;

/// The planning modes at `now` with what the offboard records and the never-drawn rule took out of the same Room's pool list:
/// the pools dropped and the accounts seen, for the surfaces that print the pools from another read (`fleet creds`).
pub fn modes_with_notes_at(root: &Path, now: f64) -> (Result<ModeMap, String>, Vec<crate::offboard::Dropped>, Vec<String>) {
    let (modes, room, _) = read_modes_room(root, now, false);
    (modes.map(|(modes, _)| modes), room.offboarded, room.unused_accounts)
}

/// The planning modes at `now`, including any explicitly labelled recent history.
pub fn modes_at(root: &Path, now: f64) -> Result<BTreeMap<String, modes::Mode>, String> {
    modes_sample_at(root, now).map(|(modes, _)| modes)
}

/// The same shared read as modes_at, plus the last instant it can witness live branch execution.
/// Missing pools and planning-only history must not page an author or clear an existing page.
pub fn modes_sample_at(root: &Path, now: f64) -> Result<(BTreeMap<String, modes::Mode>, Option<f64>), String> {
    read_modes(root, now, false)
}

/// The same sample as [`modes_sample_at`] over an already-held resident reading (`Resident::held`),
/// avoiding disk reads on periodic ticks such as `timer:kernel:tick:lane-capacity`.
pub fn modes_sample_from_held(
    inputs: &Inputs,
    room: &Room,
    publication_fresh_until: Option<f64>,
    now: f64,
) -> Result<(BTreeMap<String, modes::Mode>, Option<f64>), String> {
    modes_sample_from_parts(inputs, room, publication_fresh_until, now, false)
}

/// Each seat the mode picture puts on a meter -> (percent left there, when that was read): what `fleet seat availability`
/// prints as the meter's `seats:`. A stale or unread meter (mode UNKNOWN) and a planning estimate name nobody. The wall
/// door ends a hand's rest early by it. The time is the vendor reading's own, never the record's publish time: one
/// reading published again is not a second one.
pub fn seat_meters(root: &Path, now: f64) -> BTreeMap<String, (f64, f64)> {
    let mut out: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let (read, room, inputs) = read_modes_room(root, now, true);
    let observed = |name: &str| room.pools.as_deref().ok()?.iter().find(|p| p.name == name)?.age_s.map(|age| now - age);
    let modes = read.map(|(modes, _)| modes).unwrap_or_default();
    // An unread meter (mode UNKNOWN) and an aged reading name nobody.
    on_meters(&inputs, &room, &modes, |seat, m| {
        let (Some(left), Some(at)) = (m.read_pct.filter(|_| m.mode != "UNKNOWN"), observed(m.pool)) else { return };
        let held = out.entry(seat.to_owned()).or_insert((left, at));
        if left < held.0 {
            *held = (left, at);
        }
    });
    out
}

pub fn picker_room(inputs: &Inputs, room: &Room, now: f64) -> Value {
    let mut out = shared_read(inputs, room, now).get("seats_room").cloned().unwrap_or(Value::Null);
    let modes = look_modes(inputs, room, now).unwrap_or_default();
    let mut laneless = std::collections::BTreeSet::new();
    on_meters(inputs, room, &modes, |seat, m| {
        if m.lanes == Some(0) {
            laneless.insert(seat.to_owned());
        }
    });
    for row in out.get_mut("seats").and_then(Value::as_array_mut).into_iter().flatten() {
        if row["name"].as_str().is_some_and(|n| laneless.contains(n)) {
            row["room"] = json!(0);
        }
    }
    out
}

/// One meter of the mode picture, as a seat on it reads it.
struct Meter<'a> {
    pool: &'a str,
    mode: &'a str,
    read_pct: Option<f64>,
    lanes: Option<i64>,
}

/// Each (seat, meter it is proven to draw) of the mode picture: the board's `seats:` column.
fn on_meters(inputs: &Inputs, room: &Room, modes: &ModeMap, mut each: impl FnMut(&str, Meter<'_>)) {
    for view in modes.values().flat_map(|mode| mode.by_pool.values()) {
        for seat in &view.seats {
            each(seat, Meter { pool: &view.pool, mode: &view.mode, read_pct: view.read_pct, lanes: view.lanes });
        }
    }
    let (Ok(s), Ok(pools)) = (inputs.settings.as_ref(), room.pools.as_ref()) else { return };
    let Some(roster) = spend_roster(inputs, room, s) else { return };
    let accounts = modes::pool_accounts(s);
    for mode in modes.values().filter(|m| m.by_pool.is_empty() && m.pools.len() == 1) {
        let Some(pool) = pools.iter().find(|p| p.name == mode.pool) else { continue };
        for seat in roster.iter().filter(|x| !x.name.is_empty() && modes::draws(x, pool, &accounts) == Some(true)) {
            each(&seat.name, Meter { pool: &mode.pool, mode: &mode.mode, read_pct: mode.read_pct, lanes: mode.lanes });
        }
    }
}

/// A planning estimate is not evidence for resting or lifting a seat.
pub(crate) fn switch_modes_at(root: &Path, now: f64) -> Result<BTreeMap<String, modes::Mode>, String> {
    read_modes(root, now, true).map(|(modes, _)| modes)
}

fn read_modes(root: &Path, now: f64, switching: bool) -> ModesRead {
    read_modes_room(root, now, switching).0
}

fn modes_sample_from_parts(
    inputs: &Inputs,
    room: &Room,
    until: Option<f64>,
    now: f64,
    switching: bool,
) -> ModesRead {
    let pools = room.pools.as_deref().unwrap_or_default();
    let history = pools.iter().find_map(|p| p.room.get("last_good_note").and_then(Value::as_str));
    match (switching, history) {
        (true, Some(note)) => Err(format!("planning only: {note}")),
        _ => look_modes(inputs, room, now)
            .ok_or_else(|| format!("settings unread ({})", inputs.settings.as_ref().err().cloned().unwrap_or_default()))
            .map(|modes| (modes, until.filter(|_| !pools.is_empty() && history.is_none()))),
    }
}

fn read_modes_room(root: &Path, now: f64, switching: bool) -> (ModesRead, Room, Inputs) {
    let (inputs, shared) = Inputs::load_with_shared(root, now);
    // A surviving external meter can still supply modes when the published
    // record failed. It cannot vouch for the missing families or their promises.
    let until = shared.as_ref().filter(|r| r.agy_doc.is_ok()).and_then(|r| r.publication_fresh_until.as_ref().ok().copied());
    let room = Room::load_with_shared(root, &inputs.settings, now, shared);
    let read = modes_sample_from_parts(&inputs, &room, until, now, switching);
    (read, room, inputs)
}

struct Look<'a> {
    inputs: &'a Inputs,
    room: &'a Room,
    root: &'a Path,
    s: &'a Settings,
    fresh: Result<Vec<&'a Memo>, (&'static str, String)>,
    modes: BTreeMap<String, modes::Mode>,
    cards: Cards,
}

impl<'a> Look<'a> {
    /// A look over `held` burn modes when its caller already read them (`read_with`), else over the modes read here once.
    fn new(inputs: &'a Inputs, room: &'a Room, root: &'a Path, s: &'a Settings, now: f64, held: Option<&BTreeMap<String, modes::Mode>>) -> Look<'a> {
        // `look_modes` reads the settings from `inputs` as `s` was: they read, so the modes are there.
        let modes = held.cloned().unwrap_or_else(|| look_modes(inputs, room, now).unwrap_or_default());
        Look { inputs, room, root, s, fresh: room.fresh(s, now), modes, cards: Mutex::new(BTreeMap::new()) }
    }

    /// The seat-independent half over this look's fresh memos (`shared_half`).
    fn shared(&self) -> Value {
        shared_half(&self.fresh, self.inputs, self.room, self.s)
    }

    /// One seat's own half over this look: `seat`, `running`, `limit`, `limit_why`, `own`, `family_lanes`, `mode`,
    /// `mode_why`, `meter` and `seat_record`. It reads no file but a provider card this look has not read yet.
    fn seat(&self, seat: &str, census: &Value, now: f64) -> Map<String, Value> {
        let (inputs, room, root, s) = (self.inputs, self.room, self.root, self.s);
        let record = inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.record.clone()).unwrap_or(Value::Null);
        let (limit, limit_why, limit_bound) = match inputs.spawn_limit_bound(seat) {
            Ok((cap, bound)) => (cap.limit.json(), Value::Null, if bound { json!(cap.source) } else { Value::Null }),
            Err(raised) => (Value::Null, json!(raised.text), Value::Null),
        };
        let count = census["live"].clone();
        let running = json!({"count": count, "why": if count.is_null() { json!("count did not read") } else { Value::Null },
                             "working": census["parts"]["working"], "waiting": census["parts"]["waiting"]});
        let (mode, mode_why) = match model_family(&record, root, s, &self.cards) {
            Ok(family) => {
                let clause = family.and_then(|f| modes::clause(&self.modes, &f, record["project"].as_str(), Some(seat), s));
                (clause.map_or(Value::Null, Value::from), Value::Null)
            }
            Err(why) => (Value::Null, json!(format!("the seat's family UNKNOWN: {why}"))),
        };
        let own = self.fresh.as_ref().ok().and_then(|m| m.iter().find(|m| m.name == seat).copied());
        let family_lanes = own.and_then(|own| {
            let family = own.family.as_deref()?;
            let fresh = self.fresh.as_ref().ok()?;
            let counts: Vec<i64> = fresh.iter().filter(|x| x.family.as_deref().is_some_and(|f| family_word(f, s) == family_word(family, s)))
                .filter_map(|x| x.running).collect();
            let in_budget = |b: &crate::words::Budget| inputs.members(b).iter().any(|(n, _)| n == seat);
            // `override`: the spend override over the mode's paced lanes, when one is in force and its pace does not say dry
            // (modes::family_width); a reader states over-width beside it and never holds on it.
            let (budget, why, over) = modes::family_width(family, own.project.as_deref(), Some(seat), in_budget, &inputs.budgets, &self.modes, s);
            let mut lanes = json!({"family": family_word(family, s), "running": (!counts.is_empty()).then(|| counts.iter().sum::<i64>()),
                                   "budget": budget, "why": why});
            if let Some(over) = over {
                lanes["override"] = json!(over);
            }
            Some(lanes)
        });
        Map::from_iter([
            ("at".into(), json!(now)), ("seat".into(), json!(seat)), ("running".into(), running), ("limit".into(), limit),
            ("limit_why".into(), limit_why), ("limit_bound".into(), limit_bound), ("own".into(), own_pools(inputs, room, seat, s)), ("family_lanes".into(), family_lanes.unwrap_or(Value::Null)), ("mode".into(), mode),
            ("mode_why".into(), mode_why), ("meter".into(), Value::Null), ("seat_record".into(), record),
        ])
    }
}

pub(crate) fn judge(inputs: &Inputs, room: &Room, prev: Result<&BTreeMap<String, Value>, &str>, unread: &mut BTreeMap<String, f64>,
                    s: &Settings, now: f64) -> BTreeMap<String, modes::Mode> {
    let fresh = room.fresh(s, now);
    let roster = fresh.is_ok().then(|| spend_roster(inputs, room, s)).flatten();
    let refused: Vec<Option<String>> = fresh.as_ref().map_or_else(|_| vec![], |m| m.iter().map(|m| refused_of(room, &m.name)).collect());
    let spenders = fresh.as_ref().map_or_else(|_| vec![], |m| spenders(m, &refused, s));
    let pools: &[Pool] = room.pools.as_deref().unwrap_or_default();
    modes::judge_with_lanes(&room.root, pools, &spenders, roster.as_deref(), prev, &inputs.budgets, Some(room.lane_samples.as_ref()), s, now, Some(unread))
}

/// Why `seat` is refused now: an open `walldoor` hold loaded into `room`.
pub fn refused_of(room: &Room, seat: &str) -> Option<String> {
    room.wall_door_refusals.get(seat).cloned()
}

/// The fresh memos as the modes count them, each with its refusal (`refused`, by memo).
/// Counts place-taking helpers (`ceilings::taken_of`, or working helpers when uncapped) rather than all alive helpers,
/// matching `lane-capacity.jsonl`'s `window_avg` unit so `modes::per_lane`'s fallback stays continuous below `wl.avg = 1.0`.
pub fn spenders<'a>(memos: &[&'a Memo], refused: &'a [Option<String>], s: &Settings) -> Vec<Spender<'a>> {
    memos.iter().zip(refused).map(|(m, r)| {
        Spender { name: &m.name, family: m.family.as_deref(), project: m.project.as_deref(), running: m.taken(s), refused: r.as_deref() }
    }).collect()
}

pub(crate) fn antigravity_binding(rec: &Value, family: Option<&str>, s: &Settings) -> (bool, Option<String>) {
    let explicit = rec
        .get("antigravity_group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_lowercase);
    let known = rec.get("antigravity_group").is_some()
        || rec["provider"].as_str() == Some("antigravity")
        || rec["cli"].as_str() == Some("agy")
        || rec["family"].as_str().is_some_and(|f| family_word(f, s) == "antigravity")
        || family.is_some_and(|f| family_word(f, s) == "antigravity")
        || rec["agent_cmd"].as_str().and_then(crate::autoswitch::agy::binary_of).is_some();
    let group = explicit.or_else(|| {
        known
            .then(|| fleetd_infra::seatfamily::antigravity_model_group(rec.as_object()?, &[]))
            .flatten()
    });
    (known, group)
}

pub(crate) fn antigravity_group_of(record: Option<&Value>, family: Option<&str>, s: &Settings) -> Option<String> {
    let rec = record.filter(|r| r.is_object() && !r.get("error").is_some_and(truthy))?;
    antigravity_binding(rec, family, s).1
}

fn spend_evidence(record: Option<&Value>, family: Option<&str>, agy_ambient: Option<&str>, parked: bool, s: &Settings) -> (bool, bool, Option<String>, Option<String>) {
    let Some(rec) = record.filter(|r| r.is_object() && !r.get("error").is_some_and(truthy)) else {
        return (parked, false, None, None);
    };
    let down = rec.get("desired_down").is_some_and(|v| !v.is_null());
    let (agy, group) = antigravity_binding(rec, family, s);
    let account = agy.then(|| {
        let cmd = rec["agent_cmd"].as_str().map(str::trim).unwrap_or_default();
        if let Some(live) = agy_ambient.filter(|a| !a.is_empty() && (cmd.is_empty() || crate::autoswitch::agy::runs_ambient(cmd))) {
            return Some(live.to_owned());
        }
        if cmd.is_empty() {
            return None;
        }
        let accts = crate::autoswitch::agy::accounts(&s.words("autoswitch.agy_accounts"));
        crate::autoswitch::agy::account_of(&accts, cmd).map(|a| a.name.clone())
    }).flatten();
    (parked, down, group, account)
}

pub(crate) fn roster_asks(inputs: &Inputs, room: &Room, s: &Settings) -> BTreeSet<String> {
    let mut ask = BTreeSet::new();
    if room.pools.as_ref().is_ok_and(|p| modes::has_multi_pool(p, s)) {
        if let Ok(reg) = &inputs.register {
            ask.extend(reg.keys().cloned());
        }
        if let Ok(memos) = &room.memos {
            ask.extend(memos.iter().map(|m| m.name.clone()));
        }
    }
    ask
}

/// The seats a process census's answers prove gone (`NOT_RUNNING`); any other word, or an answer that did not read, proves nothing.
fn live_of(answers: &BTreeMap<String, Result<String, String>>, seat: &str) -> (Value, Value) {
    // The words that mean the seat can take a spawn, exactly as fleetd-seats' state words spell them (state::WORKING,
    // state::LISTENING), read case-insensitively.
    const CAN_WORK: [&str; 2] = ["working", "listening"];
    match answers.get(seat) {
        Some(Ok(word)) if CAN_WORK.contains(&word.trim().to_lowercase().as_str()) => (json!(true), Value::Null),
        Some(Ok(word)) if word.trim().is_empty() || word.trim().eq_ignore_ascii_case("unknown") => {
            (Value::Null, json!(format!("the seat's verdict is {}", if word.trim().is_empty() { "empty" } else { "Unknown" })))
        }
        Some(Ok(word)) => (json!(false), json!(format!("the seat reads {}", word.trim()))),
        Some(Err(why)) => (Value::Null, json!(format!("the seat's verdict did not read: {why}"))),
        // Not named to the verdict reader: the row says so rather than claiming either.
        None => (Value::Null, json!("the seat's verdict was not asked")),
    }
}

pub(crate) fn proven_gone(answers: BTreeMap<String, Result<String, String>>) -> BTreeSet<String> {
    answers.into_iter().filter(|(_, word)| word.as_deref() == Ok(fleetd_seats::lifecycle::NOT_RUNNING)).map(|(seat, _)| seat).collect()
}

pub(crate) fn spend_roster(inputs: &Inputs, room: &Room, s: &Settings) -> Option<Vec<RosterSeat>> {
    let register = inputs.register.as_ref().ok()?;
    let all_memos = room.memos.as_ref().ok()?;
    let by_name: BTreeMap<&str, &Memo> = all_memos.iter().map(|m| (m.name.as_str(), m)).collect();
    let names: BTreeSet<&str> = register.keys().map(String::as_str).chain(by_name.keys().copied()).collect();
    let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let memo = by_name.get(name).copied();
        let record = register.get(name).and_then(|seat| seat.record.as_ref());
        let known = record.and_then(Value::as_object).filter(|o| !o.get("error").is_some_and(truthy));
        let family = known.and_then(|o| text(o.get("family"))).or_else(|| memo.and_then(|m| m.family.clone()));
        let project = known.and_then(|o| text(o.get("project"))).or_else(|| memo.and_then(|m| m.project.clone()));
        let (parked, down, antigravity_group, account) = spend_evidence(record, family.as_deref(), room.agy_ambient_account.as_deref(), room.wall_door_refusals.contains_key(name), s);
        let model = known.and_then(|o| text(o.get("model")).or_else(|| text(o.get("upstream_model"))));
        out.push(RosterSeat { name: name.to_owned(), family, project, parked, down, gone: room.gone.contains(name),
                              antigravity_group, account, model });
    }
    Some(out)
}

fn seat_row(m: &Memo, s: &Settings, verdicts: &BTreeMap<String, Result<String, String>>) -> Value {
    let (live, live_why) = live_of(verdicts, &m.name);
    let mut row = json!({"name": m.name, "family": m.family, "family_word": m.family.as_deref().map(|f| family_word(f, s)),
           "project": m.project, "room": m.free, "running": m.running, "parked": m.waiting, "cap": m.cap, "at": m.at, "live": live,
           "live_why": live_why});
    if crate::board::finish_first(m.running, m.waiting, s).is_some() {
        row["finishing"] = json!(true);
    }
    row
}

pub(crate) fn room_json(p: &Pool) -> Value {
    // `reset_walk` rides along (its accounts' refills and strand_pct, nothing else): the homed-waste clause reads the
    // room a homed pool's refill would strand from the same rows the modes judge (facts::homed_waste).
    let walk = p.room.get("reset_walk").filter(|w| w.is_object()).map(|w| json!({
        "accounts": w["accounts"].as_array().into_iter().flatten().map(|a| json!({
            "label": a["label"], "reset_at": a["reset_at"], "size": a["size"], "strand_pct": a["strand_pct"], "used_pct": a["used_pct"],
        })).collect::<Vec<Value>>(),
        "through": w["through"], "known": w["known"],
    }));
    json!({"name": p.name, "family": p.family, "scope": p.scope, "homed": p.homed, "project": p.project,
           "left_pct": p.remaining_pct, "capacity_pct": p.capacity_pct,
           "credit_pct": p.credit_pct, "quota_known": p.quota_known, "burn_pct_h": p.burn_pct_h, "reset_h": p.reset_h,
           "pace_reset_h": p.pace_reset_h, "act": p.spent.then_some("spent"), "says": p.says, "reset_walk": walk})
}

fn own_pools(inputs: &Inputs, room: &Room, seat: &str, s: &Settings) -> Value {
    let Ok(family) = inputs.family_of(seat) else { return Value::Null };
    let pools: &[Pool] = room.pools.as_deref().unwrap_or_default();
    let want = family_word(&family, s);
    let rec = inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.record.as_ref());
    let seat_project = rec.and_then(|r| r["project"].as_str()).filter(|p| !p.is_empty());
    let agy_seat = (want == "antigravity").then(|| {
        let (parked, down, antigravity_group, account) =
            spend_evidence(rec, Some(&family), room.agy_ambient_account.as_deref(), room.wall_door_refusals.contains_key(seat), s);
        RosterSeat {
            name: seat.to_owned(),
            family: Some(family.clone()),
            project: seat_project.map(str::to_owned),
            parked,
            down,
            gone: false,
            antigravity_group,
            account,
            model: rec.and_then(|r| r["model"].as_str().or_else(|| r["upstream_model"].as_str())).map(str::to_owned),
        }
    });
    if let Some(rs) = &agy_seat {
        let seat_pool = rec.and_then(|r| r["pool"].as_str());
        if let Ok(bound) = modes::agy_seat_bound_pool(rs, seat_pool, pools, s) {
            if modes::agy_pool_takeability_ok(bound) || bound.quota_known {
                return json!({"kind": "pools", "family": want, "rooms": [room_json(bound)]});
            }
        }
    }
    let family_pools: Vec<&Pool> = pools.iter().filter(|p| family_word(&p.family, s) == want).collect();
    let homed_mine: Vec<&Pool> = family_pools
        .iter()
        .copied()
        .filter(|p| p.homed && seat_project.is_some() && p.project.as_deref() == seat_project)
        .collect();
    let mut selected: Vec<&Pool> = if !homed_mine.is_empty() {
        homed_mine
    } else {
        let primary: Vec<&Pool> = family_pools
            .iter()
            .copied()
            .filter(|p| !p.homed && matches!(p.scope.as_deref(), None | Some("shared")))
            .collect();
        if !primary.is_empty() {
            primary
        } else {
            family_pools
                .iter()
                .copied()
                .filter(|p| !p.homed && (p.project.is_none() || p.project.as_deref() == seat_project))
                .collect()
        }
    };
    if let Some(rs) = &agy_seat {
        if rs.account.as_deref().is_some_and(|a| !a.is_empty()) {
            let accounts = modes::pool_accounts(s);
            let kept: Vec<&Pool> = selected
                .iter()
                .copied()
                .filter(|p| modes::draws(rs, p, &accounts) != Some(false))
                .collect();
            if !kept.is_empty() {
                selected = kept;
            }
        }
    }
    let mine: Vec<Value> = selected.into_iter().map(room_json).collect();
    if mine.is_empty() {
        return Value::Null;
    }
    json!({"kind": "pools", "family": want, "rooms": mine})
}

/// Canonical pool resolution for Maslow Layer 6 (`tokens`), reusing `spend_evidence`, `modes::family_word`,
/// `modes::agy_seat_bound_pool`, `modes::draws`, `modes::pool_accounts`, and `own_pools`'s homed/primary selection.
#[derive(Debug)]
pub enum TokenPoolMatch<'a> {
    Matched {
        pool: &'a Pool,
        /// Account/binding label resolved from planner metadata when the process home does not identify it.
        account_label: Option<String>,
    },
    Unmatched(&'static str),
}

fn pool_matches_account(p: &Pool, account: &str, digest: &str, measured: &str) -> bool {
    p.members.iter().any(|m| m == account)
        || p.room.get("member_logins").and_then(Value::as_object).is_some_and(|m| {
            m.get(digest)
                .or_else(|| m.get(account))
                .and_then(Value::as_str)
                .is_some_and(|key| !key.is_empty())
        })
        || p.room
            .get("login_digests")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(digest)))
        || p.room
            .get("fold")
            .and_then(|f| f.get("accounts"))
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|r| r.get("key").and_then(Value::as_str) == Some(measured)))
        || p.room
            .get("unit_basis")
            .and_then(|u| u.get("sizes"))
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|pair| pair.get(0).and_then(Value::as_str) == Some(measured)))
}

/// Resolve the single pool a live seat spends for Layer 6 (`tokens`), failing closed (`Unmatched`) when
/// zero or multiple pools match.
///
/// - When `process_account` is `Some(account)` (native Claude login email or native Codex home name),
///   matches strictly by account membership (`members`, `member_logins`, `login_digests`, or `m-<digest>`
///   in `fold.accounts`/`unit_basis.sizes`), narrowed by `family_word` when `family_hint` is given.
/// - For `antigravity` seats, reuses `spend_evidence` + `modes::agy_seat_bound_pool`.
/// - For meter-split/vendor (e.g. Devin) and proxy families with a known spending family, reuses
///   `modes::draws` (meter/drawn_by) and `own_pools`'s homed -> primary shared -> project-compatible selection.
#[allow(clippy::too_many_arguments)]
pub fn resolve_token_pool<'a>(
    seat: &str,
    record: Option<&Value>,
    process_account: Option<&str>,
    family_hint: Option<&str>,
    agy_ambient_account: Option<&str>,
    pools: &'a [Pool],
    s: &Settings,
) -> TokenPoolMatch<'a> {
    let want = family_hint.filter(|f| !f.trim().is_empty()).map(|f| family_word(f, s));
    if let Some(account) = process_account {
        let digest = crate::credhomes::login_digest(account);
        let measured = format!("m-{digest}");
        let mut matched = pools.iter().filter(|p| {
            want.as_deref().is_none_or(|wf| family_word(&p.family, s) == wf)
                && pool_matches_account(p, account, &digest, &measured)
        });
        let Some(p) = matched.next() else {
            return TokenPoolMatch::Unmatched("no pool matches this seat's account");
        };
        if matched.next().is_some() {
            return TokenPoolMatch::Unmatched("multiple pools match this seat's account");
        }
        return TokenPoolMatch::Matched { pool: p, account_label: None };
    }

    let Some(want) = want else {
        return TokenPoolMatch::Unmatched("process account unread");
    };
    let seat_project = record.and_then(|r| r["project"].as_str()).filter(|p| !p.is_empty());
    let seat_pool = record.and_then(|r| r["pool"].as_str()).filter(|p| !p.is_empty());
    let model = record
        .and_then(|r| r["model"].as_str().or_else(|| r["upstream_model"].as_str()))
        .map(str::to_owned);

    if want == "antigravity" {
        let (parked, down, antigravity_group, account) =
            spend_evidence(record, family_hint, agy_ambient_account, false, s);
        let rs = RosterSeat {
            name: seat.to_owned(),
            family: family_hint.map(str::to_owned),
            project: seat_project.map(str::to_owned),
            parked,
            down,
            gone: false,
            antigravity_group,
            account,
            model,
        };
        return match modes::agy_seat_bound_pool(&rs, seat_pool, pools, s) {
            Ok(bound) => {
                let label = rs
                    .account
                    .or_else(|| bound.room.get("account").and_then(Value::as_str).map(str::to_owned))
                    .or_else(|| Some(bound.name.clone()));
                TokenPoolMatch::Matched { pool: bound, account_label: label }
            }
            Err(_) => TokenPoolMatch::Unmatched("no pool matches this seat's account"),
        };
    }

    // Layer 6 checks Room::stated_seat_walls before resolving shared pools.
    // Live vendor-meter pools (`vendor-usage.json`) bind proxy seats whose proxy configs point at that vendor
    // (explicit `drawn_by`, matching `record["provider"]`, or covered `families` when `record["provider"]` is unset),
    // taking precedence over an empty pane-host stub of the model family name (e.g., `opencodeGo` over `deepseek` stub).
    let rec_provider = record
        .and_then(|r| r.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let vendor_pools: Vec<&Pool> = pools
        .iter()
        .filter(|p| p.room.get("source").and_then(Value::as_str) == Some("vendor meter"))
        .collect();
    if !vendor_pools.is_empty() {
        let vendor_drawn: Vec<&Pool> = vendor_pools
            .iter()
            .copied()
            .filter(|p| {
                p.room
                    .get("drawn_by")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(seat)))
            })
            .collect();
        let vendor_matched = if !vendor_drawn.is_empty() {
            vendor_drawn
        } else {
            vendor_pools
                .into_iter()
                .filter(|p| match rec_provider {
                    Some(rp) => {
                        p.room.get("vendor_provider").and_then(Value::as_str) == Some(rp)
                            || family_word(&p.family, s) == family_word(rp, s)
                    }
                    None => p
                        .room
                        .get("families")
                        .and_then(Value::as_array)
                        .is_some_and(|fams| {
                            fams.iter()
                                .filter_map(Value::as_str)
                                .any(|f| family_word(f, s) == want)
                        }),
                })
                .collect()
        };
        if vendor_matched.len() == 1 {
            let p = vendor_matched[0];
            return TokenPoolMatch::Matched {
                pool: p,
                account_label: Some(format!("pool:{}", p.family)),
            };
        }
        if vendor_matched.len() > 1 {
            return TokenPoolMatch::Unmatched("multiple pools match this seat's account");
        }
    }

    let family_pools: Vec<&Pool> = pools.iter().filter(|p| family_word(&p.family, s) == want).collect();
    if family_pools.is_empty() {
        return TokenPoolMatch::Unmatched("no pool matches this seat's account");
    }
    let rs = RosterSeat {
        name: seat.to_owned(),
        family: family_hint.map(str::to_owned),
        project: seat_project.map(str::to_owned),
        parked: false,
        down: false,
        gone: false,
        antigravity_group: None,
        account: None,
        model,
    };
    let accounts = modes::pool_accounts(s);
    let drawn: Vec<&Pool> = family_pools
        .iter()
        .copied()
        .filter(|p| modes::draws(&rs, p, &accounts) == Some(true))
        .collect();
    if drawn.len() == 1 {
        let p = drawn[0];
        let label = p.members.first().cloned().or_else(|| Some(p.name.clone()));
        return TokenPoolMatch::Matched { pool: p, account_label: label };
    }
    if drawn.len() > 1 {
        return TokenPoolMatch::Unmatched("multiple pools match this seat's account");
    }

    let eligible: Vec<&Pool> = family_pools
        .into_iter()
        .filter(|p| p.room.get("meter").is_none() && modes::draws(&rs, p, &accounts) != Some(false))
        .collect();
    // A configured pool is a hint among eligible rooms, not evidence against the live meter.
    if let Some(sp) = seat_pool {
        let mut explicit = eligible.iter().copied()
            .filter(|p| p.room.get("pool_id").and_then(Value::as_str) == Some(sp) || p.name == sp);
        if let Some(p) = explicit.next() {
            if explicit.next().is_some() {
                return TokenPoolMatch::Unmatched("multiple pools match this seat's account");
            }
            let label = p.members.first().cloned().or_else(|| Some(p.name.clone()));
            return TokenPoolMatch::Matched { pool: p, account_label: label };
        }
    }
    let homed_mine: Vec<&Pool> = eligible
        .iter()
        .copied()
        .filter(|p| p.homed && seat_project.is_some() && p.project.as_deref() == seat_project)
        .collect();
    let selected: Vec<&Pool> = if !homed_mine.is_empty() {
        homed_mine
    } else {
        let primary: Vec<&Pool> = eligible
            .iter()
            .copied()
            .filter(|p| !p.homed && matches!(p.scope.as_deref(), None | Some("shared")))
            .collect();
        if !primary.is_empty() {
            primary
        } else {
            eligible
                .into_iter()
                .filter(|p| !p.homed && (p.project.is_none() || p.project.as_deref() == seat_project))
                .collect()
        }
    };
    match selected.as_slice() {
        [p] => TokenPoolMatch::Matched { pool: p, account_label: Some(format!("pool:{want}")) },
        [] => TokenPoolMatch::Unmatched("no pool matches this seat's account"),
        _ => TokenPoolMatch::Unmatched("multiple pools match this seat's account"),
    }
}

pub(crate) fn wall(reading: &Value) -> Option<String> {
    let rooms = reading["own"]["rooms"].as_array()?;
    let has_primary = rooms.iter().any(|r| r["scope"].as_str() != Some("detail"));
    let active: Vec<&Value> = rooms
        .iter()
        .filter(|r| !has_primary || r["scope"].as_str() != Some("detail"))
        .collect();
    if reading["own"]["family"].as_str() == Some("antigravity")
        && active.len() > 1
        && active.iter().any(|r| r["act"] != "spent" && r["left_pct"].as_f64().is_some_and(|l| l > 0.0))
    {
        return None;
    }
    let spent: Vec<String> = active
        .into_iter()
        .filter(|r| r["act"] == "spent" || r["left_pct"].as_f64().is_some_and(|l| l <= 0.0))
        .map(|r| {
            let reset = r["pace_reset_h"].as_f64().map_or_else(|| "UNKNOWN".to_owned(), hours);
            format!("{} spent, next reset {reset}", r["name"].as_str().unwrap_or("pool UNKNOWN"))
        })
        .collect();
    (!spent.is_empty()).then(|| format!("your pool is at its wall: {}", spent.join("; ")))
}

pub fn line(reading: &Value, px: Option<f64>) -> String {
    line_with_wall(reading, wall(reading).as_deref(), px)
}

/// The homed project's own pool as the reading carries it: `capacity.homed_pools` words
/// (`pool=FAMILY:ACCOUNT:project=PROJECT`) name the pools a project is homed on, so the reading's `pools.rooms` rows
/// whose name is one of them are the lead's own. Each row is the room as `room_json` wrote it (name, left_pct,
/// capacity_pct, reset_h, reset_walk), so the walk's stranded points are read here, never recomputed.
pub fn homed_pools<'a>(reading: &'a Value, homed: &BTreeMap<String, String>, project: Option<&str>) -> Vec<(&'a str, &'a Value)> {
    let Some(project) = project.filter(|p| !p.is_empty()) else { return Vec::new() };
    let rows = reading["pools"]["rooms"].as_array().map(Vec::as_slice).unwrap_or_default();
    rows.iter().filter_map(|r| {
        let name = r["name"].as_str()?;
        (homed.get(name).is_some_and(|p| p == project)).then_some((name, r))
    }).collect()
}

/// What one homed pool strands at its soonest refill, the same figure the mode line prints (`ends: ... waste:`): the
/// walk's `strand_pct` of each account times its size, at the soonest dated refill: (points, at, whose refill). None when
/// the walk dated no refill or carries no stranded points.
pub fn refill_waste(room: &Value) -> Option<(f64, f64, String)> {
    let walk = room.get("reset_walk")?;
    walk["accounts"].as_array()?.iter()
        .filter_map(|a| {
            let at = a["reset_at"].as_f64().filter(|n| n.is_finite())?;
            let strand = a["strand_pct"].as_f64().filter(|n| n.is_finite())?;
            let size = a["size"].as_f64().filter(|n| n.is_finite() && *n > 0.0).unwrap_or(1.0);
            Some((at, strand * size, a["label"].as_str()?.to_owned()))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .filter(|(_, pct, _)| pct.is_finite() && *pct > 0.0)
        .map(|(at, pct, who)| (pct, at, who))
}

/// The lanes a pool's stranded room pays for over the hours left to spend it, at one lane's measured rate: the mode's own
/// arithmetic (`Mode::refill_waste`), read from a pool row instead of a judged mode: points / hours left / %/h per lane,
/// rounded up, at least one. None when the refill has passed, the room has no capacity, or no rate is measured.
pub fn waste_lanes(points: f64, at: f64, now: f64, capacity_pct: Option<f64>, rate_pct_h: Option<f64>) -> Option<i64> {
    if !points.is_finite() || !at.is_finite() || !now.is_finite() { return None; }
    let to_refill = (at - now) / 3600.0;
    let cap = capacity_pct.filter(|c| c.is_finite() && *c > 0.0)?;
    let rate = rate_pct_h.filter(|r| r.is_finite() && *r > 0.0)?;
    if to_refill <= 0.0 || points <= 0.0 || points > cap { return None; }
    Some((points / to_refill / rate).ceil().max(1.0) as i64)
}

/// The same line for the hosted fact, which carries the wall text instead of the underlying pools. `px` is the seat's
/// waiting-ceiling factor (ceilings::parked_x), the same factor rules/subagent_cap.ts `over` judges by; None
/// where the seat's family did not read, so no place count is said and the line stays as it was.
pub(crate) fn line_with_wall(reading: &Value, wall: Option<&str>, px: Option<f64>) -> String {
    let r = &reading["running"];
    let limit = match (&reading["limit_why"], reading["limit"].as_i64()) {
        (Value::String(why), _) => format!(", limit UNKNOWN ({why})"),
        (_, None) => ", no limit".to_owned(),
        (_, Some(n)) => match reading["limit_bound"].as_str() {
            Some(bound) => format!(", limit {n} ({bound})"),
            None => format!(", limit {n}"),
        },
    };
    let head = match r["count"].as_i64() {
        None => format!("fleet capacity: running UNKNOWN ({}){limit}", r["why"].as_str().unwrap_or("None")),
        Some(n) => {
            let waiting = r["waiting"].as_i64().unwrap_or_default();
            let places = px.and_then(|px| reading["limit"].as_i64().map(|cap| crate::ceilings::places_taken(Some(cap), n, r["waiting"].as_i64(), px)));
            let split = if waiting > 0 {
                format!(" ({} burning, {waiting} waiting on their own background work)", n - waiting)
            } else {
                String::new()
            };
            match places {
                Some(taken) if taken != n => {
                    let cap = reading["limit"].as_i64().unwrap_or(n);
                    let left = (cap - taken).max(0);
                    format!("fleet capacity: {taken} of {cap} places taken{split}{limit}; {left} left; this spawn takes the {}", taken + 1)
                }
                _ => format!("fleet capacity: {n} running{split}{limit}; this spawn makes {}", n + 1),
            }
        }
    };
    let wall = wall.map_or_else(String::new, |w| format!("; {w}"));
    let mode = reading["mode"].as_str().map_or_else(String::new, |m| format!("; burn mode {m}"));
    format!("{head}{wall}{mode}.")
}

pub(crate) fn chat_dir(bound: Option<&Path>, state_root: &Path) -> PathBuf {
    bound.map_or_else(|| state_root.join("chat"), Path::to_path_buf)
}

/// The bound one read of the chat roster is held to (`planner.roster_max_bytes`).
pub(crate) fn roster_max(s: &Settings) -> u64 {
    s.number("planner.roster_max_bytes").unwrap_or_default() as u64
}

pub fn roster_rows(chat_dir: &Path, max_bytes: u64) -> Result<Map<String, Value>, String> {
    let path = chat_dir.join(".roster.json");
    let said = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let real = match std::fs::canonicalize(&path) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(said(&e)),
    };
    // Stat-keyed: an unchanged roster's repeat reads move 0 bytes (gate-2 fleetd-body read rate); the
    // parse and row validation still run every call, so a same-size rewrite is never served stale.
    let bytes = fleetd_infra::filecache::read_bounded(&real, max_bytes).map_err(|e| said(&e))?;
    let Value::Object(rows) = fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| said(&e))? else {
        return Err(said(&"not an object of seat rows"));
    };
    let row_ok = |row: &Value| {
        row.as_object().is_some_and(|r| {
            r.get("session").is_none_or(|s| s.is_null() || s.is_string())
                && r.get("sessions").is_none_or(|h| h.is_null() || h.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
        })
    };
    match rows.iter().find(|(_, row)| !row_ok(row)) {
        Some((seat, _)) => Err(said(&format!("seat {seat}'s row is not a roster row"))),
        None => Ok(rows),
    }
}

/// The seat-independent half of `read` computed once per look (`pools`, `seats_room`, `hub`).
pub fn shared_read(inputs: &Inputs, room: &Room, now: f64) -> Value {
    let Ok(s) = &inputs.settings else {
        return json!({"pools": {"rooms": null, "why": "settings unread"}, "seats_room": {"count": null, "state": "UNKNOWN"}, "hub": {}});
    };
    shared_half(&room.fresh(s, now), inputs, room, s)
}

/// The seat-independent half (`pools`, `seats_room`, `hub`) over `fresh` memos.
fn shared_half(fresh: &Result<Vec<&Memo>, (&'static str, String)>, inputs: &Inputs, room: &Room, s: &Settings) -> Value {
    let roster = fresh.is_ok().then(|| spend_roster(inputs, room, s)).flatten();
    // Each seat's liveness is duty 2's verdict word, asked once per look over every fresh memo's seat (the rows, and the
    // spawn guard that reads them). A look with no bound verdicts reader says why in each row, never "dead".
    let verdicts: BTreeMap<String, Result<String, String>> = fresh.as_ref().map(|m| {
        let names: Vec<String> = m.iter().map(|m| m.name.clone()).collect();
        inputs.verdicts.as_ref().map_or_else(BTreeMap::new, |ask| ask(&names))
    }).unwrap_or_default();
    let seats: Vec<Value> = fresh.as_ref().map_or_else(|_| vec![], |m| m.iter().map(|m| {
        let mut row = seat_row(m, s, &verdicts);
        // What its record says it is, for what that role does (seats.role_traits).
        row["role"] = inputs.register.as_ref().ok().and_then(|r| r.get(&m.name)).and_then(|x| x.record.as_ref())
            .map_or(Value::Null, |r| r["role"].clone());
        row
    }).collect());
    let roster_json: Option<Vec<Value>> = roster.as_ref().map(|r| r.iter().map(|x| {
        json!({"name": x.name, "family": x.family, "project": x.project, "parked": x.parked,
               "down": x.down, "gone": x.gone, "antigravity_group": x.antigravity_group, "account": x.account})
    }).collect());
    let seats_room = match &fresh {
        Ok(m) => json!({"count": m.iter().filter(|m| m.free.is_some_and(|f| f > 0)).count(), "why": null, "state": "ok",
                        "seats": seats, "roster": roster_json}),
        Err((state, why)) => json!({"count": null, "why": why, "state": state}),
    };
    let pools = match &room.pools {
        Ok(p) => json!({"rooms": p.iter().map(room_json).collect::<Vec<_>>(), "why": null}),
        Err(why) => json!({"rooms": null, "why": why}),
    };
    json!({"pools": pools, "seats_room": seats_room, "hub": {}})
}

pub use fleetd_tasks::resident::idleseat::SeatHeadroom;

/// seat with no room". The two are different claims and only one of them is evidence.
/// The idle-seat wake's headroom (duty 8's `Headroom`): each seat's free lanes, running helpers and effective cap off
/// the shared read, 0 for a seat whose API-credit key is gated (crate::apicredit), and any expiring API credit unlocked
/// for end-of-cycle drain (`drain_usd`).
pub fn headroom(inputs: &Inputs, room: &Room, now: f64) -> Result<std::collections::BTreeMap<String, SeatHeadroom>, String> {
    let mut out = seat_headroom(&shared_read(inputs, room, now))?;
    credit_headroom(&mut out, &inputs.credit, &inputs.register);
    Ok(out)
}

// A seat-specific key wins even if the family cannot be read. Otherwise a family read error
// can hide a fallback binding: neither headroom reader may advertise those lanes to a wake.
fn credit_headroom(out: &mut BTreeMap<String, SeatHeadroom>, credit: &crate::apicredit::Credit,
                   register: &Result<BTreeMap<String, crate::capacity::Seat>, String>) {
    let has_fallback = !credit.fallbacks.is_empty() || !credit.broken.is_empty();
    for (seat, entry) in out {
        let family = register.as_ref().and_then(|r| r.get(seat).map(|s| s.family.as_deref()).transpose());
        let unknown = family.is_err() && has_fallback && !credit.accounts.contains_key(seat);
        let family = family.unwrap_or(None);
        if unknown || credit.gate(seat, family).is_some() {
            entry.free_lanes = Some(0);
            entry.cap = Some(0);
            entry.drain_usd = None;
        } else {
            entry.drain_usd = credit.drain_usd(seat, family);
        }
    }
}

/// Fast path for `timer:kernel:tick:idle-seat`'s headroom closure: reads only `settings.json`, the fresh slots memos
/// (extracted through [`seat_headroom`]), and (only when `capacity.api_credit_budgets` is configured)
/// `Inputs::load` for credit gating and end-of-cycle drain detection — skipping pool, register, vendor, orca, agy,
/// modes-ledger, and token-cost reads when no API-credit budget is configured.
pub fn headroom_at(root: &Path, now: f64) -> Result<std::collections::BTreeMap<String, SeatHeadroom>, String> {
    fresh_headroom(root, now).map(|(_, out)| out)
}

/// THE FREE-LANES READER: the fresh slots memos (each seat's running helpers by the spawn door's own count, written by crate::seatlive) and each seat's headroom over them, API-credit gated, as [`headroom_at`] answers it.
pub fn fresh_headroom(root: &Path, now: f64) -> Result<(Vec<Memo>, std::collections::BTreeMap<String, SeatHeadroom>), String> {
    fleetd_bones::clock::note_spent("headroom", || fresh_headroom_read(root, now))
}

fn fresh_headroom_read(root: &Path, now: f64) -> Result<(Vec<Memo>, std::collections::BTreeMap<String, SeatHeadroom>), String> {
    let Ok(s) = Settings::load(root) else {
        return Err("the seats' room did not read".to_owned());
    };
    let all = memos(&s.path(root, "planner.slots_dir"), &s).map_err(|(_, why)| why)?;
    if all.is_empty() {
        return Err("no resident slots memo".to_owned());
    }
    let window = s.number("stopguard.slots_memo_s").unwrap_or_default();
    let mut fresh: Vec<&Memo> = all.iter().filter(|m| (0.0..window).contains(&(now - m.at))).collect();
    fresh.sort_by(|a, b| a.name.cmp(&b.name));
    if fresh.is_empty() {
        return Err("resident slots memos stale".to_owned());
    }
    let seats: Vec<Value> = fresh.iter().map(|m| seat_row(m, &s, &BTreeMap::new())).collect();
    let doc = json!({"seats_room": {"state": "ok", "seats": seats}});
    let mut out = seat_headroom(&doc)?;
    let credit = crate::apicredit::Credit::load(root, &s, now);
    if !credit.is_empty() {
        let mut register = crate::capacity::read_register_with_front(root, &s);
        if let Ok(ref mut seats) = register {
            crate::capacity::check_recorded_families(seats, &s);
        }
        credit_headroom(&mut out, &credit, &register);
    }
    Ok((fresh.into_iter().cloned().collect(), out))
}

/// The api-credit gate of each of `seats` that a `fallback_of=` key names (`apicredit::Credit::fallback_gate`), each seat's
/// family read from the register as [`headroom_at`] reads it, for the seat park that rests a fallback seat while its key is
/// held and ends that rest when it opens (fleetd-seats reservepark.rs, THE FALLBACK). A seat no fallback key names is
/// absent; a seat whose family does not read is `Unread`, since its key is then unknown. Err: the settings or the register
/// did not read, so no binding is known. No budget word naming `fallback_of` reads nothing more.
pub fn fallback_gates(root: &Path, seats: &[String], now: f64) -> Result<BTreeMap<String, fleetd_seats::reservepark::Gate>, String> {
    use fleetd_seats::reservepark::Gate;
    let s = Settings::load(root).map_err(|e| format!("the settings did not read ({e})"))?;
    if !s.words(crate::apicredit::BUDGETS_KEY).iter().any(|w| w.contains("fallback_of")) {
        return Ok(BTreeMap::new());
    }
    let credit = crate::apicredit::Credit::load(root, &s, now);
    let mut register = crate::capacity::read_register_with_front(root, &s).map_err(|e| format!("the seat register did not read ({e})"))?;
    crate::capacity::check_recorded_families(&mut register, &s);
    let mut out = BTreeMap::new();
    for seat in seats {
        let family = match register.get(seat).map(|r| r.family.as_deref()) {
            Some(Err(why)) => {
                if credit.fallback_gate(seat, None).is_none() {
                    out.insert(seat.clone(), Gate::Unread(format!("its family does not read ({why}), so its api-credit key is unknown")));
                    continue;
                }
                None
            }
            Some(Ok(f)) => Some(f),
            None => None,
        };
        match credit.fallback_gate(seat, family) {
            Some(Some(why)) => {
                out.insert(seat.clone(), Gate::Held(why));
            }
            Some(None) => {
                out.insert(seat.clone(), Gate::Open);
            }
            None => {}
        }
    }
    Ok(out)
}

pub fn seat_headroom(doc: &Value) -> Result<std::collections::BTreeMap<String, SeatHeadroom>, String> {
    let room = &doc["seats_room"];
    if room["state"] != json!("ok") {
        return Err(room["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("the seats' room did not read").to_owned());
    }
    let int = |v: &Value| v.as_i64().filter(|_| v.is_i64() || v.is_u64());
    let mut out = std::collections::BTreeMap::new();
    for seat in room["seats"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let Some(name) = seat["name"].as_str().filter(|n| !n.is_empty()) else { continue };
        out.insert(
            name.to_owned(),
            SeatHeadroom {
                free_lanes: if seat["finishing"] == true { Some(0) } else { int(&seat["room"]) },
                // The places taken, as the spawn door counts them: a helper that only waits for a machine takes none.
                running: match (int(&seat["running"]), int(&seat["parked"]), int(&seat["cap"]), int(&seat["room"])) {
                    (Some(alive), Some(waiting), Some(cap), Some(free)) if waiting > 0 => Some((alive - waiting).max(cap - free).max(0)),
                    (alive, ..) => alive,
                },
                cap: int(&seat["cap"]),
                drain_usd: None,
            },
        );
    }
    Ok(out)
}

#[cfg(test)]
mod v1_tests {
    use super::*;

    #[test]
    fn a_seat_row_carries_its_verdict_as_true_false_or_null_with_a_reason() {
        let memo = Memo { name: "s1".into(), family: Some("anthropic".into()), project: Some("p".into()), free: Some(2),
                          running: Some(0), waiting: None, helpers: 0, cap: Value::Null, at: 5.0, session_id: None, transcript_path: None };
        let s = Settings::empty();
        let mut answers = BTreeMap::new();
        answers.insert("s1".to_owned(), Ok("Listening".to_owned()));
        let live = seat_row(&memo, &s, &answers);
        assert_eq!((live["live"].clone(), live["live_why"].clone()), (json!(true), Value::Null), "{live}");
        // Every word that cannot take work is false, each naming itself.
        for dead in ["Gone", "Crashed", "Asleep", "Saved only", "Retired", "Archived", "Unattended", "Parked", "Paused",
                     "Frozen", "Cut off", "Not listening", "Stuck"] {
            answers.insert("s1".to_owned(), Ok(dead.to_owned()));
            let row = seat_row(&memo, &s, &answers);
            assert_eq!(row["live"], json!(false), "{dead}: {row}");
            assert_eq!(row["live_why"], json!(format!("the seat reads {dead}")), "{dead}");
        }
        // An unread seat is null with its reason, never true and never false.
        for unread in [Ok("Unknown".to_owned()), Ok(String::new()), Err("the census did not read".to_owned())] {
            answers.insert("s1".to_owned(), unread);
            let row = seat_row(&memo, &s, &answers);
            assert_eq!(row["live"], Value::Null, "{row}");
            assert!(row["live_why"].as_str().is_some_and(|w| !w.is_empty()), "{row}");
        }
        // Never asked: null with the reason, not dead.
        let row = seat_row(&memo, &s, &BTreeMap::new());
        assert_eq!(row["live"], Value::Null);
        assert!(row["live_why"].as_str().unwrap().contains("not asked"), "{row}");
    }

    /// capacity.py: `doc.get("v") == SLOTS_MEMO_VERSION`, Python's equality, so a memo of version 1.0 or true reads.
    #[test]
    fn a_memo_whose_version_is_a_float_one_reads() {
        let dir = std::env::temp_dir().join(format!("g5readingv1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut doc = serde_json::Map::new();
        doc.insert("planner.slots_memo_max_bytes".into(), json!(65536));
        let s = Settings::from_doc(doc);
        for v in [json!(1.0), json!(true)] {
            std::fs::write(dir.join(format!("{MEMO_PREFIX}s1.json")), json!({"v": v, "seat": "s1", "at": 5.0}).to_string()).unwrap();
            assert_eq!(memos(&dir, &s).map(|m| m.len()).ok(), Some(1), "v {v}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A memo's family is a word its writer read, and the stop-guard writes the literal UNKNOWN when it read none.
    /// UNKNOWN is no family: it must never become the family a seat is counted in, or the board opens an "UNKNOWN pool"
    /// for the seat.
    #[test]
    fn a_memo_whose_family_reads_unknown_names_no_family() {
        let dir = std::env::temp_dir().join(format!("g5readingfam-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut doc = serde_json::Map::new();
        doc.insert("planner.slots_memo_max_bytes".into(), json!(65536));
        let s = Settings::from_doc(doc);
        for (seat, family) in [("s1", "UNKNOWN"), ("s2", "claude")] {
            std::fs::write(dir.join(format!("{MEMO_PREFIX}{seat}.json")), json!({"v": 1, "seat": seat, "at": 5.0, "family": family}).to_string())
                .unwrap();
        }
        let read = memos(&dir, &s).expect("both memos read");
        let family = |seat: &str| read.iter().find(|m| m.name == seat).and_then(|m| m.family.clone());
        assert_eq!(family("s1"), None, "a memo's UNKNOWN family is no family");
        assert_eq!(family("s2").as_deref(), Some("claude"), "a named family is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headroom_at_matches_full_headroom_without_reading_unrelated_pool_or_register_files() {
        let dir = std::env::temp_dir().join(format!("g5headroom-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"stopguard.slots_memo_s": 300, "planner.slots_memo_max_bytes": 65536}).to_string(),
        )
        .unwrap();
        let now = 1_700_000_500.0;
        std::fs::write(
            state.join(format!("{MEMO_PREFIX}w1.json")),
            json!({"v": 1, "seat": "w1", "at": now - 10.0, "free": 2, "running": 1, "effective": 3}).to_string(),
        )
        .unwrap();
        std::fs::write(
            state.join(format!("{MEMO_PREFIX}w2.json")),
            json!({"v": 1, "seat": "w2", "at": now - 10.0, "free": 0, "running": 2, "effective": 2}).to_string(),
        )
        .unwrap();
        std::fs::write(
            state.join(format!("{MEMO_PREFIX}stale.json")),
            json!({"v": 1, "seat": "stale", "at": now - 900.0, "free": 1, "running": 0, "effective": 1}).to_string(),
        )
        .unwrap();

        let inputs = Inputs::load(&dir, now);
        let room = Room::load(&dir, &inputs.settings, now);
        let full = headroom(&inputs, &room, now).unwrap();
        let fast = headroom_at(&dir, now).unwrap();
        assert_eq!(fast, full);
        assert_eq!(
            fast.get("w1"),
            Some(&SeatHeadroom { free_lanes: Some(2), running: Some(1), cap: Some(3), drain_usd: None })
        );
        assert_eq!(
            fast.get("w2"),
            Some(&SeatHeadroom { free_lanes: Some(0), running: Some(2), cap: Some(2), drain_usd: None })
        );
        assert!(!fast.contains_key("stale"));
        // Three alive of a limit of 3 and two of them only wait: one place is taken, as the door counts, so the seat is under it.
        let memo = |alive: i64, waiting: i64, free: i64| std::fs::write(state.join(format!("{MEMO_PREFIX}w1.json")),
            json!({"v": 1, "seat": "w1", "at": now - 10.0, "free": free, "running": alive, "waiting": waiting, "effective": 3}).to_string()).unwrap();
        memo(3, 2, 2);
        assert_eq!(headroom_at(&dir, now).unwrap()["w1"].under_cap(), Some((1, 3)), "a helper that only waits takes no place");
        // Half of them and three at the least wait: it is to finish first, so nothing offers it another piece of work.
        memo(5, 4, 1);
        assert_eq!(headroom_at(&dir, now).unwrap()["w1"].free_lanes, Some(0), "it finishes first");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn wall_ignores_spent_detail_sibling_when_primary_pool_has_headroom() {
        // Exact live native-capacity-*.json shape for demo-gemini (acct2 active at 98%, stale detail acct1 at 0%).
        let live_neon = json!({
            "seat": "demo-gemini",
            "running": {"count": 2, "waiting": 0, "working": 2, "why": null},
            "limit": 10,
            "limit_why": null,
            "mode": null,
            "own": {
                "kind": "pools",
                "family": "antigravity",
                "rooms": [
                    {"name": "gemini models pool acct1", "family": "antigravity", "scope": "detail",
                     "left_pct": 0.0, "capacity_pct": 100.0, "quota_known": true, "pace_reset_h": null, "act": null},
                    {"name": "claude and gpt models pool", "family": "antigravity", "scope": "detail",
                     "left_pct": 100.0, "capacity_pct": 100.0, "quota_known": true, "pace_reset_h": null, "act": null},
                    {"name": "gemini models pool", "family": "antigravity", "scope": "shared",
                     "left_pct": 98.0, "capacity_pct": 100.0, "quota_known": true, "pace_reset_h": 3.5, "act": null},
                    {"name": "gemini models pool acct2", "family": "antigravity", "scope": "shared",
                     "left_pct": 98.0, "capacity_pct": 100.0, "quota_known": true, "pace_reset_h": 160.8, "act": null},
                ]
            }
        });
        assert_eq!(wall(&live_neon), None, "stale detail acct1 must not falsely wall demo-gemini");
        assert!(!line(&live_neon, None).contains("at its wall"), "{}", line(&live_neon, None));

        // Exact live codex shape: unselected detail free account at 0% beside shared codex pool at 108.67%.
        let live_codex = json!({
            "own": {
                "kind": "pools",
                "family": "codex",
                "rooms": [
                    {"name": "codex free d…@example.com", "family": "codex", "scope": "detail",
                     "left_pct": 0.0, "pace_reset_h": null, "act": null},
                    {"name": "codex pool", "family": "codex", "scope": "shared",
                     "left_pct": 108.67, "pace_reset_h": 4.3, "act": null},
                ]
            }
        });
        assert_eq!(wall(&live_codex), None, "detail free account must not wall shared codex pool");

        // Multi-account antigravity shared failover: one spent shared sibling beside healthy shared sibling -> no wall.
        let agy_failover = json!({
            "own": {
                "kind": "pools",
                "family": "antigravity",
                "rooms": [
                    {"name": "gemini models pool acct1", "family": "antigravity", "scope": "shared",
                     "left_pct": 0.0, "pace_reset_h": 70.6, "act": null},
                    {"name": "gemini models pool acct2", "family": "antigravity", "scope": "shared",
                     "left_pct": 98.0, "pace_reset_h": 160.8, "act": null},
                ]
            }
        });
        assert_eq!(wall(&agy_failover), None, "healthy failover account in antigravity pool prevents false wall");

        // Fail-closed: when ALL shared antigravity accounts are spent -> wall MUST fire.
        let agy_all_spent = json!({
            "own": {
                "kind": "pools",
                "family": "antigravity",
                "rooms": [
                    {"name": "gemini models pool acct1", "family": "antigravity", "scope": "shared",
                     "left_pct": 0.0, "pace_reset_h": 70.6, "act": null},
                    {"name": "gemini models pool acct2", "family": "antigravity", "scope": "shared",
                     "left_pct": 0.0, "pace_reset_h": 160.8, "act": null},
                ]
            }
        });
        let all_spent_msg = wall(&agy_all_spent).expect("all antigravity accounts spent must wall");
        assert!(all_spent_msg.contains("gemini models pool acct1 spent"), "{all_spent_msg}");
        assert!(all_spent_msg.contains("gemini models pool acct2 spent"), "{all_spent_msg}");

        // Fail-closed: when the seat's ONLY bound room is a spent detail room -> wall MUST fire.
        let bound_detail_spent = json!({
            "own": {
                "kind": "pools",
                "family": "antigravity",
                "rooms": [
                    {"name": "gemini models pool acct1", "family": "antigravity", "scope": "detail",
                     "left_pct": 0.0, "pace_reset_h": 70.6, "act": null},
                ]
            }
        });
        let bound_msg = wall(&bound_detail_spent).expect("seat bound to spent detail account must wall");
        assert!(bound_msg.contains("gemini models pool acct1 spent"), "{bound_msg}");
    }

    #[test]
    fn own_pools_live_agy_orca_acct2_and_bound_spent_fail_closed() {
        let dir = std::env::temp_dir().join(format!("g5agy-wall-reading-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        let seats_dir = dir.join("seats");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&seats_dir).unwrap();
        let now = 1_797_743_200.0;

        std::fs::write(
            dir.join("settings.json"),
            json!({
                "capacity.provider_families": ["gemini-agy=antigravity"],
                "capacity.pool_accounts": [
                    "gemini models pool=acct1",
                    "claude and gpt models pool=acct1"
                ],
                "autoswitch.agy_accounts": [
                    "acct1=",
                    "acct2=HOME=/tmp/agy-acct2"
                ]
            })
            .to_string(),
        )
        .unwrap();

        std::fs::write(
            state.join("even-pace.json"),
            json!({
                "v": 5, "ts": now - 30.0, "fresh_until": now + 3600.0, "valid_until": now + 3600.0,
                "config": "0000000000000000000000000000000000000000000000000000000000000000",
                "policy": {"account_classes": ["max"], "v": 1, "wall_min_hours": 4},
                "families": {},
                "pools": [
                    {"name": "gemini models pool acct1", "family": "antigravity", "scope": "detail",
                     "pool_id": "m-acct1", "quota_group": "gemini models", "account": "acct1",
                     "state": "UNKNOWN", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 0.0, "capacity_pct": 100.0, "ts": now - 30.0, "why": null},
                    {"name": "claude and gpt models pool", "family": "antigravity", "scope": "detail",
                     "pool_id": "m-cg", "quota_group": "claude and gpt models", "account": null,
                     "state": "UNKNOWN", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 100.0, "capacity_pct": 100.0, "ts": now - 30.0, "why": null},
                    {"name": "gemini models pool", "family": "antigravity", "scope": "shared",
                     "pool_id": "gemini models pool", "quota_group": "gemini models", "account": null,
                     "state": "AHEAD", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 98.0, "capacity_pct": 100.0, "next_reset_at": now + 160.0 * 3600.0,
                     "ts": now - 30.0, "why": null},
                    {"name": "codex free d…@example.com", "family": "codex", "scope": "detail",
                     "pool_id": "m-cfree", "state": "UNKNOWN", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 0.0, "capacity_pct": 100.0, "ts": now - 30.0, "why": null},
                    {"name": "codex pool", "family": "codex", "scope": "shared",
                     "pool_id": "codex pool", "state": "AHEAD", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 108.67, "capacity_pct": 118.63, "next_reset_at": now + 160.0 * 3600.0,
                     "ts": now - 30.0, "why": null},
                    {"name": "team-a-claude", "family": "anthropic", "scope": "detail",
                     "homed": true, "project": "proj-a", "pool_id": "team-a-claude",
                     "state": "SPENT", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 0.0, "capacity_pct": 100.0, "next_reset_at": now + 2.0 * 3600.0,
                     "ts": now - 30.0, "why": null},
                    {"name": "claude max pool", "family": "anthropic", "scope": "shared",
                     "pool_id": "claude max pool", "state": "AHEAD", "quota_known": true, "takeability_known": true,
                     "remaining_pct": 40.0, "capacity_pct": 400.0, "next_reset_at": now + 24.0 * 3600.0,
                     "ts": now - 30.0, "why": null},
                ]
            })
            .to_string(),
        )
        .unwrap();

        std::fs::write(
            state.join("agy-usage.json"),
            json!({
                "v": 1,
                "at": now - 20.0,
                "bucket": "gemini-weekly",
                "source": "orca",
                "active_account_id": "96be303c-d499-4cb2-8781-aef604628126",
                "accounts": [
                    {"account_id": "1afee242-dc6b-40f4-9e82-6b2d0a595975", "ambient": false,
                     "group": "Gemini Models", "name": "acct1", "read_at": now - 20.0,
                     "remaining": 0.0, "resets_at": now + 70.0 * 3600.0, "why": null},
                    {"account_id": "96be303c-d499-4cb2-8781-aef604628126", "ambient": true,
                     "group": "Gemini Models", "name": "acct2", "read_at": now - 20.0,
                     "remaining": 0.98, "resets_at": now + 160.0 * 3600.0, "why": null},
                ],
                "history": {}
            })
            .to_string(),
        )
        .unwrap();

        for (seat, rec) in [
            ("demo-gemini", json!({"seat": "demo-gemini", "family": "gemini-agy", "project": "proj-main",
                                  "agent_cmd": "/usr/local/bin/agy --model gemini-4-neon-high"})),
            ("demo-gemini-unbound", json!({"seat": "demo-gemini-unbound", "family": "gemini-agy", "project": "proj-main"})),
            ("demo-codex", json!({"seat": "demo-codex", "family": "codex", "project": "proj-main"})),
            ("proj-a-claude", json!({"seat": "proj-a-claude", "family": "anthropic", "project": "proj-a"})),
            ("fleet-demowb-claude", json!({"seat": "fleet-demowb-claude", "family": "anthropic", "project": "proj-main"})),
        ] {
            std::fs::write(seats_dir.join(format!("{seat}.json")), rec.to_string()).unwrap();
        }

        let inputs = Inputs::load(&dir, now);
        let room = Room::load(&dir, &inputs.settings, now);
        let census = json!({"live": 1, "why": null, "parts": {"working": 1, "waiting": 0}});

        // 0. Live Orca ambient acct2 claims the pane-host pool (`gemini models pool`) even under stale
        // `capacity.pool_accounts: ["gemini models pool=acct1"]`, while non-ambient acct1 replaces its
        // detail sibling in place — exactly 2 `gemini models` rooms total, never 3.
        let gm_pools: Vec<&Pool> = room.pools.as_deref().unwrap_or_default().iter()
            .filter(|p| p.room.get("quota_group").and_then(Value::as_str) == Some("gemini models"))
            .collect();
        assert_eq!(gm_pools.len(), 2, "must emit exactly 2 gemini models pools, never 3: {gm_pools:?}");

        // 1. Live demo-gemini on ambient Orca acct2 (98% left): no false wall, bound to acct2 on the pane-host pool!
        let r_neon = read(&inputs, &room, &dir, "demo-gemini", &census, now);
        assert_eq!(wall(&r_neon), None, "demo-gemini on acct2 must not be walled: {r_neon}");
        let neon_rooms = r_neon["own"]["rooms"].as_array().unwrap();
        assert_eq!(neon_rooms.len(), 1, "demo-gemini should bind its live acct2 pool: {neon_rooms:?}");
        assert_eq!(neon_rooms[0]["name"], "gemini models pool");
        assert_eq!(neon_rooms[0]["left_pct"], 98.0);

        // 2. Unbound antigravity seat (no agent_cmd): excludes detail rooms, no false wall beside healthy acct2!
        let r_unbound = read(&inputs, &room, &dir, "demo-gemini-unbound", &census, now);
        assert_eq!(wall(&r_unbound), None, "unbound agy seat must not be walled while acct2 holds 98%: {r_unbound}");
        let unbound_rooms = r_unbound["own"]["rooms"].as_array().unwrap();
        let unbound_names: Vec<&str> = unbound_rooms.iter().filter_map(|r| r["name"].as_str()).collect();
        assert!(!unbound_rooms.iter().any(|r| r["scope"] == "detail"), "detail room leaked: {unbound_rooms:?}");
        assert!(!unbound_names.contains(&"claude and gpt models pool"), "detail group leaked: {unbound_names:?}");

        // 3. Codex seat: excludes detail free account, no false wall!
        let r_codex = read(&inputs, &room, &dir, "demo-codex", &census, now);
        assert_eq!(wall(&r_codex), None, "codex seat must not be walled by detail free acct: {r_codex}");
        let codex_names: Vec<&str> = r_codex["own"]["rooms"].as_array().unwrap()
            .iter().filter_map(|r| r["name"].as_str()).collect();
        assert_eq!(codex_names, vec!["codex pool"]);

        // 4. Homed Claude seat whose homed team pool IS spent: fail-closed wall!
        let r_pa = read(&inputs, &room, &dir, "proj-a-claude", &census, now);
        let pa_wall = wall(&r_pa).expect("homed seat on spent team pool must report wall");
        assert!(pa_wall.contains("team-a-claude spent"), "{pa_wall}");

        // 5. Non-homed Claude seat: gets claude max pool only, NOT team-a-claude!
        let r_cl = read(&inputs, &room, &dir, "fleet-demowb-claude", &census, now);
        assert_eq!(wall(&r_cl), None, "non-homed claude seat must not be walled by foreign homed pool: {r_cl}");
        let cl_names: Vec<&str> = r_cl["own"]["rooms"].as_array().unwrap()
            .iter().filter_map(|r| r["name"].as_str()).collect();
        assert_eq!(cl_names, vec!["claude max pool"]);

        // 6. Bound Antigravity seat pinned to spent acct1 (explicit HOME=) MUST still fail-closed!
        let dir2 = std::env::temp_dir().join(format!("g5agy-wall-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(dir2.join(".state")).unwrap();
        std::fs::create_dir_all(dir2.join("seats")).unwrap();
        std::fs::write(
            dir2.join("settings.json"),
            json!({
                "capacity.provider_families": ["gemini-agy=antigravity"],
                "capacity.pool_accounts": [
                    "gemini models pool acct1=acct1",
                    "gemini models pool acct2=acct2"
                ],
                "autoswitch.agy_accounts": [
                    "acct1=HOME=/tmp/agy-acct1",
                    "acct2="
                ]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir2.join(".state/agy-usage.json"),
            json!({
                "v": 1, "at": now - 20.0, "bucket": "gemini-weekly", "source": "orca",
                "active_account_id": "id-acct2",
                "accounts": [
                    {"account_id": "id-acct1", "ambient": false, "group": "Gemini Models",
                     "name": "acct1", "read_at": now - 20.0, "remaining": 0.0,
                     "resets_at": now + 70.0 * 3600.0, "why": null},
                    {"account_id": "id-acct2", "ambient": true, "group": "Gemini Models",
                     "name": "acct2", "read_at": now - 20.0, "remaining": 0.98,
                     "resets_at": now + 160.0 * 3600.0, "why": null},
                ],
                "history": {}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir2.join("seats/pinned-acct1.json"),
            json!({"seat": "pinned-acct1", "family": "gemini-agy", "project": "proj-main",
                   "agent_cmd": "env HOME=/tmp/agy-acct1 /usr/local/bin/agy --model gemini-4-neon-high"})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir2.join("seats/ambient-acct2.json"),
            json!({"seat": "ambient-acct2", "family": "gemini-agy", "project": "proj-main",
                   "agent_cmd": "/usr/local/bin/agy --model gemini-4-neon-high"})
                .to_string(),
        )
        .unwrap();
        let inputs2 = Inputs::load(&dir2, now);
        let room2 = Room::load(&dir2, &inputs2.settings, now);
        let r_pinned = read(&inputs2, &room2, &dir2, "pinned-acct1", &census, now);
        let pinned_wall = wall(&r_pinned).expect("seat explicitly bound to spent acct1 must fail-closed with wall");
        assert!(pinned_wall.contains("gemini models pool acct1 spent"), "{pinned_wall}");
        let r_amb2 = read(&inputs2, &room2, &dir2, "ambient-acct2", &census, now);
        assert_eq!(wall(&r_amb2), None, "seat running on healthy acct2 must not wall: {r_amb2}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn agy_seat_bound_pool_binds_unique_account_without_group_and_refuses_ambiguous_groups() {
        let mut doc = serde_json::Map::new();
        doc.insert("capacity.provider_families".into(), json!(["gemini-agy=antigravity"]));
        doc.insert("capacity.pool_accounts".into(), json!(["gemini models pool=acct1"]));
        let s = Settings::from_doc(doc);
        let now = 1_797_743_200.0;
        let mk = |name: &str, scope: &str, group: &str, acct: &str, left: f64| {
            crate::pools::from_room(
                &json!({"name": name, "family": "antigravity", "scope": scope, "quota_group": group,
                        "account": acct, "state": "READ", "left_pct": left, "capacity_pct": 100.0,
                        "takeability_known": true}),
                now,
            )
            .unwrap()
        };
        let p_acct1_detail = mk("gemini models pool acct1", "detail", "gemini models", "acct1", 0.0);
        let p_acct2 = mk("gemini models pool acct2", "shared", "gemini models", "acct2", 98.0);
        let p_cg_acct2 = mk("claude and gpt models pool acct2", "shared", "claude and gpt models", "acct2", 100.0);

        let seat_acct2 = RosterSeat {
            name: "demo-gemini".into(),
            family: Some("gemini-agy".into()),
            project: Some("proj-main".into()),
            antigravity_group: None,
            account: Some("acct2".into()),
            ..RosterSeat::default()
        };
        // Unique account match without antigravity_group binds cleanly.
        let acct_pair = [p_acct1_detail.clone(), p_acct2.clone()];
        let bound = modes::agy_seat_bound_pool(&seat_acct2, None, &acct_pair, &s).unwrap();
        assert_eq!(bound.name, "gemini models pool acct2");

        // Ambiguous across two shared quota groups for the same account stays UNKNOWN (never guesses group).
        let ambig = [p_acct2, p_cg_acct2];
        assert_eq!(
            modes::agy_seat_bound_pool(&seat_acct2, None, &ambig, &s).unwrap_err(),
            modes::AGY_UNBOUND_WHY
        );

        // Unique detail account match for acct1 still binds (fail-closed for pinned acct1).
        let seat_acct1 = RosterSeat { account: Some("acct1".into()), ..seat_acct2 };
        let only1 = [p_acct1_detail];
        let bound1 = modes::agy_seat_bound_pool(&seat_acct1, None, &only1, &s).unwrap();
        assert_eq!(bound1.name, "gemini models pool acct1");
    }

    #[test]
    fn per_lane_fallback_below_one_window_avg_uses_taken_not_parked_helpers() {
        let now = 1_800_000_000.0;
        let pool = crate::pools::from_room(
            &json!({
                "name": "codex-pool",
                "family": "codex",
                "scope": "shared",
                "left_pct": 60.0,
                "capacity_pct": 100.0,
                "burn_pct_h": 4.0,
                "burn_window": "2h",
                "reset_h": 20.0,
                "age_s": 10.0,
                "quota_known": true,
                "forecast": {"break_even": 3.0, "through": now + 20.0 * 3600.0, "known": true}
            }),
            now,
        )
        .unwrap();
        let make_room = |running: i64, waiting: i64, avg_taken: f64| {
            let memo = Memo {
                name: "seat-a".into(),
                family: Some("codex".into()),
                project: Some("fleet".into()),
                free: Some(3),
                running: Some(running),
                waiting: Some(waiting),
                helpers: 0,
                cap: json!(4),
                at: now - 10.0,
                session_id: None,
                transcript_path: None,
            };
            let mut samples: FamilyLaneSamples = BTreeMap::new();
            samples.insert(
                ("codex".into(), "fleet".into()),
                vec![(now - 7200.0, avg_taken), (now - 3600.0, avg_taken), (now, avg_taken)],
            );
            Room {
                pools: Ok(vec![pool.clone()]),
                memos: Ok(vec![memo]),
                prev: Ok(BTreeMap::new()),
                gone: BTreeSet::new(),
                unread: Vec::new(),
                offboarded: Vec::new(),
                unused_accounts: Vec::new(),
                agy_ambient_account: None,
                stated_seat_walls: BTreeMap::new(),
                wall_door_refusals: BTreeMap::new(),
                lane_samples: Arc::new(samples),
                seat_helpers: Arc::default(),
                root: PathBuf::new(),
            }
        };
        let make_inputs = |waiting_holds_lane: bool| {
            let mut doc = serde_json::Map::new();
            doc.insert("subagent_cap.waiting_holds_lane".into(), json!(waiting_holds_lane));
            let s = Settings::from_doc(doc);
            let mut inputs = Inputs::load(Path::new("/nonexistent-fleet-test-root"), now);
            inputs.settings = Ok(s);
            inputs
        };

        let inputs = make_inputs(false);
        // At wl.avg = 1.0, per_lane divides burn by 1.0 taken helper -> 4.0%/h/lane.
        let at_one = look_modes(&inputs, &make_room(4, 3, 1.0), now).unwrap();
        assert_eq!(at_one["codex"].per_lane, Some(4.0));
        // Just below 1.0 (wl.avg = 0.8), 1 working + 3 parked helpers must NOT divide burn by all 4 alive helpers.
        let below_one = look_modes(&inputs, &make_room(4, 3, 0.8), now).unwrap();
        assert_eq!(
            below_one["codex"].per_lane,
            Some(4.0),
            "fallback below wl.avg=1.0 must divide by 1 taken helper, not 4 alive (got {:?}, basis={})",
            below_one["codex"].per_lane,
            below_one["codex"].basis
        );
        // When all 4 alive helpers are parked (0 taken), fallback divides by 1 working main session -> 4.0%/h/lane.
        let all_parked = look_modes(&inputs, &make_room(4, 4, 0.8), now).unwrap();
        assert_eq!(
            all_parked["codex"].per_lane,
            Some(4.0),
            "all-parked seat must fall back to 1 working main session, not 4 parked (got {:?}, basis={})",
            all_parked["codex"].per_lane,
            all_parked["codex"].basis
        );
        // Rollback switch (waiting_holds_lane = true): all 4 alive helpers hold lanes -> 4.0 / 4 = 1.0%/h/lane.
        let holds = make_inputs(true);
        let rollback = look_modes(&holds, &make_room(4, 3, 0.8), now).unwrap();
        assert_eq!(rollback["codex"].per_lane, Some(1.0));
    }

    #[test]
    fn settled_planner_state_records_hit_cache() {
        let dir = std::env::temp_dir().join(format!("planner-state-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let pad = "p".repeat(16_384);
        let stated_p = state.join("usage-stated.jsonl");
        let vendor_p = state.join("vendor-usage.json");
        let longtail_p = state.join("longtail-usage.json");
        std::fs::write(&stated_p, format!("{}\n", json!({"family": "zai", "account": "a", "window": "5h", "used_pct": 10, "read_at": 1_700_000_000, "note": pad}))).unwrap();
        std::fs::write(&vendor_p, json!({"v": 1, "providers": {}, "pad": pad}).to_string()).unwrap();
        std::fs::write(&longtail_p, json!({"v": 1, "families": {}, "pad": pad}).to_string()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let s = Settings::empty();
        let _ = crate::stated::load_at(&stated_p);
        let _ = crate::vendorread::load(&dir, &s);
        let _ = crate::orcaread::load(&dir, &s);

        #[cfg(target_os = "linux")]
        {
            let rchar = || -> u64 {
                std::fs::read_to_string("/proc/thread-self/io")
                    .ok()
                    .and_then(|t| t.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                    .unwrap_or(0)
            };
            let before = rchar();
            for _ in 0..10 {
                assert_eq!(crate::stated::load_at(&stated_p).0.len(), 1);
                assert!(crate::vendorread::load(&dir, &s).unwrap().is_some());
                assert!(crate::orcaread::load(&dir, &s).is_some());
                    }
            let delta = rchar().saturating_sub(before);
            assert!(delta < 65_536, "10 settled planner reads must hit cache (read {delta} bytes)");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
