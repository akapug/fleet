
use crate::duty::SeatsDuty;
use crate::lifecycle::{episode, PARK_FIELD};
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The kernel job's id (`timer:kernel:source:wall-park`, ledger/duty5.jsonl).
pub const JOB: &str = "timer:kernel:source:wall-park";
const NAME: &str = "wall-park";
const EVENT: &str = "seat.wall_park";

pub type Members = Arc<dyn Fn() -> Result<BTreeMap<String, Map<String, Value>>, String> + Send + Sync>;

pub type Why = Arc<Mutex<Option<String>>>;

struct Records {
    source: SourceKind,
    held: BTreeMap<String, Value>,
    why: Why,
}

const CACHE_CAP: usize = 2048;
const RACY_WINDOW_S: f64 = 2.0;
const MAX_RECORD_BYTES: u64 = 16 << 20;

type FileStamp = (u64, u64, u64, u32, i128, i128);
type ParkEval = Result<Option<Value>, String>;

/// Opaque record source for [`mount_with`]: construct from a [`Members`] closure via `.into()`,
/// or from the live seat register via [`mount`].
pub struct Source(SourceKind);

enum SourceKind {
    Closure(Members),
    Register {
        register: crate::record::Register,
        cache: BTreeMap<String, (FileStamp, ParkEval)>,
    },
}

impl From<Members> for Source {
    fn from(members: Members) -> Self {
        Self(SourceKind::Closure(members))
    }
}

/// Evaluate `lifecycle::episode` over only the three keys it inspects (`wall_park`, `harness`, `seat`),
/// avoiding full seat-record clones for every seat in the register.
fn eval_park_map(record: &Map<String, Value>) -> ParkEval {
    let Some(held) = record.get(PARK_FIELD) else {
        return Ok(None);
    };
    let mut mini = Map::with_capacity(3);
    mini.insert(PARK_FIELD.to_owned(), held.clone());
    if let Some(h) = record.get("harness") {
        mini.insert("harness".to_owned(), h.clone());
    }
    if let Some(s) = record.get("seat") {
        mini.insert("seat".to_owned(), s.clone());
    }
    match episode(&Value::Object(mini)) {
        Ok(Some(_)) => Ok(Some(held.clone())),
        Ok(None) => Ok(None),
        Err(why) => Err(why),
    }
}

fn stat_settled(path: &std::path::Path, now: f64) -> Option<(FileStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now.is_finite() && now - changed >= RACY_WINDOW_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
}

fn read_seat_park(path: &std::path::Path, seat: &str) -> Result<ParkEval, String> {
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(path, MAX_RECORD_BYTES, false) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("seat membership vanished: {seat}"));
        }
        Err(e) => return Err(format!("{} unreadable ({e})", path.display())),
    };
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} unreadable ({e})", path.display()))?;
    let Value::Object(mut map) = parsed else {
        return Err(format!("{} is not a JSON object", path.display()));
    };
    map.insert("seat".to_owned(), seat.into());
    Ok(eval_park_map(&map))
}

fn poll_register(
    register: &crate::record::Register,
    cache: &mut BTreeMap<String, (FileStamp, ParkEval)>,
    fs_now: f64,
) -> Result<BTreeMap<String, ParkEval>, String> {
    let own = register.own_names().map_err(|e| e.to_string())?;
    let valid: Vec<String> = own
        .into_iter()
        .filter(|seat| crate::record::valid_name(seat))
        .collect();
    let valid_set: BTreeSet<&str> = valid.iter().map(String::as_str).collect();
    cache.retain(|seat, _| valid_set.contains(seat.as_str()));

    let mut out = BTreeMap::new();
    for seat in valid {
        let path = register.own_path(&seat);
        let before = stat_settled(&path, fs_now);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_eval)) = cache.get(&seat) {
                if *cached_stamp == stamp {
                    out.insert(seat, cached_eval.clone());
                    continue;
                }
            }
        }
        match read_seat_park(&path, &seat) {
            Ok(eval) => {
                if let Some((stamp, true)) = before {
                    if stat_settled(&path, fs_now).is_some_and(|(after, settled)| settled && after == stamp) {
                        while cache.len() >= CACHE_CAP && !cache.contains_key(&seat) {
                            let Some(first) = cache.keys().next().cloned() else { break };
                            cache.remove(&first);
                        }
                        cache.insert(seat.clone(), (stamp, eval.clone()));
                    } else {
                        cache.remove(&seat);
                    }
                } else {
                    cache.remove(&seat);
                }
                out.insert(seat, eval);
            }
            Err(err) => {
                cache.remove(&seat);
                return Err(err);
            }
        }
    }
    Ok(out)
}

impl Records {
    fn poll(&mut self) -> Result<BTreeMap<String, ParkEval>, String> {
        match &mut self.source {
            SourceKind::Closure(members) => {
                let got = members()?;
                Ok(got
                    .iter()
                    .map(|(seat, record)| (seat.clone(), eval_park_map(record)))
                    .collect())
            }
            SourceKind::Register { register, cache } => {
                let fs_now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
                poll_register(register, cache, fs_now)
            }
        }
    }
}

impl Body for Records {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let evaluated = match self.poll() {
            Ok(evaluated) => evaluated,
            Err(e) => {
                *self.why.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{NAME}: the seat register did not read: {e}"));
                return Outcome::Failed(format!("the seat register did not read: {e}"));
            }
        };
        let mut current: BTreeMap<String, Value> = BTreeMap::new();
        let mut errors = Vec::new();
        for (seat, result) in evaluated {
            match result {
                Ok(Some(held)) => {
                    current.insert(seat, held);
                }
                Ok(None) => {}
                Err(why) => {
                    errors.push(format!("{seat}: {why}"));
                    // UNKNOWN never erases a formerly owned deadline.
                    if let Some(old) = self.held.get(&seat) {
                        current.insert(seat, old.clone());
                    }
                }
            }
        }
        let mut moved = false;
        for seat in current.keys().chain(self.held.keys()).collect::<BTreeSet<_>>() {
            let held = current.get(seat.as_str());
            if held != self.held.get(seat.as_str()) {
                moved = true;
                ctx.emit(EVENT, seat, json!({"seat": seat, "wall_park": held.cloned().unwrap_or(Value::Null)}));
            }
        }
        self.held = current;
        let joined = errors.join("; ");
        *self.why.lock().unwrap_or_else(|e| e.into_inner()) = (!joined.is_empty()).then_some(joined);
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>) -> Result<Why, String> {
    let register = duty.register();
    let records_dir: PathBuf = register.records_dir().to_path_buf();
    mount_with(
        bones,
        Source(SourceKind::Register { register, cache: BTreeMap::new() }),
        records_dir,
    )
}

pub fn mount_with(bones: &Bones, source: impl Into<Source>, records_dir: PathBuf) -> Result<Why, String> {
    let why = Why::default();
    bones.mount(
        JOB,
        Mount {
            inputs: vec![Input::Dir(records_dir)],
            due_in: None,
            at_start: true,
            doc: "every seat record's wall_park episode, emitted as seat.wall_park when it changes".to_owned(),
            body: Box::new(Records {
                source: source.into().0,
                held: BTreeMap::new(),
                why: Arc::clone(&why),
            }),
        },
    )?;
    Ok(why)
}

#[cfg(test)]
mod wallparksrc_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .expect("/proc/thread-self/io")
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar")
    }

    #[test]
    fn poll_register_caches_settled_records_invalidates_on_change_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!(
            "g5-wallparksrc-cache-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let records = dir.join("seats");
        let global_seats = dir.join("global-seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::create_dir_all(&global_seats).unwrap();

        let pad = "x".repeat(16_000);
        let write_seat = |name: &str, extra: Value| {
            let mut obj = json!({"seat": name, "family": "alpha", "pad": pad})
                .as_object()
                .unwrap()
                .clone();
            if let Value::Object(m) = extra {
                obj.extend(m);
            }
            std::fs::write(records.join(format!("{name}.json")), Value::Object(obj).to_string()).unwrap();
        };
        write_seat("alpha", json!({}));
        write_seat("beta", json!({}));

        let register = crate::record::Register::new(records.clone(), global_seats);
        let mut cache = BTreeMap::new();
        let now = fleetd_infra::time::unix_now_ns().unwrap() as f64 * 1e-9;

        // Inside the 2s racy window: reads succeed without caching.
        let r0 = poll_register(&register, &mut cache, now + 0.5).unwrap();
        assert_eq!(r0.len(), 2);
        assert!(cache.is_empty(), "racy-window files must not be cached");

        // Once settled: first poll populates cache, repeated polls read 0 bytes from disk.
        let settled_now = now + 10.0;
        let r1 = poll_register(&register, &mut cache, settled_now).unwrap();
        assert_eq!(r1.len(), 2);
        assert_eq!(cache.len(), 2);

        let b0 = thread_rchar();
        for _ in 0..8 {
            let hit = poll_register(&register, &mut cache, settled_now).unwrap();
            assert_eq!(hit.len(), 2);
            assert!(hit["alpha"].as_ref().unwrap().is_none());
        }
        let delta = thread_rchar().saturating_sub(b0);
        assert!(
            delta < 4_000,
            "8 settled cache hits should avoid re-reading 32 KiB of seat records (got {delta} B)"
        );

        // Modifying alpha to carry an invalid wall_park immediately invalidates and surfaces Err(why).
        write_seat("alpha", json!({"wall_park": {"phase": "bogus"}}));
        let r2 = poll_register(&register, &mut cache, settled_now).unwrap();
        assert!(r2["alpha"].is_err(), "invalid wall_park must surface as Err(why)");

        // Corrupt JSON fails the entire poll closed (matching Register::members_map).
        std::fs::write(records.join("beta.json"), b"{not json").unwrap();
        let err = poll_register(&register, &mut cache, settled_now).unwrap_err();
        assert!(err.contains("unreadable"), "expected unreadable error, got {err}");
        assert!(!cache.contains_key("beta"), "failed seat must be evicted from cache");

        // Removing beta prunes it from the cache once repaired.
        std::fs::remove_file(records.join("beta.json")).unwrap();
        let r3 = poll_register(&register, &mut cache, settled_now).unwrap();
        assert_eq!(r3.len(), 1);
        assert!(!cache.contains_key("beta"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
