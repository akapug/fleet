//! The server: one listener, one thread per admitted connection, one hello and one request per connection, and the router that hands each op to the duty that answers it (fleetd_infra::duty, the seam every duty plugs into) or names the duty that owns it (docs/duty1-front.md).

use crate::auth::{Identities, Identity};
use crate::caller;
use crate::calls::{Attempts, Key, Run};
use crate::duty::{register, FrontDuty, Registry, Served, Unrouted};
use crate::heap::HeapCensus;
use crate::keys::{self, AdminKey};
use crate::listen;
use crate::meter::Meter;
use crate::pager::Pager;
use crate::phase::{own_release, Domain, Phase, Publisher};
use crate::recorder::{self, Offer, Recorder};
use crate::routes::{Kind, Route, Table};
use crate::settings::Settings;
use crate::watchdog::Watchdog;
use crate::wire::{self, FrameError, TooLarge};
use fleetd_console::listen::{lan_address, normalize_ip, validate_name, MdnsName, TAILNET_NAME_SUFFIX};
use fleetd_console::{
    start_console_http, start_console_tls_http, start_door_http, ChatPage, Console, ConsoleDoorBackend,
    ConsoleSettings, DecisionStore, FrontHealth, HttpServerHandle, ListenerKind, LiveSources, LocalOp,
    OwnerDoor, OwnerDoorSettings,
};
use fleetd_infra::accept::{AcceptLimits, Acceptor, AdmissionSlot, KeptThreads, Peer};
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::duty::{Call, Duty, Refusal, SETTLE, WORDS_OP};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::peer::{self, PeerCredentials};
use serde_json::{json, Map, Value};
use std::os::unix::fs::DirBuilderExt;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::os::unix::net::UnixStream;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A line about the settings or the console: standard error, and the terminal of a start by hand.
macro_rules! say {
    ($($words:tt)*) => { fleetd_infra::hand_start::say(&format!($($words)*)) };
}

/// The protocol version this front speaks (client/PROTOCOL.md: v1).
pub const PROTO: u64 = 1;
pub const SERVER: &str = "fleetd/0.1";
const HELLO_FIELDS: [&str; 6] = ["op", "proto", "client", "boot_id", "extensions", "requires"];
/// Protocol extensions this front admits in a hello's `requires`. None yet.
const EXTENSIONS: [&str; 0] = [];
const CHALLENGE_BYTES: usize = 16;

/// A refusal as the wire says it; for an op whose duty is not built, with that duty's number.
struct Refused(Refusal, Option<u8>);

impl From<Refusal> for Refused {
    fn from(refusal: Refusal) -> Refused {
        Refused(refusal, None)
    }
}

impl From<Unrouted> for Refused {
    fn from(unrouted: Unrouted) -> Refused {
        Refused(unrouted.refusal, unrouted.duty)
    }
}

impl Refused {
    fn answer(&self) -> Value {
        let mut out = json!({"ok": false, "error": self.0.reason});
        if let Some(detail) = &self.0.detail {
            out["detail"] = Value::from(detail.as_str());
        }
        if let Some(duty) = self.1 {
            out["duty"] = Value::from(duty);
        }
        out
    }
}

fn refuse<T>(reason: &'static str) -> Result<T, Refused> {
    Err(Refusal::new(reason).into())
}

#[derive(Default)]
struct CallNote {
    joined: bool,
    /// None until dispatch classifies a cli.run; earlier refusals still need recorder classification.
    cli_write: Option<bool>,
    verb: Option<String>,
    /// The ops.stats io row this call's reads land on when it is not the route's own (`cli.run:<verb>`).
    io_op: Option<String>,
    no_key: bool,
}

impl CallNote {
    fn route_words<'a>(&mut self, registry: &'a Registry, request: &Map<String, Value>) -> Result<&'a Served, Unrouted> {
        let (served, verb) = registry.route_words_with_verb(request)?;
        // Only ledger text: the recorder and attempts keep its first word, I/O the full canonical verb.
        // Unknown words stay off the record and their reads stay on the generic cli.run row.
        if let Some(verb) = verb {
            self.verb = verb.split_whitespace().next().map(str::to_owned);
            self.io_op = Some(format!("{WORDS_OP}:{verb}"));
        }
        Ok(served)
    }
}

fn is_export_check(request: &Map<String, Value>) -> bool {
    use fleetd_release::argv::{parse_release_argv, ParsedReleaseCommand};
    let Some(words) = fleetd_infra::duty::words(request) else { return false };
    let tail = match words.as_slice() {
        [verb, rest @ ..] if verb == "release" => rest,
        [fab, verb, rest @ ..] if fab == "fab" && verb == "release" => rest,
        _ => return false,
    };
    matches!(parse_release_argv(tail), Ok(ParsedReleaseCommand::ExportTree {
        check: true, dry_run: false, to: None, ..
    }))
}

/// How many threads of ended connections, and as many of ended bodies, wait a few seconds for the next one. Each call is
/// a connection and a body, some twelve a second, and a thread started for each counts as a process start of the hub.
const KEPT_THREADS: usize = 16;

/// A duty's body; it says whether its thread may take another.
type Body = Box<dyn FnOnce() -> bool + Send>;

/// A running front: what every connection reads.
pub struct Front {
    /// The threads of ended bodies, waiting for the next one.
    bodies: Arc<KeptThreads<Body>>,
    pub settings: Settings,
    pub state_root: PathBuf,
    pub socket: PathBuf,
    // The estate is fixed at startup, independent of what a request or caller claims.
    hook_home: Option<PathBuf>,
    routes: Table,
    registry: Arc<Registry>,
    identities: Arc<Identities>,
    domain: Domain,
    instance_id: String,
    release: Option<String>,
    acceptor: Arc<Acceptor>,
    phase: Publisher,
    attempts: Arc<Attempts>,
    pager: Arc<Pager>,
    meter: Arc<Meter>,
    recorder: Arc<OnceLock<Recorder>>,
    /// Bound once this front has the socket: until then the front it replaces holds the ports.
    web: OnceLock<WebServers>,
    /// The front's own caches and the latest whole heap census line (crate::heap).
    heap: Arc<HeapCensus>,
    /// The fleet global dir whose host override the heap census reads again as it changes (crate::heap::Schedule).
    global: PathBuf,
    refusal_notice: Arc<crate::refusal_notice::RefusalNotice>,
    /// Stop signal shared with `fleetd-warm` and `fleetd-heap-census` so stop wakes them immediately.
    bg_stop: Arc<(Mutex<bool>, Condvar)>,
    /// Join handles for `fleetd-warm` and `fleetd-heap-census`, joined on stop before `Front::stop_within()` returns.
    bg_threads: Mutex<[Option<std::thread::JoinHandle<()>>; 2]>,
    /// The service manager's watchdog, armed and kept alive from the accept loop's turns (crate::watchdog).
    watchdog: Arc<Watchdog>,
    /// Number of post-warmup `alloc::trim()` calls performed by THIS `Front`'s `until_warm` thread.
    warm_trims: std::sync::atomic::AtomicU64,
}

struct WebServers {
    console: Option<HttpServerHandle>,
    console_app: Option<Arc<Console>>,
    tailnet: Arc<Mutex<Option<HttpServerHandle>>>,
    // A handover must withdraw the opt-in mDNS name as well as release the LAN port.
    lan: Mutex<Option<(HttpServerHandle, Option<MdnsName>)>>,
    door: HttpServerHandle,
    door_state: Arc<OwnerDoor>,
    tls: Arc<Mutex<Option<HttpServerHandle>>>,
    /// Set before the ports are freed: whoever still waits for the tailnet address opens nothing the next front needs.
    closed: Arc<AtomicBool>,
    /// The line his phone calls in on; dropped, it ends a call that is up, and first of all while the console still answers it.
    calls: Mutex<Option<fleetd_console::http::CallLine>>,
}

/// The fleet settings fold (the shipped catalog under `<global>/settings.json`) as the seat crate reads it: every
/// seat fact bound by its own key, a key the fold does not resolve an error the fact it bounds carries.
pub(crate) struct FleetSettings {
    product: Option<fleetd_store::settings::products::Product>,
    state_root: PathBuf,
    global: PathBuf,
}

impl FleetSettings {
    pub(crate) fn new(global: &Path, state_root: &Path) -> Self {
        Self {
            product: fleetd_store::SettingsDuty::new(global).fold().get("fleet").cloned(),
            state_root: state_root.to_path_buf(),
            global: global.to_path_buf(),
        }
    }
}

impl fleetd_seats::host::Settings for FleetSettings {
    fn get(&self, key: &str) -> Result<Value, String> {
        let product = self.product.as_ref().ok_or("the fleet settings product is not bound")?;
        if let Some((value, _)) = product.lookup(key, None) {
            let v = fleetd_store::settings::val::to_serde(&value);
            if !(matches!(key, "seats.headless_state_root" | "seats.state_root")
                && v.as_str().is_some_and(|s| s.trim().is_empty()))
            {
                return Ok(v);
            }
        }
        if key == "seats.state_root" {
            return Ok(Value::String(self.state_root.display().to_string()));
        }
        Err(format!("{key} does not resolve in the fleet settings"))
    }

    fn get_authority(&self, key: &str) -> Result<Value, String> {
        let product = self.product.as_ref().ok_or("the fleet settings product is not bound")?;
        product.lookup_host_authority(key).map(|value| fleetd_store::settings::val::to_serde(&value))
    }

    fn typed_record(&self) -> Option<PathBuf> {
        Some(self.global.clone())
    }
}

fn read_settings_map(global: &Path) -> Result<Map<String, Value>, String> {
    let mut path = global.join(crate::settings::SETTINGS_FILE);
    let file = match open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let Some(home) = listen::home_from_global(global) else {
                return Ok(Map::new());
            };
            let fallback = home.join("_global").join(crate::settings::SETTINGS_FILE);
            if fallback == path {
                return Ok(Map::new());
            }
            path = fallback;
            match open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let mut buf = Vec::new();
    let max = ConsoleSettings::default().max_json_document_bytes;
    file.take((max as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.len() > max {
        return Err(format!("{}: exceeds {max} bytes", path.display()));
    }
    let doc: Value = serde_json::from_slice(&buf).map_err(|e| format!("{}: {e}", path.display()))?;
    doc.as_object()
        .cloned()
        .ok_or_else(|| format!("{}: expected JSON object", path.display()))
}

pub(crate) fn console_tasks(duty: Option<Arc<dyn Duty>>) -> fleetd_console::TaskRows {
    Arc::new(move || {
        duty.as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<fleetd_tasks::Tasks>())
            .ok_or_else(|| "duty 8 is not composed on this front".to_owned())?
            .open_rows()
    })
}

/// Duty 8's non-closed task rows, native and routed, for the console's `/plan` backing reader, shared
/// from the composition's ONE resident task fold so `fleetd-console` never re-streams the ~224 MiB `follow.jsonl` file.
pub(crate) fn console_follow_rows(duty: Option<Arc<dyn Duty>>) -> fleetd_console::TaskRows {
    Arc::new(move || {
        duty.as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<fleetd_tasks::Tasks>())
            .ok_or_else(|| "duty 8 is not composed on this front".to_owned())?
            .rows_where(|row| {
                let field = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
                // The pages word an abandoned row themselves, so it is handed on with the open ones.
                field("state") == "abandoned" || !fleetd_tasks::record::closed(row)
            })
    })
}

pub(crate) fn console_due_truth(duty: Option<Arc<dyn Duty>>) -> fleetd_console::TaskRows {
    Arc::new(move || {
        duty.as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<fleetd_tasks::Tasks>())
            .ok_or_else(|| "duty 8 is not composed on this front".to_owned())?
            .rows_where(|row| {
                row.get("due_truth").is_some()
                    || row.get("landed").and_then(|l| l.get("due_truth")).is_some()
            })
    })
}

/// Duty 8's rows under way and the last [`ENDED`] closed in the last day, for the console's picture of this Fleet: only they are
/// copied out. Each closed one says when and by whom under `closed`: the fold holds less of it, so that is read from its line.
pub(crate) fn console_tasks_lately(duty: Option<Arc<dyn Duty>>) -> fleetd_console::TaskRows {
    /// As many as the picture has places for lately.
    const ENDED: usize = 40;
    let ended_at = |row: &Value| row.as_object().and_then(fleetd_tasks::duetruth::closed_at);
    Arc::new(move || {
        let from = fleetd_infra::time::now_epoch() - 86_400.0;
        let tasks = duty.as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<fleetd_tasks::Tasks>())
            .ok_or_else(|| "duty 8 is not composed on this front".to_owned())?;
        let (mut ended, mut rows): (Vec<Value>, Vec<Value>) = tasks
            .rows_where(|row| fleetd_tasks::duetruth::closed_at(row).map_or_else(|| fleetd_tasks::record::state_word(row) == Some("active"), |at| at >= from))?
            .into_iter().partition(|row| ended_at(row).is_some());
        ended.sort_by(|a, b| ended_at(b).unwrap_or(0.0).total_cmp(&ended_at(a).unwrap_or(0.0)));
        ended.truncate(ENDED);
        let ids: Vec<String> = ended.iter().filter_map(|row| Some(row["id"].as_str()?.to_owned())).collect();
        // Without the lines the picture still says what ended, and names nobody.
        let whole = tasks.full_rows(&ids).unwrap_or_default();
        for row in &mut ended {
            let by = row["id"].as_str().and_then(|id| whole.get(id)).map_or(Value::Null, |line| line["closed"]["by"].clone());
            row["closed"] = json!({"at": ended_at(row), "by": by});
        }
        rows.append(&mut ended);
        Ok(rows)
    })
}

pub(crate) fn console_task_health(duty: Option<Arc<dyn Duty>>) -> fleetd_console::TaskHealth {
    Arc::new(move || {
        duty.as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<fleetd_tasks::Tasks>())
            .ok_or_else(|| "duty 8 is not composed on this front".to_owned())?
            .health_snapshot()
    })
}

/// Duty 1's `NotaryDuty` reader for the console's `/signing` seats section, sharing the resident's warm
/// `Checker`/`Window`/`Witnesses` caches instead of cold_filling a second reader.
pub(crate) fn console_signing_seats(duty: Option<Arc<dyn Duty>>) -> fleetd_console::SigningSeats {
    Arc::new(move || {
        match duty
            .as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<crate::notary::NotaryDuty>())
        {
            Some(notary) => notary.signing_seats_doc(),
            None => json!({"state": "no reader", "why": "notary duty is not composed on this front"}),
        }
    })
}

/// Duty 1's `NotaryDuty` single-entry reader for `/signing?entry=SEAT:SEQ#record`.
pub(crate) fn console_signing_entry(duty: Option<Arc<dyn Duty>>) -> fleetd_console::SigningEntry {
    Arc::new(move |seat: &str, seq: u64| {
        match duty
            .as_deref()
            .and_then(Duty::as_any)
            .and_then(|any| any.downcast_ref::<crate::notary::NotaryDuty>())
        {
            Some(notary) => notary.signing_entry_doc(seat, seq),
            None => json!({
                "kind": "entry",
                "id": format!("{seat}:{seq}"),
                "state": "UNKNOWN",
                "why": "notary duty is not composed on this front",
            }),
        }
    })
}

/// Maximum byte size of a child subagent `.meta.json` read for `/team` and `/roster` display.
const AGENT_META_MAX_BYTES: u64 = 1 << 20;

fn read_agent_meta(path: &str) -> (String, String, String) {
    let plain = path.strip_suffix(".zst").unwrap_or(path);
    let meta_path = plain.strip_suffix(".jsonl").map(|p| format!("{p}.meta.json")).unwrap_or_else(|| format!("{plain}.meta.json"));
    let Ok(bytes) = fleetd_infra::filecache::read_bounded(Path::new(&meta_path), AGENT_META_MAX_BYTES) else {
        return (String::new(), "agent".into(), String::new());
    };
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&bytes) else {
        return (String::new(), "agent".into(), String::new());
    };
    let pick = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let task = ["description", "task", "title"].into_iter().map(pick).find(|s| !s.is_empty()).unwrap_or_default();
    let kind = ["agentType", "subagent_type", "kind"].into_iter().map(pick).find(|s| !s.is_empty()).unwrap_or_else(|| "agent".into());
    let workflow = pick("workflow");
    (task, kind, workflow)
}

/// Live subagent child census for `/team` and `/roster` over duty 10's `fleetd_planner::census::Census`.
struct LiveChildCensus {
    global_dir: PathBuf,
    state_root: PathBuf,
    inner: std::sync::Mutex<fleetd_planner::census::Census>,
}

impl fleetd_console::seat_walk::ChildCensus for LiveChildCensus {
    fn snapshot(
        &self,
        sessions: &std::collections::BTreeMap<String, (String, PathBuf)>,
        now: f64,
    ) -> std::collections::BTreeMap<String, fleetd_console::seat_walk::SeatChildren> {
        let mut out = std::collections::BTreeMap::new();
        let knobs = match fleetd_planner::settings::Settings::load(&self.global_dir) {
            Ok(s) => fleetd_planner::census::Knobs::of(&s),
            Err(why) => {
                for seat in sessions.keys() {
                    out.insert(
                        seat.clone(),
                        fleetd_console::seat_walk::SeatChildren { agents: Vec::new(), why: Some(format!("UNKNOWN: {why}")) },
                    );
                }
                return out;
            }
        };
        let mut census = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for (seat, (sid, tpath)) in sessions {
            if let Err(e) = open_no_follow(tpath, std::fs::OpenOptions::new().read(true), true) {
                out.insert(
                    seat.clone(),
                    fleetd_console::seat_walk::SeatChildren {
                        agents: Vec::new(),
                        why: Some(format!("UNKNOWN: parent transcript unreadable ({e})")),
                    },
                );
                continue;
            }
            let payload = json!({"session_id": sid, "transcript_path": tpath.to_string_lossy()});
            let rows = match census.running_rows(&payload, now, &knobs) {
                Ok(rows) => rows,
                Err(why) => {
                    out.insert(
                        seat.clone(),
                        fleetd_console::seat_walk::SeatChildren { agents: Vec::new(), why: Some(format!("UNKNOWN: {why}")) },
                    );
                    continue;
                }
            };
            let mut agents = Vec::new();
            let mut unreadable = None;
            for (id, path, running) in rows {
                match running {
                    None => {
                        unreadable = Some("UNKNOWN: a child transcript is not readable".to_owned());
                        break;
                    }
                    Some(false) => continue,
                    Some(true) => {
                        let age_s = std::fs::metadata(&path)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| (now - d.as_secs_f64()).max(0.0) as u64)
                            .unwrap_or(0);
                        let path_str = path.to_string_lossy();
                        let (task, kind, workflow) = read_agent_meta(&path_str);
                        agents.push(json!({"id": id, "task": task, "kind": kind, "age_s": age_s, "workflow": workflow}));
                    }
                }
            }
            out.insert(seat.clone(), fleetd_console::seat_walk::SeatChildren { agents, why: unreadable });
        }
        out
    }

    fn started(&self) -> Result<Vec<(String, Value)>, String> {
        Ok(fleetd_seats::duty::headless_helpers(&self.global_dir, &self.state_root, None)?.into_iter()
            .map(|h| (h.seat, json!({"id": h.row, "task": h.row, "kind": "started by fleet", "age_s": h.age_s.map(|s| s.max(0.0) as u64), "workflow": ""})))
            .collect())
    }

    /// What `fleet seat helpers` lists, by name and age only: a helper's last act is words.
    fn of_program(&self, record: &Map<String, Value>, pids: &[i32]) -> fleetd_console::seat_walk::SeatChildren {
        match fleetd_planner::census::helpers_of(&self.global_dir, record, pids, Path::new("/proc")) {
            Ok(rows) => fleetd_console::seat_walk::SeatChildren {
                agents: rows.iter().map(|r| json!({"id": r["id"], "task": r["label"], "kind": "helper", "age_s": r["age_s"], "workflow": ""})).collect(),
                why: None,
            },
            Err(why) => fleetd_console::seat_walk::SeatChildren { agents: Vec::new(), why: Some(format!("UNKNOWN: {why}")) },
        }
    }
}

const OWNER_SEAT_TIMEOUT: Duration = Duration::from_secs(120);

fn owner_seat_verb_with(
    seats: Arc<dyn Duty>,
    roster: Arc<dyn fleetd_infra::duty::Roster>,
    owner: String,
    read_wait: impl Fn() -> Option<Duration> + Send + Sync + 'static,
) -> fleetd_console::OwnerVerb {
    Arc::new(move |words: &[&str]| {
        let Some(wait) = read_wait() else {
            return Some((2, "owner seat timeout does not read; nothing was run".to_owned()));
        };
        let request = Map::from_iter([("words".to_owned(), json!(words))]);
        let words: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
        let caller = fleetd_infra::duty::owner_press(&owner, &["seats.manage"]);
        let (seats, roster, deadline) = (Arc::clone(&seats), Arc::clone(&roster), Instant::now() + wait);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("owner-seat-verb".into()).spawn(move || {
            let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &*roster, deadline };
            let ask = || match (words.split_first(), seats.as_any().and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>())) {
                (Some((first, rest)), Some(duty)) if first == "fleet" => Ok(duty.fleet(Some(&call), rest).to_value()),
                _ => seats.call(&call),
            };
            let _ = tx.send(match fleetd_infra::dutyio::fold("owner-seat-verb", ask).map(fleetd_infra::duty::plain) {
                Ok(answer) => {
                    let said = ["lines", "notes"].iter().filter_map(|k| answer.get(*k)?.as_array()).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
                    (answer.get("rc").and_then(Value::as_i64).unwrap_or(1), said)
                }
                Err(refusal) => (1, refusal.detail.unwrap_or_else(|| refusal.reason.to_owned())),
            });
        }).ok()?;
        rx.recv_timeout(wait).ok()
    })
}

fn owner_seat_verb(seats: Arc<dyn Duty>, roster: Arc<dyn fleetd_infra::duty::Roster>, owner: String, _global: &Path, _state_root: &Path) -> fleetd_console::OwnerVerb {
    owner_seat_verb_with(seats, roster, owner, || Some(OWNER_SEAT_TIMEOUT))
}

/// The console Work page's TAKE OUT veto press: duty 4's own `fleet land undo <commit> <why>` verb, as the owner.
pub fn owner_land_verb(land: Arc<dyn Duty>, roster: Arc<dyn fleetd_infra::duty::Roster>, owner: String, _global: &Path, _state_root: &Path) -> fleetd_console::OwnerVerb {
    Arc::new(move |words: &[&str]| {
        let wait = OWNER_SEAT_TIMEOUT;
        let cwd = words
            .windows(2)
            .find_map(|w| (w[0] == "--repo").then_some(w[1]))
            .unwrap_or("/");
        let request = Map::from_iter([("words".to_owned(), json!(words)), ("cwd".to_owned(), json!(cwd))]);
        let caller = json!({"principal_id": owner, "name": owner, "capabilities": ["land.run", "identity.add"]});
        let (land, roster, deadline) = (Arc::clone(&land), Arc::clone(&roster), Instant::now() + wait);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("owner-land-verb".into()).spawn(move || {
            let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &*roster, deadline };
            let _ = tx.send(match fleetd_infra::dutyio::fold("owner-land-verb", || land.call(&call)).map(fleetd_infra::duty::plain) {
                Ok(answer) => {
                    let said = ["lines", "notes"].iter().filter_map(|k| answer.get(*k)?.as_array()).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
                    (answer.get("rc").and_then(Value::as_i64).unwrap_or(1), said)
                }
                Err(refusal) => (1, refusal.detail.unwrap_or_else(|| refusal.reason.to_owned())),
            });
        }).ok()?;
        rx.recv_timeout(wait).ok()
    })
}

fn owner_node_verb(global: &Path, state_root: &Path) -> fleetd_console::OwnerVerb {
    let (global, state_root) = (global.to_path_buf(), state_root.to_path_buf());
    Arc::new(move |words: &[&str]| {
        use fleetd_seats::host::Settings as _;
        let client_root = FleetSettings::new(&global, &state_root)
            .get("console.fabd_client_root")
            .ok()
            .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
            .unwrap_or_default();
        let timeout_s = match words {
            ["node", "return", ..] => 1560.0,
            ["down", ..] | ["up", ..] | ["sleep", ..] | ["wake", ..] => 720.0,
            _ => 180.0,
        };
        let mut cmd = std::process::Command::new("fab");
        cmd.args(words);
        if !client_root.is_empty() {
            cmd.args(["--client-root", &client_root]);
        }
        let shown = std::iter::once("fab".to_owned())
            .chain(words.iter().map(|w| w.to_string()))
            .chain(if client_root.is_empty() { Vec::new() } else { vec![format!("--client-root {client_root}")] })
            .collect::<Vec<_>>()
            .join(" ");
        match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout_s), 1 << 20) {
            Err(e) => Some((1, format!("`{shown}` could not run: {e}"))),
            Ok(g) if !g.finished() => None,
            Ok(g) => {
                let said = if g.ok() || g.err.is_empty() {
                    g.out_text()
                } else {
                    g.err_text()
                };
                Some((i64::from(g.code().unwrap_or(1)), said))
            }
        }
    })
}

fn owner_task_ops(tasks: Arc<dyn Duty>, roster: Arc<dyn fleetd_infra::duty::Roster>, owner: String, _global: &Path, _state_root: &Path) -> LocalOp {
    Arc::new(move |op: &str, request: Map<String, Value>| {
        let step = op == "owner.run" && request.get("verb").and_then(Value::as_str) == Some("fleet step");
        if op != "task.comment" && !step {
            return Err(format!("{op} is no task write of this door"));
        }
        let wait = OWNER_SEAT_TIMEOUT;
        let caller = json!({"principal_id": owner, "name": owner, "capabilities": ["events.append"]});
        let call = Call { op, request: &request, caller: Some(&caller), roster: &*roster, deadline: Instant::now() + wait };
        tasks.call(&call).map(fleetd_infra::duty::plain).map_err(|r| r.detail.unwrap_or_else(|| r.reason.to_owned()))
    })
}

fn bones_health_reader(
    bones: Arc<dyn Duty>,
    identities: Arc<Identities>,
) -> fleetd_console::seat_walk::SeatHealthReader {
    Arc::new(move || {
        let mut req = Map::new();
        req.insert("words".into(), json!(["q", "seat-health"]));
        let call = Call {
            op: WORDS_OP,
            request: &req,
            caller: None,
            roster: &*identities,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let ans = bones.call(&call).map_err(|r| r.reason.to_owned())?;
        let lines = ans
            .get("lines")
            .and_then(Value::as_array)
            .ok_or_else(|| "seat-health returned no lines".to_owned())?;
        let mut map = Map::new();
        // A list whose heading says so holds no broken seat (a pane in another project's folder waits there for its day).
        let mut quiet = false;
        for line in lines.iter().filter_map(Value::as_str) {
            let trimmed = line.trim();
            if !line.starts_with("  ") {
                quiet = trimmed.ends_with("(not red)");
                continue;
            }
            if trimmed.is_empty() || quiet {
                continue;
            }
            let Some((seat, reading)) = trimmed.split_once(char::is_whitespace) else { continue };
            let reading = reading.trim_start();
            // A seat somebody rests, and one fleet's own limiter holds, is listed there as not broken.
            if reading.starts_with("held (") || reading.starts_with("limiter held ") {
                continue;
            }
            let verdict = if reading.contains("last read ") { "unknown" } else { "firing" };
            map.insert(seat.to_owned(), json!({"verdict": verdict, "reading": reading}));
        }
        Ok(map)
    })
}

fn console_ops(registry: Arc<Registry>, roster: Arc<Identities>, settings: &Settings) -> LocalOp {
    let routes = Table::ledger();
    let (timeout, deadlines) = (settings.handler_timeout, settings.handler_deadlines.clone());
    Arc::new(move |op: &str, request: Map<String, Value>| {
        let route = routes.get(op).ok_or_else(|| format!("{op} is no route of this front"))?;
        let served = if op == WORDS_OP {
            registry
                .route_words(&request)
                .map_err(|u| u.refusal.detail.clone().unwrap_or_else(|| u.refusal.reason.to_owned()))?
        } else {
            registry.ops.get(op).ok_or_else(|| format!("{op} is not served by a built duty"))?
        };
        if route.mutating || (route.writes_by_request && served.writes(&request)) {
            return Err(format!("{op} writes, and the console only reads"));
        }
        let own = route.deadline_s.filter(|s| s.is_finite() && *s > 0.0).map(fleetd_infra::time::safe_duration_secs);
        let deadline = Instant::now() + deadlines.get(op).copied().or(own).unwrap_or(timeout);
        let resident = json!({"principal_id": "console", "name": "console", "capabilities": []});
        let caller = route.authenticated.then_some(&resident);
        let call = Call { op, request: &request, caller, roster: roster.as_ref(), deadline };
        served.duty.call(&call).map(fleetd_infra::duty::plain).map_err(|r| match r.detail {
            Some(detail) => format!("{}: {detail}", r.reason),
            None => r.reason.to_owned(),
        })
    })
}

pub(crate) type TailnetRebinder = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// Late-bound hub Layer 1 slots filled once `start_web_listeners` constructs the console and binds its optional
/// tailnet ("phone") listener: mutable phone_door status (so Tier 2 in-process tailnet rebind updates live status)
/// and an in-process tailnet rebinder closure.
#[derive(Clone, Default)]
pub(crate) struct WebStackSlots {
    pub(crate) phone_door: Arc<Mutex<Option<fleetd_bones::stack_pass::hub::PhoneDoorStatus>>>,
    pub(crate) console_pages: Arc<OnceLock<fleetd_bones::stack_pass::hub::ConsolePagesRead>>,
    pub(crate) tailnet_rebind: Arc<OnceLock<TailnetRebinder>>,
    /// Duty 5's `stack_pass::look::Held` handle, so the served console reuses the fresh `stack-fab`
    /// `fab capacity --json` reading in-process instead of spawning duplicate `fab` subprocesses on `/nodes`.
    pub(crate) stack_hub: Arc<OnceLock<fleetd_bones::stack_pass::look::Held>>,
    /// The served console's picture of this Fleet, for the homes chat.home_look names (roomlines).
    pub(crate) picture: Arc<OnceLock<fleetd_line::Picture>>,
}

pub(crate) mod owner_peer;

/// Use only Self in the local Tailscale status snapshot, never a peer, an alias guessed from the
/// hostname, or a reverse DNS lookup. An unavailable/mismatched snapshot leaves the IP door intact.
fn tailnet_name_from_status(status: &Value, bind: IpAddr) -> Option<String> {
    let this = status.get("Self")?;
    let ips = this.get("TailscaleIPs").or_else(|| status.get("TailscaleIPs"))?.as_array()?;
    if !ips.iter().filter_map(Value::as_str).filter_map(|s| s.parse().ok()).any(|ip| normalize_ip(ip) == bind) {
        return None;
    }
    let dns = this.get("DNSName")?.as_str()?;
    let name = dns.strip_suffix('.').unwrap_or(dns).to_ascii_lowercase();
    validate_name("tailnet DNS name", &name, TAILNET_NAME_SUFFIX).ok()?;
    Some(name)
}

/// Read the local daemon's existing status once, only for a configured, validated tailnet door.
/// No network discovery or peer query, and no dependency on Tailscale for loopback startup.
fn tailnet_dns_name(bind: IpAddr) -> Option<String> {
    let mut status = std::process::Command::new("tailscale");
    status.args(["status", "--json", "--peers=false"]);
    let got = fleetd_infra::child::capped(&mut status, None, Duration::from_secs(1), 256 * 1024).ok()?;
    if !got.ok() {
        return None;
    }
    tailnet_name_from_status(&serde_json::from_slice(&got.out).ok()?, bind)
}

/// Bind only a private address, and only after Console::try_new has checked owner sign-in.
fn bind_lan(settings: &ConsoleSettings) -> Option<(IpAddr, TcpListener)> {
    if settings.lan_name.is_empty() {
        return None;
    }
    let port = settings.port;
    match lan_address().and_then(|ip| {
        TcpListener::bind((ip, port)).map(|listener| (ip, listener)).map_err(|e| format!("bind {ip}:{port}: {e}"))
    }) {
        Ok(bound) => Some(bound),
        Err(e) => {
            say!("fleetd: console not served on the LAN ({e}): setting console.lan_name");
            None
        }
    }
}

fn start_lan(console: &Arc<Console>, ip: IpAddr, listener: TcpListener) -> Option<(HttpServerHandle, Option<MdnsName>)> {
    let handle = match start_console_http(listener, Arc::clone(console), ListenerKind::Lan) {
        Ok(handle) => handle,
        Err(e) => {
            say!("fleetd: console not served on the LAN ({e}): setting console.lan_name");
            return None;
        }
    };
    let name = &console.settings().lan_name;
    let port = console.settings().port;
    let mdns = match MdnsName::publish("avahi-publish", name, ip) {
        Ok(publisher) => {
            say!("fleetd: console http://{name}:{port}/ (LAN, signed-in owner only)");
            Some(publisher)
        }
        Err(e) => {
            say!("fleetd: {name} not published over mDNS (avahi-publish: {e})");
            say!("fleetd: console http://{ip}:{port}/ (LAN, signed-in owner only)");
            None
        }
    };
    Some((handle, mdns))
}

// Only substitute the two binds on the test's startup thread. Never substitute the door,
// listener kind, TLS configuration, HTTP dispatch or the owner of either returned handle.
#[cfg(test)]
thread_local! {
    static TEST_TAILNET_TLS: std::cell::RefCell<Option<TcpListener>> = const { std::cell::RefCell::new(None) };
}

/// How long the tailnet page waits between two tries for its address: Fleet often starts before Tailscale has it.
const TAILNET_RETRY: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(10) };

/// An address the machine gets later: the first bind is the real one, which finds none; the next gets this listener.
#[cfg(test)]
static TEST_TAILNET_LATE: Mutex<Option<(bool, TcpListener)>> = Mutex::new(None);

fn bind_tailnet(ip: IpAddr, port: u16) -> std::io::Result<TcpListener> {
    #[cfg(test)]
    if let Some(bound) = TEST_TAILNET_TLS.with_borrow_mut(|slot| {
        let tls = slot.as_ref()?;
        assert_eq!(ip.to_string(), "100.64.0.0");
        if port == tls.local_addr().unwrap().port() {
            slot.take().map(Ok)
        } else {
            Some(TcpListener::bind("127.0.0.1:0"))
        }
    }) {
        return bound;
    }
    #[cfg(test)]
    if let Some((_, listener)) = TEST_TAILNET_LATE.lock().unwrap().take_if(|(came, _)| std::mem::replace(came, true)) {
        return Ok(listener);
    }
    TcpListener::bind((ip, port))
}

/// Whether the settings still name `bind` for the tailnet page, read when its address comes later than the start. None: they
/// did not read.
fn tailnet_bind_stands(global: &Path, bind: IpAddr) -> Option<bool> {
    let (raw, now) = (read_settings_map(global).ok()?, fleetd_infra::time::UtcTimestamp::now()?);
    let current = crate::settings::until_view(&raw, now.as_unix_f64());
    let mut settings = ConsoleSettings::default();
    settings.apply_overrides(&current);
    Some(settings.validate_tailnet_overrides(&current).is_ok() && settings.tailnet_bind.parse::<IpAddr>().ok() == Some(bind))
}

fn console_bind_why(port: u16, err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::AddrInUse => format!("port {port} is taken"),
        _ => err.to_string(),
    }
}

#[allow(clippy::too_many_arguments, reason = "front web listener startup seams")]
fn start_web_listeners(
    state_root: &Path,
    global: &Path,
    chat_dir: &Path,
    meter: &Arc<Meter>,
    duties: &[Arc<dyn Duty>],
    identities: &Arc<Identities>,
    live: LiveSources,
    web_slots: Option<&WebStackSlots>,
    replaced: Option<(u32, i64)>,
) -> Result<Option<WebServers>, String> {
    // Duty 5's seat-health reader, duty 8's task record, and duty 1's notary reader from the composition's own duties.
    let duty = |n: u8| duties.iter().find(|d| d.number() == n).cloned();
    let (bones, tasks) = (duty(5), duty(8));
    let notary_duty = duties
        .iter()
        .find(|d| {
            d.as_any()
                .and_then(|any| any.downcast_ref::<crate::notary::NotaryDuty>())
                .is_some()
        })
        .cloned();
    // Duty 1's `fleet map` index for the console's Map page and Home tile: the verb's own reader, never a second index.
    let map_index = duties
        .iter()
        .find_map(|d| d.as_any().and_then(|any| any.downcast_ref::<fleetd_store::MapDuty>()).map(fleetd_store::MapDuty::index));
    // Duty 9's shared rooms and who may come to them, for the door under `/v1/`: the one home its verbs use.
    let shared_rooms = duties
        .iter()
        .find_map(|d| d.as_any().and_then(|any| any.downcast_ref::<fleetd_chat::ChatDuty>()).and_then(fleetd_chat::ChatDuty::shared));
    let overrides = match read_settings_map(global) {
        Ok(map) => map,
        Err(e) => {
            say!("fleetd: console settings unreadable ({e}); using defaults");
            Map::new()
        }
    };
    let mut console_settings = ConsoleSettings::default();
    console_settings.apply_overrides(&overrides);
    for refused in console_settings.refuse_bad_names(&overrides) {
        say!("fleetd: console name refused ({refused})");
    }
    let mut door_settings = OwnerDoorSettings {
        state_root: state_root.to_path_buf(),
        ..Default::default()
    };
    door_settings.apply_overrides(&overrides);
    // The door sets the owner's host-only cookie; the console must see that same host.
    door_settings.host_name = console_settings.host_name.clone();

    let seats = crate::seats_duty(global, state_root, chat_dir);
    let press: fleetd_seats::atrest::Press = Arc::new(move |seat: &str, interrupt: bool, label: &str| seats.at_rest_pressed(seat, interrupt, label));
    let mut store = DecisionStore::new(global.to_path_buf(), chat_dir.to_path_buf(), state_root.to_path_buf())
        .with_own_home(crate::startlog::own_home())
        .with_rest_door(press);
    // `/on-you`'s owner-asks section reads duty 8's open task rows for state, owner, by-when and the link of each ask.
    store = store.with_tasks(console_tasks(tasks.clone()));
    if let Some(op) = live.op.clone() {
        store = store.with_ops(op);
    }
    if let Some(tasks) = tasks.clone() {
        let ops = owner_task_ops(tasks, Arc::<Identities>::clone(identities), store.owner_name().to_owned(), global, state_root);
        store = store.with_owner_tasks(ops);
    }
    let glass = crate::break_glass::op(global.to_path_buf(), store.owner_name().to_owned());
    store = store.with_break_glass(glass);
    // Guards says why no headline goes to a joined room, by the same lists that hold it back (crate::roomlines).
    let lists = global.to_path_buf();
    store = store.with_private_lists(Arc::new(move || fleetd_gates::land::pushhook::export::ExportLists::load(&lists, None).missing()));
    store = store.with_project_add(crate::projects::page_add(state_root, global));
    let account = crate::projects::page_account(state_root, global, store.owner_name().to_owned());
    store = store.with_project_account(account);
    let chat = fleetd_chat::ChatStore::new(chat_dir, state_root).with_settings_root(global);
    let mover = crate::projects::room::page_move(chat, store.owner_name().to_owned());
    store = store.with_room_move(mover);
    if let Some(seats) = duty(2) {
        let verb = owner_seat_verb(seats, Arc::<Identities>::clone(identities), store.owner_name().to_owned(), global, state_root);
        store = store.with_seat_verb(verb);
        let notice = crate::refusal_notice::RefusalNotice::new(global.to_path_buf(), state_root.to_path_buf(), chat_dir.to_path_buf());
        store = store.with_keeper_tell(Arc::new(move |what: &str| notice.tell_keeper("console", what)));
    }
    if let Some(land) = duty(4) {
        let verb = owner_land_verb(land, Arc::<Identities>::clone(identities), store.owner_name().to_owned(), global, state_root);
        store = store.with_land_verb(verb);
    }
    store = store.with_node_verb(owner_node_verb(global, state_root));
    if let Some(seats) = duty(2) {
        store = store.with_pane_questions(Arc::new(move || {
            let duty = seats.as_any().and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>());
            duty.ok_or("the seats duty is not here")?.pane_questions()
        }));
    }
    if let Some(seats) = duty(2) {
        store = store.with_pane_screen(Arc::new(move |seat: &str| {
            let duty = seats.as_any().and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>());
            duty.ok_or("the seats duty is not here")?.window_screen(seat)
        }));
    }
    // His answer to one, by the same key verb his terminal runs, as him.
    if let Some(seats) = duty(2) {
        let (roster, owner) = (Arc::<Identities>::clone(identities), store.owner_name().to_owned());
        store = store.with_pane_choose(Arc::new(move |seat: &str, id: &str, choice: &str| {
            let duty = seats.as_any().and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>()).ok_or("the seats duty is not here")?;
            let caller = json!({"principal_id": owner, "name": owner, "capabilities": ["seats.manage"]});
            let call = Call { op: WORDS_OP, request: &Map::new(), caller: Some(&caller), roster: &*roster, deadline: Instant::now() + Duration::from_secs(60) };
            duty.choose_in_pane(&call, seat, id, choice)
        }));
    }
    if let Some(seats) = duty(2) {
        store = store.with_agent_pages(Arc::new(move |seat: &str| {
            let duty = seats.as_any().and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>());
            duty.ok_or("The seats duty is not here.")?.browser_folders(seat)
        }));
    }
    // His own key or line into one, through the key verb and the typer of `fleet seat type`.
    if let Some(seats) = duty(2) {
        let (roster, owner) = (Arc::<Identities>::clone(identities), store.owner_name().to_owned());
        store = store.with_pane_press(Arc::new(move |seat: &str, mark: &str, press: fleetd_seats::Press<'_>| {
            let unbound = || fleetd_seats::PressRefused { code: "unbound", why: "the seats duty is not here".to_owned() };
            let duty = seats.as_any().and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>()).ok_or_else(unbound)?;
            let caller = json!({"principal_id": owner, "name": owner, "capabilities": ["seats.manage"]});
            let call = Call { op: WORDS_OP, request: &Map::new(), caller: Some(&caller), roster: &*roster, deadline: Instant::now() + Duration::from_secs(120) };
            duty.press_in_pane(&call, seat, mark, press)
        }));
    }
    let decisions = Arc::new(store);
    // The seat waker's note of what waits for him counts this page's own cards.
    if let Some(seats) = duty(2).as_deref().and_then(Duty::as_any).and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>()) {
        let (page, settings) = (Arc::clone(&decisions), console_settings.clone());
        seats.bind_waiting(Arc::new(move || page.waiting_cards(&settings)));
    }
    if !console_settings.enabled {
        for name in ["ownerweb.json", "ownerweb.token"] {
            let _ = std::fs::remove_file(state_root.join("run").join(name));
        }
        if let Some(seats) = duties
            .iter()
            .find(|d| d.number() == 2)
            .and_then(|d| d.as_any())
            .and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>())
        {
            let seat_health = bones.map(|b| bones_health_reader(b, Arc::clone(identities)));
            seats.bind_dots(crate::seat_dots_with_health(global, state_root, chat_dir, seat_health));
        }
        say!("fleetd: console off (console.enabled=false): no web port is opened, so no pages and no `fleet door` sign-in");
        return Ok(None);
    }

    let door_listener = TcpListener::bind((door_settings.bind_host.as_str(), door_settings.port))
        .map_err(|e| format!("owner door bind {}:{}: {e}", door_settings.bind_host, door_settings.port))?;
    let actual_door_port = door_listener
        .local_addr()
        .map_err(|e| format!("owner door local_addr: {e}"))?
        .port();
    door_settings.port = actual_door_port;

    let console_listener = match TcpListener::bind((console_settings.bind_host.as_str(), console_settings.port)) {
        Ok(listener) => match listener.local_addr() {
            Ok(addr) => {
                console_settings.port = addr.port();
                door_settings.console_port = addr.port();
                Some(listener)
            }
            Err(e) => {
                door_settings.console_bind_error = console_bind_why(console_settings.port, &e);
                say!(
                    "fleetd: console not served on {}:{} ({e}): settings web.bind, console.port",
                    console_settings.bind_host, console_settings.port
                );
                None
            }
        },
        Err(e) => {
            door_settings.console_bind_error = console_bind_why(console_settings.port, &e);
            say!(
                "fleetd: console not served on {}:{} ({e}): settings web.bind, console.port",
                console_settings.bind_host, console_settings.port
            );
            None
        }
    };

    let backend = Arc::new(ConsoleDoorBackend::new(Arc::clone(&decisions)));
    let push_hub = crate::owner_push_hub(state_root, global);
    let linked = fleetd_console::linked::Linked::open(global, state_root, door_settings.session_ttl_s, door_settings.max_sessions).with_own_home(crate::startlog::own_home());
    let door = Arc::new(
        OwnerDoor::new_unpublished(door_settings, backend.clone())
            .map_err(|e| format!("owner door init: {e}"))?
            .with_linked(linked),
    );
    let door_handle =
        start_door_http(door_listener, Arc::clone(&door)).map_err(|e| format!("owner door start: {e}"))?;

    let closed = Arc::new(AtomicBool::new(false));
    let (console_handle, console_app, tailnet_handle, lan_handle, console_tls, calls) = if let Some(listener) = console_listener {
        let raw_tailnet_bind = console_settings.tailnet_bind.clone();
        let mut tailnet_refused = None;
        if let Err(e) = console_settings.validate_tailnet_overrides(&overrides) {
            say!("fleetd: console not served on the tailnet (refused: {e})");
            tailnet_refused = Some(format!("refused: {e}"));
            console_settings.tailnet_bind.clear();
            console_settings.tailnet_peers.clear();
        }
        let bound_port = console_settings.port;
        let room_rows_cap = (console_settings.max_memo_entries, console_settings.json_cache_max_bytes.min(32 * 1024 * 1024));
        let fleet_settings: Arc<dyn fleetd_seats::host::Settings + Send + Sync> = Arc::new(FleetSettings::new(global, state_root));
        let seat_health = bones.map(|b| bones_health_reader(b, Arc::clone(identities)));
        let chat_page =
            ChatPage::with_settings_root(chat_dir, state_root, global).with_room_rows_cap(room_rows_cap.0, room_rows_cap.1);
        let chat_page = Arc::new(chat_page);
        let console = match Console::try_new(
            state_root.to_path_buf(),
            console_settings,
            None,
            door.clone(),
            backend,
        ) {
            Ok(c) => c
                    .with_chat(Arc::clone(&chat_page))
                    .with_decisions(decisions)
                    .with_push(push_hub)
                    .with_shared(shared_rooms)
                    .with_front_health(Arc::clone(meter) as Arc<dyn FrontHealth>)
                    .with_live(live)
                    .with_seat_walk(Arc::new(fleetd_console::seat_walk::LiveWalk {
                        global_dir: global.to_path_buf(),
                        state_root: state_root.to_path_buf(),
                        settings: Arc::clone(&fleet_settings),
                        chat_dir: chat_dir.to_path_buf(),
                        proc_root: PathBuf::from("/proc"),
                    }))
                    .with_global_root(global.to_path_buf())
                    .with_tasks(console_tasks(tasks.clone()))
                    .with_due_truth(console_due_truth(tasks.clone()))
                    .with_task_health(console_task_health(tasks.clone()))
                    .with_follow_rows(console_follow_rows(tasks.clone()))
                    .with_signing_seats(console_signing_seats(notary_duty.clone()))
                    .with_signing_entry(console_signing_entry(notary_duty))
                    .with_child_census(Arc::new(LiveChildCensus {
                        global_dir: global.to_path_buf(),
                        state_root: state_root.to_path_buf(),
                        inner: std::sync::Mutex::new(fleetd_planner::census::Census::default()),
                    }))
                    .with_roster_sources(Arc::new(fleetd_console::seat_walk::RosterSources {
                        global_dir: global.to_path_buf(),
                        chat_dir: chat_dir.to_path_buf(),
                        settings: fleet_settings,
                        seat_health,
                    })),
            Err(e) => {
                door.stop();
                door_handle.stop();
                return Err(format!("console init: {e}"));
            }
        };
        let lan = bind_lan(console.settings());
        let console = match &lan {
            Some((ip, _)) => console.with_lan_bind(*ip),
            None => console,
        };
        let console = match map_index {
            Some(index) => console.with_map(index),
            None => console,
        };
        let console = match web_slots.as_ref().and_then(|slots| slots.stack_hub.get().cloned()) {
            Some(stack_hub) => console.with_fab_capacity(Arc::new(move |argv: &[String]| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64());
                fleetd_bones::stack_pass::layers::fresh_fab_capacity(&stack_hub, argv, now)
            })),
            None => console,
        };
        let tailnet_name = console.tailnet_door().and_then(|td| tailnet_dns_name(td.bind_ip));
        let console = match console.tailnet_door().map(|td| td.bind_ip) {
            Some(bind) => {
                let global = global.to_path_buf();
                let limit = console.settings().max_json_document_bytes;
                let timeout = console.settings().request_timeout();
                let rows = console.settings().max_memo_entries;
                let console = console.with_device_os(Arc::new(move |peer| owner_peer::os(peer, bind, limit, timeout)));
                console.with_owner_device_lookup(Arc::new(move |peer| {
                    let raw = read_settings_map(&global).ok()?;
                    let now = fleetd_infra::time::UtcTimestamp::now()?.as_unix_f64();
                    let mut current = crate::settings::until_view(&raw, now);
                    fleetd_infra::settings_keyed::merge_shipped(&mut current, fleetd_infra::settings_read::shipped_fleet_json());
                    fleetd_infra::device_map::state_shipped(&mut current);
                    let hand_listed = current.get("console.owner_devices").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
                    let owner_logins = current.get("console.owner_logins").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
                    // A friend's device is looked up as the owner's is; what he may do is `console.visitors`' own line for him.
                    let visitors = current.get("console.visitors").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
                    if !hand_listed && !owner_logins && !visitors { return None; }
                    let mut settings = ConsoleSettings::default();
                    settings.apply_overrides(&current);
                    settings.validate_tailnet_overrides(&current).ok()?;
                    if settings.tailnet_bind.parse::<IpAddr>().ok()? != bind { return None; }
                    if !settings.tailnet_peers.contains(&peer.ip()) && !owner_logins && !visitors { return None; }
                    let identity = match owner_peer::identity(peer, bind, limit, timeout) {
                        Some(identity) => identity,
                        None => {
                            return Some(fleetd_console::http::unidentified(
                                "the tailnet daemon could not identify this device (unreachable, a tagged node, or not answerable)",
                            ));
                        }
                    };
                    let Some(workers) = crate::fab_share::registered_worker_names(&global, &current, rows, timeout) else {
                        return Some(fleetd_console::http::unidentified(
                            "Fleet cannot read Fab's list of computers: run `fab init-local` in a project on the computer Fleet runs on",
                        ));
                    };
                    fleetd_console::http::OwnerDevice::verified(&current, &workers, identity)
                }))
            }
            _ => console,
        };
        let console = Arc::new(match &tailnet_name {
            Some(name) => console.with_tailnet_name(name.clone()),
            None => console,
        });
        if let Some(seats) = duties
            .iter()
            .find(|d| d.number() == 2)
            .and_then(|d| d.as_any())
            .and_then(|any| any.downcast_ref::<fleetd_seats::SeatsDuty>())
        {
            let check = Arc::clone(&console);
            seats.bind_seat_check(std::sync::Arc::new(move |seat: &str| check.seat_check(seat)));
            // The watcher over the signs (fleetd_seats::seatdots) reads the same whole Agents-page read
            // (including `beacon`, `health`, and `code_mode`), waiting for the start warm read rather than fighting it.
            let dots = Arc::downgrade(&console);
            seats.bind_dots(std::sync::Arc::new(move || {
                dots.upgrade().ok_or_else(|| "the console is stopping".to_owned())?.seat_dots()
            }));
            // `fleet seat land-rate` reads the share the seat card draws (fleetd_console::land_share), the same way.
            let share = Arc::clone(&console);
            seats.bind_land_share(std::sync::Arc::new(move |seat: &str| share.seat_land_share(seat)));
        }
        // `fleet q goal` and `fleet q board` read this console's own boards (fleetd_console::Console::board); duty
        // 12 answers the verb, and only the served console holds the board's live read. First binding wins.
        if let Some(console_duty) = duties
            .iter()
            .find(|d| d.number() == 12)
            .and_then(|d| d.as_any())
            .and_then(|any| any.downcast_ref::<fleetd_console::ConsoleDuty>())
        {
            let console = Arc::downgrade(&console);
            console_duty.bind_boards(std::sync::Arc::new(move |name| console.upgrade().ok_or("the console is stopping")?.board(name)));
        }
        {
            let mut lookups = console.voice_lookups();
            if let Some((pid, start)) = replaced {
                lookups.replaced_alive = Some(std::sync::Arc::new(move || {
                    fleetd_infra::proc::process_starttime(pid) == Some(start)
                }));
            }
            chat_page.bind_voice_lookups(lookups);
        }
        let handle = match start_console_http(listener, Arc::clone(&console), ListenerKind::Loopback) {
            Ok(handle) => handle,
            Err(e) => {
                door.stop();
                door_handle.stop();
                return Err(format!("console start: {e}"));
            }
        };
        crate::startlog::console(&console.settings().url());
        if let Some(slots) = web_slots {
            let (seen, lately) = (Arc::downgrade(&console), console_tasks_lately(tasks));
            let _ = slots.picture.set(Arc::new(move || seen.upgrade()?.picture(&lately)));
            let weak_console = Arc::downgrade(&console);
            let _ = slots.console_pages.set(Arc::new(move || {
                let c = weak_console.upgrade()?;
                // The alarm judges the last ten minutes: six slow draws from a start stood half an hour at a page nobody
                // opened again. Fewer draws than its floor judge nothing. /health keeps its own window.
                let lately = fleetd_console::ConsoleSettings { page_window_s: c.settings().page_window_s.min(600.0), ..c.settings().clone() };
                let times = c.metrics().page_times(&lately);
                let over = c.metrics().overweight();
                let reads = c.metrics().page_reads();
                let sample_reads = |page: &str| {
                    reads.get(page).map(|r| fleetd_bones::stack_pass::hub::ConsolePageReads {
                        bytes: r.bytes,
                        measured: r.measured,
                        unmeasured: r.unmeasured,
                        threads: r.threads.clone(),
                    })
                };
                let mut rows: Vec<fleetd_bones::stack_pass::hub::ConsolePageSample> = times
                    .into_iter()
                    .map(|(page, t)| {
                        let overweight = over
                            .get(&page)
                            .map(|m| m.iter().map(|(k, e)| format!("{k} {} > {}", e.actual, e.budget)).collect())
                            .unwrap_or_default();
                        let reads = sample_reads(&page);
                        fleetd_bones::stack_pass::hub::ConsolePageSample {
                            page,
                            draws: t.draws,
                            p50_ms: t.p50_ms,
                            p95_ms: t.p95_ms,
                            second_ms: t.second_ms,
                            cold_fills: t.cold_fills,
                            cold_fill_p95_ms: t.cold_fill_p95_ms,
                            overweight,
                            reads,
                        }
                    })
                    .collect();
                for (page, m) in over {
                    if !rows.iter().any(|r| r.page == page) {
                        let overweight = m.into_iter().map(|(k, e)| format!("{k} {} > {}", e.actual, e.budget)).collect();
                        let reads = sample_reads(&page);
                        rows.push(fleetd_bones::stack_pass::hub::ConsolePageSample {
                            page,
                            draws: 0,
                            p50_ms: None,
                            p95_ms: None,
                            second_ms: None,
                            cold_fills: 0,
                            cold_fill_p95_ms: None,
                            overweight,
                            reads,
                        });
                    }
                }
                // A page key with reads but no timing yet (fill thread beat the first draw's note, or a
                // part key) still reports its bytes; `draws: 0` keeps it out of the bar's judgement.
                for page in reads.keys() {
                    if !rows.iter().any(|r| r.page == *page) {
                        rows.push(fleetd_bones::stack_pass::hub::ConsolePageSample {
                            page: page.clone(),
                            draws: 0,
                            p50_ms: None,
                            p95_ms: None,
                            second_ms: None,
                            cold_fills: 0,
                            cold_fill_p95_ms: None,
                            overweight: Vec::new(),
                            reads: sample_reads(page),
                        });
                    }
                }
                Some(rows)
            }));
        }
        let mut phone_status = match tailnet_refused {
            Some(why) => fleetd_bones::stack_pass::hub::PhoneDoorStatus::Failed { addr: raw_tailnet_bind, why },
            None => fleetd_bones::stack_pass::hub::PhoneDoorStatus::Off,
        };
        let tailnet = console.tailnet_door().and_then(|td| {
            let addr = SocketAddr::new(td.bind_ip, bound_port).to_string();
            match bind_tailnet(td.bind_ip, bound_port)
                .and_then(|tl| start_console_http(tl, Arc::clone(&console), ListenerKind::Tailnet))
            {
                Ok(th) => {
                    say!("fleetd: console http://{addr}/ (tailnet)");
                    if let Some(name) = &tailnet_name {
                        say!("fleetd: console http://{name}:{bound_port}/ (tailnet)");
                    }
                    phone_status = fleetd_bones::stack_pass::hub::PhoneDoorStatus::Bound {
                        addr,
                        peers: td.allowed_peers.len(),
                    };
                    Some(th)
                }
                Err(e) => {
                    say!(
                        "fleetd: console not served on the tailnet ({e}): settings console.tailnet_bind, console.tailnet_peers"
                    );
                    phone_status = fleetd_bones::stack_pass::hub::PhoneDoorStatus::Failed { addr, why: e.to_string() };
                    None
                }
            }
        });
        let tailnet_slot: Arc<Mutex<Option<HttpServerHandle>>> = Arc::new(Mutex::new(tailnet));
        let mut tls_waits = None;
        let console_tls = if console.settings().tls {
            let tls_port = console.settings().tls_port;
            let material = fleetd_console::tls::TlsMaterial::read(&console.settings().tls_cert, &console.settings().tls_key);
            match (console.tailnet_door(), material) {
                (Some(td), Ok(mat)) => match mat.server_config() {
                    Ok(config) => match bind_tailnet(td.bind_ip, tls_port) {
                        Ok(tl) => match start_console_tls_http(tl, Arc::clone(&console), ListenerKind::TailnetTls, config) {
                            Ok(th) => {
                                let away = fleetd_console::listen::https_base(&td.bind_host, tls_port);
                                crate::startlog::console_away(&away);
                                say!("fleetd: console {away}/ (tailnet TLS)");
                                Some(th)
                            }
                            Err(e) => {
                                console.note_tls_down("its listener did not start");
                                say!("fleetd: console TLS listener not started on {tls_port} ({e}); the plaintext tailnet console stays up");
                                None
                            }
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
                            say!("fleetd: console TLS port {tls_port} not bound ({e}); it opens with the tailnet page");
                            tls_waits = Some(config);
                            None
                        }
                        Err(e) => {
                            let (why, what) = match e.kind() {
                                std::io::ErrorKind::PermissionDenied => ("this machine does not let fleet open the HTTPS port", "not allowed: net.ipv4.ip_unprivileged_port_start is above it"),
                                std::io::ErrorKind::AddrInUse => ("the HTTPS port is in use", "busy"),
                                _ => ("its listener did not start", "not bound"),
                            };
                            console.note_tls_down(why);
                            say!("fleetd: console TLS port {tls_port} {what} ({e}); the plaintext tailnet console stays up");
                            None
                        }
                    },
                    Err(e) => {
                        console.note_tls_down("the certificate and its key are not usable");
                        say!("fleetd: console TLS config refused ({e}); the plaintext tailnet console stays up");
                        None
                    }
                },
                (_, Err(e)) => {
                    console.note_tls_down("the certificate or its key cannot be read");
                    say!("fleetd: console TLS key material unreadable ({e}); the plaintext tailnet console stays up");
                    None
                }
                (None, Ok(_)) => {
                    // TLS is on but there is no tailnet door: the TLS listener has nowhere to bind.
                    // Fail closed — no TLS listener, and the plaintext activation is untouched.
                    say!("fleetd: console TLS on but no tailnet door to bind; the TLS listener is not started");
                    None
                }
            }
        } else {
            None
        };
        let console_tls = Arc::new(Mutex::new(console_tls));
        if let Some(slots) = web_slots {
            if let Ok(mut g) = slots.phone_door.lock() {
                *g = Some(phone_status);
            }
        }
        if let Some(td) = console.tailnet_door().cloned() {
            let bind = td.bind_ip;
            let rebind: TailnetRebinder = {
                let weak_console = Arc::downgrade(&console);
                let slot = Arc::clone(&tailnet_slot);
                let phone = web_slots.map(|slots| Arc::clone(&slots.phone_door)).unwrap_or_default();
                let (global, closed) = (global.to_path_buf(), Arc::clone(&closed));
                Arc::new(move || {
                    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                    if closed.load(Ordering::SeqCst) {
                        return Err("this server's pages are closed".into());
                    }
                    if guard.is_some() {
                        return Ok("tailnet listener already bound".into());
                    }
                    let c = weak_console.upgrade().ok_or_else(|| "console dropped".to_string())?;
                    let addr = SocketAddr::new(td.bind_ip, bound_port).to_string();
                    match bind_tailnet(td.bind_ip, bound_port)
                        .and_then(|tl| if tailnet_bind_stands(&global, td.bind_ip) == Some(true) { Ok(tl) } else { Err(std::io::Error::other("console.tailnet_bind names it no more")) })
                        .and_then(|tl| start_console_http(tl, c, ListenerKind::Tailnet))
                    {
                        Ok(th) => {
                            *guard = Some(th);
                            if let Ok(mut pg) = phone.lock() {
                                *pg = Some(fleetd_bones::stack_pass::hub::PhoneDoorStatus::Bound {
                                    addr: addr.clone(),
                                    peers: td.allowed_peers.len(),
                                });
                            }
                            Ok(format!("rebound tailnet http://{addr}/"))
                        }
                        Err(e) => {
                            if let Ok(mut pg) = phone.lock() {
                                *pg = Some(fleetd_bones::stack_pass::hub::PhoneDoorStatus::Failed {
                                    addr: addr.clone(),
                                    why: e.to_string(),
                                });
                            }
                            Err(format!("tailnet rebind {addr}: {e}"))
                        }
                    }
                })
            };
            if let Some(slots) = web_slots {
                let _ = slots.tailnet_rebind.set(Arc::clone(&rebind));
            }
            if tailnet_slot.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                let (weak_console, tls_slot, closed, global) = (Arc::downgrade(&console), Arc::clone(&console_tls), Arc::clone(&closed), global.to_path_buf());
                let late = std::thread::Builder::new().name("fleetd-tailnet".into()).spawn(move || {
                    while rebind().is_err() {
                        if closed.load(Ordering::SeqCst) || weak_console.strong_count() == 0 || tailnet_bind_stands(&global, bind) == Some(false) { return; }
                        std::thread::sleep(TAILNET_RETRY);
                    }
                    let Some(console) = weak_console.upgrade() else { return };
                    say!("fleetd: console http://{}/ (tailnet), now that this computer has the address", SocketAddr::new(bind, bound_port));
                    if let Some(config) = tls_waits {
                        let port = console.settings().tls_port;
                        let mut slot = tls_slot.lock().unwrap_or_else(|e| e.into_inner());
                        if closed.load(Ordering::SeqCst) { return; }
                        match bind_tailnet(bind, port).and_then(|tl| start_console_tls_http(tl, Arc::clone(&console), ListenerKind::TailnetTls, config)) {
                            Ok(handle) => *slot = Some(handle),
                            Err(e) => {
                                console.note_tls_down("its listener did not start");
                                say!("fleetd: console TLS listener not started on {port} ({e}); the plaintext tailnet console stays up");
                            }
                        }
                    }
                    // The daemon tells its name a little after its address.
                    for _ in 0..6 {
                        if let Some(name) = tailnet_dns_name(bind) {
                            console.note_tailnet_name(&name);
                            say!("fleetd: console http://{name}:{bound_port}/ (tailnet)");
                            return;
                        }
                        std::thread::sleep(TAILNET_RETRY);
                    }
                });
                if let Err(e) = late {
                    say!("fleetd: nobody waits for the tailnet address ({e}); a restart opens the page");
                }
            } else if tls_waits.is_some() {
                console.note_tls_down("its listener did not start");
            }
        }
        let lan = lan.and_then(|(ip, listener)| start_lan(&console, ip, listener));
        let calls = console.start_calls();
        (Some(handle), Some(console), tailnet_slot, lan, console_tls, calls)
    } else {
        if let Some(slots) = web_slots {
            let phone_status = if !console_settings.enabled || console_settings.tailnet_bind.trim().is_empty() {
                fleetd_bones::stack_pass::hub::PhoneDoorStatus::Off
            } else {
                fleetd_bones::stack_pass::hub::PhoneDoorStatus::Failed {
                    addr: console_settings.tailnet_bind.clone(),
                    why: "loopback console did not bind".into(),
                }
            };
            if let Ok(mut g) = slots.phone_door.lock() {
                *g = Some(phone_status);
            }
        }
        (None, None, Arc::new(Mutex::new(None)), None, Arc::new(Mutex::new(None)), None)
    };

    if let Err(e) = door.publish_discovery() {
        door.stop();
        drop(lan_handle);
        if let Some(th) = tailnet_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            th.stop();
        }
        if let Some(ch) = console_handle {
            ch.stop();
        }
        if let Some(th) = console_tls.lock().unwrap_or_else(|e| e.into_inner()).take() {
            th.stop();
        }
        door_handle.stop();
        return Err(format!("owner door discovery: {e}"));
    }
    Ok(Some(WebServers {
        console: console_handle,
        console_app,
        tailnet: tailnet_handle,
        lan: Mutex::new(lan_handle),
        door: door_handle,
        door_state: door,
        tls: console_tls,
        closed,
        calls: Mutex::new(calls),
    }))
}

/// Start a front on `state_root` under the settings of `global`'s host override (Settings::load): register the duties
/// against the route table, take or bind the socket, publish "starting" with the instance and epoch, then "ready".
/// An ungated activated start already said "starting" after opening the writer store (lib.rs `run`). Duty 1's own handlers
/// are registered first, through the same seam. Held at a switcher's accept gate (`FLEETD_ACCEPT_GATE`, beside a passed
/// socket only), it publishes no "starting", waits at the gate once all of that is built, and only then binds its web
/// ports and publishes "ready": the front it replaces kept the socket, its record and its ports until then.
#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
pub fn start(
    state_root: &Path,
    global: &Path,
    duties: Vec<Arc<dyn Duty>>,
) -> Result<Arc<Front>, String> {
    start_with_opening(state_root, global, duties, None, None)
}

#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
pub(crate) fn start_with_opening(
    state_root: &Path,
    global: &Path,
    duties: Vec<Arc<dyn Duty>>,
    opening_slot: Option<Arc<OnceLock<fleetd_bones::stack_pass::StoreOpening>>>,
    web_slots: Option<WebStackSlots>,
) -> Result<Arc<Front>, String> {
    start_with_settings(state_root, global, duties, opening_slot, web_slots, None)
}

#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
fn start_with_settings(
    state_root: &Path,
    global: &Path,
    duties: Vec<Arc<dyn Duty>>,
    opening_slot: Option<Arc<OnceLock<fleetd_bones::stack_pass::StoreOpening>>>,
    web_slots: Option<WebStackSlots>,
    settings_override: Option<Settings>,
) -> Result<Arc<Front>, String> {
    listen::check_private(state_root)?;
    let (mut settings, said) = match settings_override {
        Some(s) => (s, Vec::new()),
        None => Settings::read(global)?,
    };
    for line in said {
        say!("fleetd: settings: {line}");
    }
    fleetd_infra::lines::set_line_max(settings.ledger_line_max_bytes);
    // A gated start (listen.rs `Gate`) runs beside the front serving the socket: until its gate opens it says no
    // phase over that front's, binds no web port that front holds, and takes no dial. That front holds the identity
    // store's writer lock for its life (fleetd-seats identity/store/open.rs), so a gated start opens the store only once
    // its gate opens, waiting out that front's drain and exit.
    let gate = listen::accept_gate();
    let replaced = gate.as_ref().and_then(|_| crate::handover::Replaced::take());
    let early = match gate {
        None => Some(open_identities(state_root, global, &settings, None, None, opening_slot.as_deref(), &mut None)?),
        Some(_) => None,
    };
    let routes = Table::ledger();
    if let Some(op) = settings
        .handler_deadlines
        .keys()
        .find(|op| routes.get(op).is_none())
    {
        // A value the front's law refuses reads the default, as every refused key does (Settings::read).
        say!(
            "fleetd: settings: {}: fleetd.handler_deadlines_s: REFUSED (fleetd.handler_deadlines_s names {op}, no op of the route table); the default stands",
            global.join(crate::settings::SETTINGS_FILE).display()
        );
        settings.handler_deadlines.clear();
    }
    let meter = Arc::new(Meter::default());
    let heap = Arc::new(HeapCensus::new());
    let refusal_notice = Arc::new(crate::refusal_notice::RefusalNotice::new(
        global.to_path_buf(),
        state_root.to_path_buf(),
        state_root.join(&settings.chat_dir),
    ));
    let mut all: Vec<Arc<dyn Duty>> = vec![Arc::new(
        FrontDuty::new(
            Arc::clone(&meter),
            Arc::clone(&heap),
            global,
            state_root,
            crate::phase::own_release_root(),
            &state_root.join(&settings.chat_dir),
        )
        .with_refusal_notice(Arc::clone(&refusal_notice)),
    )];
    all.extend(duties);
    let registry = Arc::new(register(&routes, all)?);
    crate::startlog::stage("route registry");
    let stop = |e: String| { registry.stop(); e };
    let socket = listen::prepare(state_root).map_err(stop)?;
    // The seats root (`_global/seats/<seat>`) is where a seat's own folder lives (a vendor CLI's config, notes): a fresh
    // install has none, and a vendor CLI seat's start refuses when it cannot resolve it. Private like the rest.
    {
        let seats = global.join("seats");
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&seats) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(stop(format!("{}: {e}", seats.display())));
            }
        }
    }
    let (listener, made) = match listen::inherited(&socket).map_err(stop)? {
        Some(listener) => (listener, None),
        None if gate.is_some() => return Err(stop(format!(
            "{} names a gate, but no socket was passed: a gate holds a front back from a socket another front serves, and with none passed there is no such socket",
            listen::ACCEPT_GATE_ENV
        ))),
        None => (listen::bind(&socket).map_err(stop)?, listen::identity(&socket)),
    };
    let abort = |e: String| { listen::unlink_own(&socket, made); registry.stop(); e };
    let limits = AcceptLimits {
        max_connections: settings.max_connections,
        max_waits: settings.max_waits,
        conn_stack_bytes: settings.conn_stack_bytes,
        stop_budget: settings.stop_active,
        stop_drain_fraction: 1.0,
        stop_poll: settings.stop_poll,
        thread_name: "fleetd-conn".into(),
    };
    let acceptor = Acceptor::from_listener(socket.clone(), listener, made, limits);
    acceptor.keep_threads(KEPT_THREADS);
    let attempts = Arc::new(Attempts::new(settings.attempt_memo, settings.attempt_memo_timeout));
    let pager = Arc::new(Pager::new(
        settings.page_bytes,
        settings.max_response_bytes,
        settings.page_hold,
        settings.page_held_bytes,
    ));
    let recorder = Arc::new(OnceLock::new());
    let chat_dir = state_root.join(&settings.chat_dir);
    // On a handover, pre-warm the identity store via a read-only `validate_schema` BEFORE the gate (while the
    // replaced front still answers every hook) and hold the idle read-only handle open so the replaced front's close
    // skips WAL checkpointing; after the gate + `writer.lock`, the full `validate_schema` still runs unchanged
    // against pages already resident in RAM.
    #[cfg(debug_assertions)]
    let skip_prewarm = std::env::var_os(fleetd_seats::identity::store::open::TEST_SKIP_PREWARM_ENV)
        .is_some_and(|v| !v.is_empty());
    #[cfg(not(debug_assertions))]
    let skip_prewarm = false;
    let mut prewarm = if gate.is_some() && early.is_none() && !skip_prewarm {
        let handle = match fleetd_seats::identity::store::shared::prewarm(state_root) {
            Ok(handle) => handle,
            Err(e) => {
                eprintln!("fleetd: identity store pre-warm skipped, proceeding with cold open: {}", e.text());
                None
            }
        };
        crate::startlog::stage("identity store pre-warm (before handover)");
        handle
    } else {
        None
    };
    if gate.is_some() {
        if let Some(tasks) = registry
            .duties
            .iter()
            .find_map(|d| d.as_any().and_then(|any| any.downcast_ref::<fleetd_tasks::Tasks>()))
        {
            let wait = (settings.handover_arm / 2).min(Duration::from_secs(60));
            if !tasks.wait_warm(wait) {
                eprintln!(
                    "fleetd: task fold pre-warm still running after {:.1} s; proceeding with handover",
                    wait.as_secs_f64()
                );
            }
            crate::startlog::stage("task fold pre-warm (before handover)");
        }
    }
    // A front that hands over lets the store go first and serves on: this start opens it, builds the rest and answers its
    // own calls before it asks for the socket, so a store held or busy costs the callers nothing. A front of a release
    // before that says `go` at once, and the store is opened with the socket held.
    let mut accepted_at = None;
    let mut store_first = None;
    if let Some(gate) = &gate {
        let first = crate::handover::store_first(replaced.as_ref());
        let mut conn = listen::Gate::arm(gate, first).map_err(abort)?;
        if first {
            conn.expect(listen::GATE_STORE).map_err(abort)?;
            crate::startlog::stage("the front replaced let the identity store go and serves on");
            store_first = Some(conn);
        } else {
            conn.expect(listen::GATE_GO).map_err(abort)?;
            accepted_at = took_socket(state_root).map_err(abort)?;
        }
    }
    let (identities, (store_domain_id, store_epoch)) = match early {
        Some(opened) => opened,
        None => {
            let wait = if store_first.is_some() { settings.handover_arm } else { crate::handover::store_wait(settings.stop_budget + settings.stop_active) };
            // A front that still serves is never ended for the store: the handover is given up instead.
            let stuck = replaced.as_ref().filter(|_| store_first.is_none());
            open_identities(state_root, global, &settings, Some(Instant::now() + wait), stuck, opening_slot.as_deref(), &mut prewarm)
                .map_err(abort)?
        }
    };
    // domain.json follows the identity store's authority (its domain_id and writer epoch), so it is started only once the
    // store is open: for a gated start that is after its gate, when the front it replaces has let the store go.
    let domain_path = state_root.join(&settings.domain_file);
    let domain = Domain::next(&domain_path, Some((&store_domain_id, store_epoch))).map_err(abort)?;
    if store_first.is_none() {
        domain.write(&domain_path).map_err(abort)?;
    }
    let instance_id = hex_encode(&random_bytes::<CHALLENGE_BYTES>().map_err(|e| abort(format!("urandom: {e}")))?);
    let phase = Publisher::new(state_root, instance_id.clone(), domain.epoch)
        .map_err(|e| abort(format!("serve phase: {e}")))?
        .with_global(global);
    if gate.is_none() {
        phase.publish(Phase::Starting).map_err(|e| abort(format!("serve phase: {e}")))?;
    }
    meter.bind_attempts(Arc::downgrade(&attempts), global.to_path_buf());
    let product = Arc::new(fleetd_store::SettingsDuty::new(global));
    let live = LiveSources {
        op: Some(console_ops(Arc::clone(&registry), Arc::clone(&identities), &settings)),
        settings: Some(Arc::new(move |name: &str, look: &fleetd_store::settings::look::Look<'_>, cap: usize| product.console_read(name, look, cap))),
    };
    let hook_home = listen::home_from_global(global).map(Path::to_path_buf).or_else(|| {
        let resident = caller::read(std::process::id() as i32).ok()?;
        resident.fleet_home(peer::effective_uid())
    });
    let watchdog = Arc::new(Watchdog::for_manager(settings.watchdog));
    let front = Arc::new(Front {
        settings,
        state_root: state_root.to_path_buf(),
        socket,
        hook_home,
        routes,
        registry,
        identities,
        domain,
        instance_id,
        release: own_release(),
        acceptor,
        phase,
        attempts,
        bodies: Arc::default(),
        pager,
        meter,
        recorder,
        web: OnceLock::new(),
        heap,
        global: global.to_path_buf(),
        refusal_notice,
        bg_stop: Arc::new((Mutex::new(false), Condvar::new())),
        bg_threads: Mutex::new([None, None]),
        watchdog,
        warm_trims: std::sync::atomic::AtomicU64::new(0),
    });
    if let Some(mut conn) = store_first {
        let failed = |e: String| { front.registry.stop(); e };
        front.answers_its_own_calls().map_err(failed)?;
        crate::startlog::stage("own calls answered");
        conn.say(listen::GATE_SERVES).map_err(failed)?;
        conn.expect(listen::GATE_GO).map_err(failed)?;
        accepted_at = took_socket(state_root).map_err(failed)?;
        front.domain.write(&domain_path).map_err(failed)?;
    }
    match start_web_listeners(
        state_root,
        global,
        &chat_dir,
        &front.meter,
        &front.registry.duties,
        &front.identities,
        live,
        web_slots.as_ref(),
        replaced.as_ref().map(crate::handover::Replaced::pid_and_start),
    ) {
        Ok(Some(web)) => {
            let _ = front.web.set(web);
            front.set_console_page_window_s(ConsoleSettings::default().page_window_s);
        }
        Ok(None) => {}
        Err(e) => eprintln!("fleetd: web listeners not started ({e}); continuing on unix socket"),
    }
    // Ready on the start's own record before anyone can see it ready (the phase file, READY=1): a signal sent on seeing it
    // then finds the start past ready and waits for its front (lib.rs take_front).
    crate::startlog::stage("ready");
    front
        .phase
        .publish_ready(front.settings.ready_warm_wait, accepted_at)
        .map_err(|e| format!("serve phase: {e}"))?;
    crate::phase::sd_notify("READY=1");
    // Only now do the duties start what they held so the socket never waited on it (duty 5's first runs).
    front.registry.serving();
    let warming = Arc::downgrade(&front);
    let warm_stop = Arc::clone(&front.bg_stop);
    let warm_thread = std::thread::Builder::new()
        .name("fleetd-warm".into())
        .spawn(move || fleetd_infra::dutyio::fold("fleetd-warm", || Front::until_warm(&warming, &warm_stop)))
        .map_err(|e| format!("no thread to watch the duties warm: {e}"))?;
    front.bg_threads.lock().unwrap_or_else(|e| e.into_inner())[0] = Some(warm_thread);
    let census = Arc::downgrade(&front);
    let census_stop = Arc::clone(&front.bg_stop);
    let census_thread = match std::thread::Builder::new()
        .name("fleetd-heap-census".into())
        .spawn(move || Front::census_loop(&census, &census_stop))
    {
        Ok(thread) => thread,
        Err(e) => {
            front.stop_bg_threads();
            return Err(format!("no thread for the heap census: {e}"));
        }
    };
    front.bg_threads.lock().unwrap_or_else(|e| e.into_inner())[1] = Some(census_thread);
    Ok(front)
}

/// This start's gate said `go`: it alone holds the socket, and its dials queue until it serves. Say `starting` now,
/// as an activated start says it once it holds the writer lock (lib.rs), so a hook queued behind the rest of the
/// start waits it out (go/client sock.Starting) rather than reading the replaced front's `stopping` and giving up
/// at its restart wait.
#[cfg_attr(debug_assertions, allow(clippy::disallowed_methods, reason = "the front's own start words, taken out of its environment at start so no child it starts inherits them"))]
fn took_socket(state_root: &Path) -> Result<Option<f64>, String> {
    let accepted_at = crate::phase::now_unix().ok();
    crate::startlog::stage("accept gate opened");
    if let Err(e) = crate::phase::announce_start(state_root) {
        eprintln!("fleetd: start: serve phase: {e}; callers read no start until the front is built");
    }
    #[cfg(debug_assertions)]
    if let Some(why) = std::env::var_os(crate::handover::FAIL_AFTER_GO_ENV) {
        std::env::remove_var(crate::handover::FAIL_AFTER_GO_ENV);
        return Err(format!("{}: {}", crate::handover::FAIL_AFTER_GO_ENV, why.to_string_lossy()));
    }
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(crate::handover::HOLD_AFTER_GO_ENV).ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    #[cfg(debug_assertions)]
    if let Some(rel) = std::env::var_os(crate::handover::HOLD_AFTER_GO_RELEASE_ENV).filter(|v| !v.is_empty()) {
        wait_for_release_file(&state_root.join(rel), crate::handover::HOLD_AFTER_GO_RELEASE_MAX);
    }
    Ok(accepted_at)
}

/// Buffer size for the debug-only handover release waiter (holds multiple directory events).
#[cfg(debug_assertions)]
const HOLD_RELEASE_WAIT_BUF: usize = 4096;
/// Fallback poll stride if the OS refuses to open a directory waiter for the debug-only handover release gate.
#[cfg(debug_assertions)]
const HOLD_RELEASE_FALLBACK_POLL: Duration = Duration::from_millis(10);

/// Test fixture (debug builds only): hold a gated successor after `announce_start` until `path` appears or `max`
/// elapses, using a directory waiter so release wakes immediately without busy polling.
#[cfg(debug_assertions)]
fn wait_for_release_file(path: &Path, max: Duration) {
    let deadline = Instant::now() + max;
    if path.exists() {
        return;
    }
    let mut waiter = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .and_then(|dir| {
            let mut w = fleetd_infra::wait::Waiter::new(HOLD_RELEASE_WAIT_BUF).ok()?;
            w.watch_dir(dir).ok()?;
            Some(w)
        });
    while !path.exists() {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if rem.is_zero() {
            break;
        }
        let wait_failed = match waiter.as_mut() {
            Some(w) => w.wait(Some(rem)).is_err(),
            None => {
                std::thread::sleep(rem.min(HOLD_RELEASE_FALLBACK_POLL));
                false
            }
        };
        if wait_failed {
            waiter = None;
        }
    }
}

/// The identities read from the store, and the store's opening: its domain id and writer epoch.
type OpenedIdentities = (Arc<Identities>, (String, u64));

/// The calls a start answers on its own socket before it takes the seats' (`Front::answers_its_own_calls`).
const OWN_CALLS: [(&str, &str); 2] = [
    ("verb", r#"{"op":"ping"}"#),
    ("hook", r#"{"op":"hook","event":"PreToolUse","payload":{"hook_event_name":"PreToolUse","session_id":"handover-own-call","cwd":"/","tool_name":"Read","tool_input":{"file_path":"/x"}}}"#),
];

/// Open the writer store at `state_root`. A gated successor or its fallback retries a held store until its
/// deadline, on the held socket, whichever lock is held: `writer.lock` (`WRITER_LOCKED`) or the engine's own
/// (`STORAGE_BUSY`, which the store never waits on itself). A start with no front to take over from waits 5 s the
/// same way. A refusal on `writer.lock` names the process that holds it. Only the gated successor has a predecessor
/// to end at that deadline, with one extra tail to acquire the lock. `busy_until` is the later deadline of a start
/// that already has the socket and meets `STORAGE_BUSY`: `writer.lock` was its own by then, so no front holds the
/// store, and any start in its place would find the store as busy.
pub(crate) fn take_identity_store(
    state_root: &Path,
    poll: Duration,
    until: Option<Instant>,
    busy_until: Option<Instant>,
) -> Result<Arc<fleetd_seats::identity::store::shared::Shared>, String> {
    let mut none = None;
    take_identity_store_with_prewarm(state_root, poll, until, busy_until, None, &mut none)
}

pub(crate) fn take_identity_store_with_prewarm(
    state_root: &Path,
    poll: Duration,
    mut until: Option<Instant>,
    busy_until: Option<Instant>,
    mut replaced: Option<&crate::handover::Replaced>,
    prewarm: &mut Option<fleetd_seats::identity::store::open::Prewarm>,
) -> Result<Arc<fleetd_seats::identity::store::shared::Shared>, String> {
    use fleetd_seats::identity::store::{
        code::{STORAGE_BUSY, WRITER_LOCKED},
        shared,
    };
    loop {
        match shared::at_with_prewarm(state_root, prewarm) {
            Ok(store) => return Ok(store),
            Err(e) if e.code == WRITER_LOCKED || e.code == STORAGE_BUSY => {
                let until_now = if e.code == STORAGE_BUSY { until.max(busy_until) } else { until };
                if let Some(left) = until_now.map(|deadline| deadline.saturating_duration_since(Instant::now())) {
                    if !left.is_zero() {
                        std::thread::sleep(poll.min(left));
                        continue;
                    }
                }
                if replaced.take().is_some_and(crate::handover::Replaced::end_stuck) {
                    until = Some(Instant::now() + crate::handover::EXIT_TAIL);
                    continue;
                }
                let held = if e.code == WRITER_LOCKED {
                    let lock = state_root.join("writer.lock");
                    let holder = fleetd_housekeeping::shared_ff::open_file_holder(&lock, Path::new("/proc"));
                    format!(" ({}: {})", lock.display(), holder.unwrap_or_else(|| "no process this one can read has it open now".to_owned()))
                } else {
                    String::new()
                };
                return Err(format!("identity store: {}{held}", e.text()));
            }
            Err(e) => return Err(format!("identity store: {}", e.text())),
        }
    }
}

fn open_identities(
    state_root: &Path,
    global: &Path,
    settings: &Settings,
    until: Option<Instant>,
    replaced: Option<&crate::handover::Replaced>,
    opening_slot: Option<&OnceLock<fleetd_bones::stack_pass::StoreOpening>>,
    prewarm: &mut Option<fleetd_seats::identity::store::open::Prewarm>,
) -> Result<OpenedIdentities, String> {
    let busy_until = listen::gate_opened().then(|| Instant::now() + settings.handover_arm);
    let store = take_identity_store_with_prewarm(state_root, settings.stop_poll, until, busy_until, replaced, prewarm)?;
    if until.is_some() {
        crate::startlog::stage("identity store, once the front replaced let go of it");
    }
    let authority = store
        .read(|s| Ok((s.opening.domain_id.clone(), s.opening.writer_epoch.max(1) as u64)))
        .map_err(|e| format!("identity store: {}", e.text()))?;
    let warm = store
        .read(fleetd_seats::identity::store::bootstrap::is_bootstrapped)
        .map_err(|e| format!("identity store: {}", e.text()))?;
    if !warm {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let seeded = crate::auth::seed_from_legacy(state_root, &store, home.as_deref());
        if seeded > 0 {
            eprintln!("fleetd: a cold root: {seeded} standing identities imported once from the estate beside it");
        }
    }
    let keep: serde_json::Map<String, serde_json::Value> = fleetd_seats::identity::store::retire::LAND_RETENTION
        .iter()
        .map(|&(ns, n)| (ns.to_owned(), n.into()))
        .collect();
    if let Err(err) = store.retire(&serde_json::Value::Object(keep)) {
        eprintln!("fleetd: land receipt retirement did not run: {}", err.text());
    }
    let (pages, free_pages, max_pages) = store.opening_pages();
    let opening = fleetd_bones::stack_pass::StoreOpening { steps_used: 0, steps_budget: 1, pages, free_pages, max_pages };
    if let Some(slot) = opening_slot {
        let _ = slot.set(opening);
    }
    for item in fleetd_bones::stack_pass::store_items(Some(opening), 50.0, 80.0) {
        if item.state == fleetd_bones::stack_pass::LayerState::Broken { eprintln!("fleetd: {}: {}", item.item, item.reading); }
    }
    crate::startlog::stage("settings, identity seed");
    let identities = Arc::new(Identities::open(Arc::clone(&store), state_root.join(&settings.identities_file), global));
    identities.refresh();
    crate::startlog::stage("identities");
    if let AdminKey::Minted(public) = keys::ensure_admin(state_root, &store, warm)? {
        eprintln!(
            "fleetd: a cold root: minted and enrolled the administrator's key {} (public {public})",
            keys::ADMIN_KEY_FILE
        );
    }
    Ok((identities, authority))
}

impl Front {
    /// Accept until `stop` (or a listener failure) via the shared `fleetd_infra::accept::Acceptor`.
    pub fn serve(self: &Arc<Front>) -> std::io::Result<()> {
        // The watchdog's arm and keepalive ride the loop's own turns: a loop that stops turning stops them.
        let watchdog = Arc::clone(&self.watchdog);
        self.acceptor.on_turn(move |acc| watchdog.turn(acc.finished(), acc.saturated()));
        let front = Arc::clone(self);
        let full = Arc::clone(self);
        let (said, unsaid) = (std::cell::Cell::new(None::<Instant>), std::cell::Cell::new(0u64));
        self.acceptor.serve_refusing(
            move |slot, stream| {
                front.connection(&slot, stream);
            },
            move |stream| {
                drop(stream);
                full.meter.record_unanswered(
                    "accept",
                    &format!("fleetd.max_connections ({}) calls admitted", full.settings.max_connections),
                );
                unsaid.set(unsaid.get() + 1);
                if said.get().is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                    eprintln!(
                        "fleetd: {} dial(s) closed unanswered: fleetd.max_connections ({}) calls admitted",
                        unsaid.replace(0),
                        full.settings.max_connections
                    );
                    said.set(Some(Instant::now()));
                }
            },
        )
    }

    /// The service manager's watchdog this front arms from its accept loop (a reload holds it: handover.rs).
    pub fn watchdog(&self) -> &Watchdog {
        &self.watchdog
    }

    /// Seal the duties' background work to the stop's end: `budget`, past the wait for calls under way if any are.
    fn seal(&self, began: Instant, budget: Duration) {
        let wait = if self.acceptor.active() > 0 { self.settings.stop_active } else { Duration::ZERO };
        self.registry.closing(began.checked_add(budget + wait).unwrap_or(began));
    }

    /// The stop, or (`handed`) its rest once a reload gave the socket to the next front (`yield_socket`): drain what was
    /// admitted, close the recorder, stop the duties. A handed stop says nothing over the next front's phase record, frees
    /// no web port it now holds, and tells the manager nothing: the next front is its main process. Nor does it wait on its
    /// duties: the next front opens the identity store only once this process lets go of it at its exit, and answers only
    /// then, so every moment spent stopping duties is a moment no dial is answered; the process exit ends them.
    fn stop_as(&self, handed: bool, drained: impl FnOnce(Duration)) {
        self.stop_inner(handed, drained);
        if handed {
            // GO has already gone out. Admitted calls could still queue journal writes
            // until the drain above; the next process does not inherit their timer.
            if let Err(e) = fleetd_chat::rotate_flush::drain_handed_journals() {
                eprintln!("fleetd: reload: chat journal not synced at handover: {e}");
            }
        }
    }

    fn stop_inner(&self, handed: bool, drained: impl FnOnce(Duration)) {
        self.signal_bg_stop();
        if !handed {
            let _ = self.phase.publish(Phase::Stopping);
            crate::phase::sd_notify("STOPPING=1");
            self.stop_web();
            // Abort any open handover wait before draining connections so callers parked in
            // `Shared::admit()` wake with `STORE_CLOSED` instead of stalling `acceptor.stop()`.
            self.store_handed_over();
        }
        let draining = Instant::now();
        self.acceptor.stop();
        drained(draining.elapsed());
        self.join_bg_threads();
        if let Some(recorder) = self.recorder.get() {
            recorder.close();
        }
        if !handed {
            self.registry.stop();
        }
    }

    fn signal_bg_stop(&self) {
        let (lock, cv) = &*self.bg_stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }

    fn join_bg_threads(&self) {
        let threads = std::mem::take(&mut *self.bg_threads.lock().unwrap_or_else(|e| e.into_inner()));
        for thread in threads.into_iter().flatten() {
            let _ = thread.join();
        }
    }

    fn stop_bg_threads(&self) {
        self.signal_bg_stop();
        self.join_bg_threads();
    }

    fn bg_stopped(&self) -> bool {
        *self.bg_stop.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_stop(stop: &(Mutex<bool>, Condvar), timeout: Duration) -> bool {
        let (lock, cv) = stop;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    fn stop_web(&self) {
        if let Some(web) = self.web.get() {
            web.closed.store(true, Ordering::SeqCst);
            drop(web.calls.lock().unwrap_or_else(|p| p.into_inner()).take());
            web.door_state.stop();
            drop(web.lan.lock().unwrap_or_else(|p| p.into_inner()).take());
            if let Some(tailnet) = web.tailnet.lock().unwrap_or_else(|p| p.into_inner()).take() {
                tailnet.stop();
            }
            if let Some(console) = &web.console {
                console.stop();
            }
            if let Some(tls) = web.tls.lock().unwrap_or_else(|p| p.into_inner()).take() {
                tls.stop();
            }
            web.door.stop();
        }
    }

    /// A reload's half of the stop before the next front takes the socket (handover.rs): say "stopping", free the web
    /// ports for it, and leave the accept loop, so the two never accept at once. Admitted calls run on. True when the
    /// loop left inside `fleetd.stop_budget_s`.
    pub(crate) fn yield_socket(&self) -> bool {
        self.signal_bg_stop();
        let _ = self.phase.publish(Phase::Stopping);
        self.stop_web();
        let closed = self.acceptor.close(self.settings.stop_budget);
        // Seal before the successor gets GO: admitted chat waits must not ring on both fronts.
        self.seal(Instant::now(), self.settings.stop_budget);
        closed
    }

    /// Retire the identity store for handover so the successor can acquire `writer.lock` immediately without waiting
    /// out slow non-identity calls draining on this front.
    pub(crate) fn retire_identity_store(&self, within: Duration) -> bool {
        self.identities.retire_store(within)
    }

    /// Let the identity store go for a next front that takes the socket only once it holds the store; this one serves on.
    pub(crate) fn hand_store_over(&self, within: Duration) -> bool {
        self.identities.hand_store_over(within, self.settings.handover_call_wait)
    }

    /// Whether an earlier handover's store is still to come back ([`Front::take_store_back`]).
    pub(crate) fn store_is_handing(&self) -> bool {
        self.identities.store_is_handing()
    }

    /// The next front serves: the calls that waited for the store refuse, as every later one does here.
    pub(crate) fn store_handed_over(&self) {
        self.identities.store_handed_over();
    }

    /// The next front did not come: open the store again and answer the calls that waited for it. One that is still held
    /// or busy is asked again every `stop_poll` on a thread of its own, while this front serves the rest.
    pub(crate) fn take_store_back(&self) {
        if let Err(why) = self.identities.take_store_back() {
            eprintln!("fleetd: reload: the identity store is not back yet ({why}); it is asked for until it is");
            let (identities, poll) = (Arc::clone(&self.identities), self.settings.stop_poll);
            let spawned = std::thread::Builder::new().name("fleetd-store-back".into()).spawn(move || {
                while fleetd_infra::dutyio::fold("fleetd-store-back", || identities.take_store_back()).is_err() {
                    std::thread::sleep(poll);
                }
                if !identities.store_is_replaced() {
                    eprintln!("fleetd: reload: the identity store is back");
                }
            });
            if let Err(e) = spawned {
                eprintln!("fleetd: reload: no thread to take the identity store back: {e}");
            }
        }
    }

    /// Answer one verb and one hook on a socket of this front's own, through its accept loop, before it asks for the one
    /// the seats dial.
    fn answers_its_own_calls(self: &Arc<Self>) -> Result<(), String> {
        let path = self.socket.with_file_name(format!("own-{}.sock", std::process::id()));
        let s = &self.settings;
        let limits = AcceptLimits {
            max_connections: OWN_CALLS.len(),
            max_waits: OWN_CALLS.len(),
            conn_stack_bytes: s.conn_stack_bytes,
            stop_budget: s.stop_active,
            stop_drain_fraction: 1.0,
            stop_poll: s.stop_poll,
            thread_name: "fleetd-own".into(),
        };
        let acceptor = Acceptor::bind(path.clone(), limits)?;
        let mut lock_name = path.clone().into_os_string();
        lock_name.push(".bind.lock");
        let lock_path = PathBuf::from(lock_name);
        let (front, serving) = (Arc::clone(self), Arc::clone(&acceptor));
        let accept_thread = match std::thread::Builder::new()
            .name("fleetd-own-accept".into())
            .spawn(move || serving.serve_refusing(move |slot, stream| front.connection(&slot, stream), drop))
        {
            Ok(thread) => thread,
            Err(e) => {
                acceptor.stop();
                let _ = std::fs::remove_file(&lock_path);
                return Err(format!("no thread for its own calls: {e}"));
            }
        };
        let ask = |request: &str| -> Result<(), String> {
            let within = s.hello_timeout.max(s.request_timeout);
            let mut conn = fleetd_infra::accept::connect(&path).map_err(|e| e.to_string())?;
            for frame in [r#"{"op":"hello","proto":1,"client":"handover"}"#, request] {
                wire::write_frame(&mut conn, frame.as_bytes(), within).map_err(|e| e.to_string())?;
                // Not `wire::read_frame`, the server's side: it refuses a peer that closed behind its last frame, as a front does.
                conn.set_read_timeout(Some(within)).map_err(|e| e.to_string())?;
                let mut head = [0u8; 4];
                conn.read_exact(&mut head).map_err(|e| e.to_string())?;
                let mut body = Vec::new();
                (&mut conn).take(u64::from(u32::from_be_bytes(head))).read_to_end(&mut body).map_err(|e| e.to_string())?;
                let said: Map<String, Value> = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
                // A hook a front hands back is one its client answers itself: an answer, where no policy is mounted.
                let handed_back = matches!(said.get("error").and_then(Value::as_str), Some("op_not_native" | "hook_unavailable"));
                if said.get("ok") != Some(&Value::Bool(true)) && !handed_back {
                    return Err(Value::Object(said).to_string());
                }
            }
            Ok(())
        };
        let answered = OWN_CALLS.iter().try_for_each(|(name, request)| ask(request).map_err(|e| format!("this start does not answer its own {name}: {e}")));
        acceptor.stop();
        let _ = accept_thread.join();
        let _ = std::fs::remove_file(&lock_path);
        answered
    }

    /// Whether the socket was passed in (the service manager holds it), the only kind a reload hands over: a stop
    /// unlinks a socket the front bound itself.
    pub(crate) fn socket_passed(&self) -> bool {
        self.acceptor.passed()
    }

    /// Start the next front holding this one's socket as descriptor 3 (`Acceptor::spawn_holding`).
    pub(crate) fn spawn_successor(&self, cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
        self.acceptor.spawn_holding(cmd)
    }

    /// Bind and start the front recorder over `global` (recorder::Paths::for_front): every call answered from here on is written after its answer left.
    pub fn record(&self, global: &Path) -> Result<(), String> {
        let period = std::env::var("FLEETD_FRONT_RECORD_PERIOD_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map(Duration::from_millis)
            .unwrap_or(recorder::SETTINGS_S);
        let recorder = Recorder::new(recorder::Paths::for_front(global, &self.state_root), period);
        recorder.start().map_err(|e| format!("front recorder: no writer thread: {e}"))?;
        self.recorder.set(recorder).map_err(|_| "front recorder: bound twice".to_string())
    }

    /// Bound console HTTP address, when the console listener is running.
    pub fn console_addr(&self) -> Option<SocketAddr> {
        self.web.get().and_then(|w| w.console.as_ref()).map(HttpServerHandle::addr)
    }

    /// Override the console's rolling page-latency/health window for tests (default 1800 s).
    pub fn set_console_page_window_s(&self, secs: f64) {
        if let Some(c) = self.web.get().and_then(|w| w.console_app.as_ref()) {
            c.set_page_window_s(secs);
        }
    }

    /// Bound owner door HTTP address, when the owner door listener is running.
    pub fn door_addr(&self) -> Option<SocketAddr> {
        self.web.get().map(|w| w.door.addr())
    }

    /// Live in-memory front meter (exposes `FrontHealth` gauges).
    pub fn meter(&self) -> Arc<Meter> {
        Arc::clone(&self.meter)
    }

    /// Live in-memory attempts table (for oldest-running-attempt age readings).
    pub fn attempts(&self) -> Arc<Attempts> {
        Arc::clone(&self.attempts)
    }

    /// The stop that follows was asked for by `signal`: its phase record says so and stays (phase.rs `asked`).
    pub(crate) fn asked_to_stop(&self, signal: &'static str) {
        self.phase.asked(signal);
    }

    /// Stop: publish "stopping", take no new call, give admitted ones up to 20 s (`stop_active`), then unlink the socket this front made (a passed one stays the service manager's).
    pub fn stop_within(self: &Arc<Front>, budget: Duration) -> bool {
        self.stop_as_within(false, budget)
    }

    /// As `stop_within`, for a front that handed its socket over (`yield_socket`).
    pub(crate) fn finish_within(self: &Arc<Front>, budget: Duration) -> bool {
        self.stop_as_within(true, budget)
    }

    /// `budget` bounds the stop but not its wait for calls under way, which has its own (`stop_active`): the
    /// stop says how long that wait took, and the budget moves by it.
    fn stop_as_within(self: &Arc<Front>, handed: bool, budget: Duration) -> bool {
        let began = Instant::now();
        if !handed {
            self.seal(began, budget);
        }
        // `Some`: the calls under way are done, after this long; `None`: the stop is.
        let (tell, told) = mpsc::channel();
        let front = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("fleetd-stop".into())
            .spawn(move || {
                fleetd_infra::dutyio::fold("fleetd-stop", || front.stop_as(handed, |took| { let _ = tell.send(Some(took)); }));
                let _ = tell.send(None);
            });
        match spawned {
            Ok(_) => {
                let mut bound = budget + self.settings.stop_active;
                loop {
                    match told.recv_timeout(bound.saturating_sub(began.elapsed())) {
                        Ok(Some(took)) => bound = budget + took,
                        Ok(None) => return true,
                        Err(_) => return false,
                    }
                }
            }
            Err(e) => {
                // The inline fallback has no timeout. Keep its existing call drain,
                // but never add a blocking handover fsync to the signal thread.
                if handed {
                    eprintln!("fleetd: reload: no stop thread ({e}); skipping journal drain");
                }
                self.stop_inner(handed, |_| {});
                true
            }
        }
    }

    /// Whether a stop has begun.
    pub fn closing(&self) -> bool {
        self.acceptor.is_closing()
    }

    fn until_warm(front: &std::sync::Weak<Front>, stop: &(Mutex<bool>, Condvar)) {
        let until = match front.upgrade() {
            Some(this) => {
                if this.bg_stopped() || this.closing() {
                    return;
                }
                Instant::now() + this.settings.ready_warm_wait
            }
            None => return,
        };
        let mut warm = std::collections::HashSet::new();
        loop {
            let Some(this) = front.upgrade() else { return };
            if this.bg_stopped() || this.closing() {
                return;
            }
            let mut cold: Vec<u8> = Vec::new();
            for (at, duty) in this.registry.duties.iter().enumerate() {
                if warm.contains(&at) || duty.warm() {
                    warm.insert(at);
                } else {
                    cold.push(duty.number());
                }
            }
            if cold.is_empty() {
                if this.bg_stopped() || this.closing() {
                    return;
                }
                if let Err(e) = this.phase.publish_warm() {
                    eprintln!("fleetd: serve phase: warm: {e}");
                }
                if !this.bg_stopped() && !this.closing() {
                    let _ = fleetd_infra::alloc::trim();
                    this.warm_trims.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                return;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                eprintln!(
                    "fleetd: duties {cold:?} still warming past the warm wait bound ({} ms); the phase record stays unmarked",
                    this.settings.ready_warm_wait.as_millis()
                );
                if !this.bg_stopped() && !this.closing() {
                    let _ = fleetd_infra::alloc::trim();
                    this.warm_trims.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                return;
            }
            let wait = this.settings.warm_poll.min(left);
            drop(this);
            if Self::wait_stop(stop, wait) {
                return;
            }
        }
    }

    /// The heap census (crate::heap): a line at once, then one every `fleetd.heap_census_s`, each under the census
    /// settings as the host override reads now (crate::heap::Schedule), until the front stops. It holds the front only
    /// for a look or a pass, and waits on `bg_stop` so `Front::stop_within()` wakes and joins it immediately.
    fn census_loop(front: &std::sync::Weak<Front>, stop: &(Mutex<bool>, Condvar)) {
        let mut schedule = match front.upgrade() {
            Some(this) => {
                if this.bg_stopped() || this.closing() {
                    return;
                }
                crate::heap::Schedule::new(&this.global, this.settings.clone())
            }
            None => return,
        };
        loop {
            let Some(this) = front.upgrade() else { return };
            if this.bg_stopped() || this.closing() {
                return;
            }
            if let Some(s) = schedule.due(Instant::now()) {
                if this.bg_stopped() || this.closing() {
                    return;
                }
                let path = this.state_root.join(&s.heap_census_file);
                let line = fleetd_infra::dutyio::fold("fleetd-heap-census", || crate::heap::pass(&this.heap, this.release.as_deref(), &path, s.heap_census_max_bytes));
                this.meter.census_fault(crate::heap::write_error(&line));
                if let Err(e) = fleetd_infra::hand_start::bound_log(s.heap_census_max_bytes) {
                    eprintln!("fleetd: the start's log keeps growing: {e}");
                }
            }
            let poll = this.settings.stop_poll;
            drop(this);
            if Self::wait_stop(stop, poll) {
                return;
            }
        }
    }

    /// Calls admitted and not yet finished.
    pub fn active(&self) -> usize {
        self.acceptor.active()
    }

    /// One connection: hello, ack, one request, one answer, close. A frame that does not read ends it unanswered.
    fn connection(self: &Arc<Self>, slot: &Arc<AdmissionSlot>, mut stream: UnixStream) {
        let s = &self.settings;
        let peer: Peer = slot.peer();
        // Hook context comes only from a same-uid dialler's kernel peer. Another uid's process is not read.
        let credentials = match peer {
            Peer::Same => peer::peer_credentials(&stream).ok().filter(PeerCredentials::is_same_user),
            Peer::Other(_) => None,
        };
        let hello = match wire::read_frame(&mut stream, s.max_frame_bytes, s.hello_timeout) {
            Ok(hello) => hello,
            Err(e) => return self.dropped("hello", e, &stream, credentials),
        };
        let challenge = match self.hello(&hello) {
            Ok(ack) => {
                let challenge = ack["challenge"].as_str().unwrap_or_default().to_owned();
                if !self.send_hello(&mut stream, &ack) {
                    return;
                }
                challenge
            }
            Err(refusal) => {
                self.send_hello(&mut stream, &Refused::from(refusal).answer());
                return;
            }
        };
        let (mut request, request_bytes) =
            match wire::read_sized(&mut stream, s.max_frame_bytes, s.request_timeout) {
                Ok(read) => read,
                Err(e) => return self.dropped("request", e, &stream, credentials),
            };
        let began = Instant::now();
        let io_before = recorder::call_io_snapshot();
        let cpu_before = fleetd_infra::time::thread_cpu();
        let op = request.get("op").and_then(Value::as_str).map(str::to_owned);
        let auth = request.remove("auth");
        let recording = self.recorder.get().filter(|r| r.on());
        let fields = recording.map(|_| request.clone());
        let from = recording.zip(credentials).map(|(recorder, c)| recorder.sight(c.pid()));
        let caller = peer.caller(|| {
            auth.and_then(|auth| {
                fleetd_infra::dutyio::spent("conn:auth", || {
                    self.identities
                        .authenticate(&self.domain.domain_id, &challenge, &auth)
                })
            })
        });
        let mut note = CallNote::default();
        let mut answer = self
            .dispatch(slot, caller.as_deref(), credentials, request, &mut note)
            .unwrap_or_else(|refused| refused.answer());
        let mut settle = take_settle(&mut answer);
        let settle_staged = settle.is_some();
        // Serialize a signed `chat.wait` final authority check + bounded wire send against `identity.revoke` via the
        // shared lower-layer session gate, so an overlapping wait never replies ok:true after revoke commits.
        let _wait_gate = if op.as_deref() == Some("chat.wait") && answer["ok"] == Value::Bool(true) {
            if let Some(id) = caller.as_deref() {
                let gate = id
                    .session_id
                    .as_deref()
                    .zip(self.identities.state_root())
                    .map(|(sid, root)| fleetd_infra::session_gate::enter_read(root, sid));
                match self.identities.check_parked(id) {
                    crate::auth::ParkedAuth::Confirmed => {}
                    crate::auth::ParkedAuth::Unconfirmed => {
                        if let Some(token) = settle.take() {
                            if let Some(served) = self.registry.ops.get("chat.wait") {
                                served.duty.settled(&token, false);
                            }
                        }
                        answer = Refused::from(Refusal::with(
                            crate::auth::ERR_AUTHORITY_UNCONFIRMED,
                            crate::auth::native_refusal_detail(crate::auth::ERR_AUTHORITY_UNCONFIRMED),
                        ))
                        .answer();
                    }
                    crate::auth::ParkedAuth::Revoked => {
                        if let Some(token) = settle.take() {
                            if let Some(served) = self.registry.ops.get("chat.wait") {
                                served.duty.settled(&token, false);
                            }
                        }
                        // The client of a renewed key asks again with the key its file holds now.
                        answer = Refused::from(if self.identities.renewed(id) {
                            Refusal::with("authority_lost", "this seat's key was renewed while the call waited; ask again")
                        } else {
                            Refusal::with("unauthenticated", "identity revoked while waiting")
                        })
                        .answer();
                    }
                }
                gate
            } else {
                None
            }
        } else {
            None
        };
        let (delivered, abandoned, body) = self.send_body(&mut stream, &answer);
        // The call's latency is what its caller waited: request read to answer written. The settlement below runs after
        // the caller has its answer (the kept client reads one frame and goes), so it is timed apart, never in the call.
        let answered_in = began.elapsed();
        drop(_wait_gate);
        fleetd_infra::dutyio::book("conn:to-answer", None, cpu_before);
        let settle_began = settle.is_some().then(Instant::now);
        if let Some(token) = settle {
            let owner = match op.as_deref() {
                Some("hook") => Some("hook.policy"),
                other => other,
            };
            if let Some(served) = owner.and_then(|op| self.registry.ops.get(op)) {
                fleetd_infra::dutyio::spent("conn:settle", || served.duty.settled(&token, delivered));
            }
        }
        let settled_in = settle_began.map(|at| at.elapsed());
        // Taken AFTER the answer left (see above): the write of the answer itself is part of what serving cost.
        let io = recorder::CallIo::delta(io_before, recorder::call_io_snapshot());
        if let Some(route) = op.as_deref().and_then(|op| self.routes.get(op)) {
            self.meter
                .record_conn_io(note.io_op.as_deref().unwrap_or(route.op.as_str()), io);
        }
        if let (Some(recorder), Some(fields), Some(body)) = (recording, fields, body) {
            // After the answer left: one lock and a push (recorder::Recorder::offer), never a fault into the call.
            let route = op.as_deref().and_then(|op| self.routes.get(op));
            let write = note.cli_write.unwrap_or_else(|| route.is_some_and(|r| {
                let served = if r.op == WORDS_OP { self.registry.route_words(&fields).ok() } else { self.registry.ops.get(&r.op) };
                r.mutating || (r.writes_by_request && served.is_some_and(|s| s.writes(&fields)))
            }));
            recorder.offer(Offer {
                op: op.clone(),
                caller: caller.as_deref().map(|c| (c.principal_id.clone(), c.seat_id.clone())),
                from,
                body,
                request_bytes,
                write,
                waits: route.is_some_and(|r| r.waits),
                deferred: settle_staged,
                joined: note.joined,
                no_key: note.no_key,
                verb: note.verb,
                fields,
                io: Some(io),
            });
        }
        if let Some(route) = op.as_deref().and_then(|op| self.routes.get(op)) {
            if abandoned {
                // The client hung up before the answer left: its own counted row, never answered
                // or refused — distinct from a handler_deadline the client actually read. Long-poll
                // waits (`route.waits`) abandoned by their caller stay on `ops.stats` and never count
                // as unanswered calls on `/health`.
                self.meter
                    .record_abandoned(&route.op, answered_in, settled_in);
            } else {
                let refusal = answer["error"].as_str().filter(|_| answer["ok"] != true);
                let hook_answer = if delivered && route.op == "hook" {
                    use crate::meter::HookAnswer;
                    match refusal {
                        _ if answer["ok"] == true => Some(HookAnswer::Answered),
                        // The kept client's IsNativeZeroSideEffectResponse predicate. A warming front or
                        // a lost reply does not hand the request to the next front.
                        Some("op_not_native") => Some(HookAnswer::HandedBack),
                        Some("hook_unavailable") if answer["detail"].as_str().is_some_and(|s| s.starts_with("not_moved:")) => {
                            Some(HookAnswer::HandedBack)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                self.meter.record(&route.op, refusal, answer["detail"].as_str(), answered_in, settled_in, hook_answer);
                if refusal.is_some() {
                    self.meter.record_refused_caller(&route.op, caller.as_deref().map(|c| c.seat_id.as_deref().unwrap_or(&c.principal_id)));
                }
            }
        } else if abandoned {
            // A frame was read, but its op is not a bounded route-table label.
            eprintln!("fleetd: unanswered: request: the refusal could not be written");
            self.meter.record_unanswered("request", "the refusal could not be written");
        }
    }

    /// A dropped frame can look like a broken pipe to the client. Name the immediate socket peer in
    /// both diagnostics, never the frame contents or a caller identity claimed in the request.
    fn dropped(&self, phase: &str, error: FrameError, stream: &UnixStream, credentials: Option<PeerCredentials>) {
        // Another uid has no hook context. Its kernel socket metadata is diagnostic only.
        let peer = credentials.or_else(|| peer::peer_credentials(stream).ok())
            .map(|c| format!("pid={} uid={}", c.pid(), c.uid()))
            .unwrap_or_else(|| "pid=unknown uid=unknown".to_owned());
        let local = stream.local_addr().ok();
        let listener = local.as_ref().and_then(|addr| addr.as_pathname()).and_then(|path| path.file_name())
            .and_then(|name| name.to_str()).unwrap_or("unknown");
        let why = format!("{error} {peer} listener={listener}");
        match (phase, &error) {
            // A dial that sent nothing asked nothing: no call to leave unanswered.
            ("hello", FrameError::Silent) => self.meter.record_silent_dial(),
            (_, FrameError::Silent) => self.meter.record_left(phase, why.clone()),
            // Bytes that were never a call (a length prefix past the bound, a body that is not one object, a frame
            // sent before its turn) are a REFUSED CONNECTION, not an unanswered call: no op ran and no answer was
            // owed, so counting them here failed gate 2's health leg on a connection the front correctly refused.
            (_, FrameError::Length(_) | FrameError::NotAnObject | FrameError::Pipelined) => {
                self.meter.record_refused_frame(phase, &why)
            }
            _ => self.meter.record_unanswered(phase, &why),
        }
        eprintln!("fleetd: {phase} dropped: {why}");
    }

    /// Write a hello answer and count a failed write: this peer sent a real frame, not a silent dial.
    fn send_hello(&self, stream: &mut UnixStream, answer: &Value) -> bool {
        let (delivered, abandoned, _) = self.send_body(stream, answer);
        if abandoned {
            eprintln!("fleetd: unanswered: hello: the handshake answer could not be written");
            self.meter.record_unanswered("hello", "the handshake answer could not be written");
        }
        delivered
    }

    /// The bytes that were written whole (the answer, or the refusal that took an oversized one's place),
    /// for the recorder; None when nothing was. The middle flag is `abandoned`: the socket write itself failed, so
    /// the client never saw the answer (it hung up mid-flight, or the write timed out).
    fn send_body(&self, stream: &mut UnixStream, answer: &Value) -> (bool, bool, Option<Vec<u8>>) {
        let body = match wire::encode(answer, self.settings.max_response_bytes) {
            Ok(body) => body,
            Err(TooLarge(size)) => {
                let refusal = Refusal::with(
                    "response_too_large",
                    format!(
                        "the answer is {size} bytes, past the response size limit ({}); ask for less (a narrower selector) or read the surface in pages",
                        self.settings.max_response_bytes
                    ),
                );
                let body = wire::encode(
                    &Refused::from(refusal).answer(),
                    self.settings.max_response_bytes,
                )
                .expect("a refusal fits the 512-byte floor");
                let written = wire::write_frame(stream, &body, self.settings.write_timeout).is_ok();
                return (false, !written, written.then_some(body));
            }
        };
        let written = wire::write_frame(stream, &body, self.settings.write_timeout).is_ok();
        (written, !written, written.then_some(body))
    }

    fn hello(&self, hello: &Map<String, Value>) -> Result<Value, Refusal> {
        if hello.keys().any(|k| !HELLO_FIELDS.contains(&k.as_str())) {
            return Err(Refusal::new("unsupported_field"));
        }
        let client_ok = hello
            .get("client")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.is_empty());
        let proto = hello
            .get("proto")
            .filter(|p| p.is_u64() || p.is_i64())
            .and_then(Value::as_i64);
        if hello.get("op").and_then(Value::as_str) != Some("hello") || !client_ok || proto.is_none()
        {
            return Err(Refusal::new("invalid_hello"));
        }
        if proto != Some(PROTO as i64) {
            return Err(Refusal::new("unsupported_version"));
        }
        let boot_ok = hello.get("boot_id").is_none_or(Value::is_string);
        let extensions_ok = hello.get("extensions").is_none_or(Value::is_object);
        let requires = match hello.get("requires") {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|i| i.as_str())
                .collect::<Option<Vec<&str>>>(),
            Some(_) => None,
        };
        let Some(requires) = requires.filter(|_| boot_ok && extensions_ok) else {
            return Err(Refusal::new("invalid_hello"));
        };
        if requires.iter().any(|r| !EXTENSIONS.contains(r)) {
            return Err(Refusal::new("unsupported_extension"));
        }
        let challenge = hex_encode(
            &random_bytes::<CHALLENGE_BYTES>().map_err(|_| Refusal::new("internal_error"))?,
        );
        let mut ack = json!({
            "ok": true, "proto": PROTO, "server": SERVER, "min_proto": PROTO, "max_proto": PROTO,
            "instance_id": self.instance_id, "domain_id": self.domain.domain_id,
            "epoch": self.domain.epoch, "writer_epoch": self.domain.epoch,
            "schema_version": self.domain.schema_version, "state_model_floor": self.domain.state_model_floor,
            "challenge": challenge,
        });
        if let Some(release) = &self.release {
            ack["release"] = Value::from(release.as_str());
        }
        ack["max_frame_bytes"] = Value::from(self.settings.max_frame_bytes as u64);
        Ok(ack)
    }

    fn dispatch(
        self: &Arc<Self>,
        slot: &Arc<AdmissionSlot>,
        caller: Option<&Identity>,
        credentials: Option<PeerCredentials>,
        mut request: Map<String, Value>,
        note: &mut CallNote,
    ) -> Result<Value, Refused> {
        let op = match request.get("op") {
            Some(Value::String(op)) if !op.is_empty() => op.clone(),
            _ => return refuse("invalid_request"),
        };
        let route = match self.routes.get(&op) {
            Some(route) if route.kind != Kind::Handshake => route,
            _ => return refuse("unsupported_operation"),
        };
        match op.as_str() {
            "hook" => return self.hook(slot, caller, credentials, request),
            "ping" => return Ok(self.ping(&request)?),
            "page.next" => return Ok(self.next_page(caller, &request)?),
            _ => {}
        }
        let paged = match request.remove("pages") {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(_) => return refuse("invalid_request"),
        };
        // Scope writes must reach the Store for its authority check on every replay. Do not
        // also let the transport's attempt cache return an answer from an earlier authorization.
        let scope_write = matches!(op.as_str(),
            fleetd_seats::identity::store::SCOPE_ISSUE | fleetd_seats::identity::store::SCOPE_RETIRE);
        let attempt = match request.remove("attempt") {
            None => None,
            Some(_) if scope_write => return refuse("unsupported_field"),
            Some(Value::String(a)) if valid_attempt(&a) => Some(a),
            Some(_) => return refuse("invalid_request"),
        };
        if let Some(field) = request.keys().find(|k| *k != "op" && !route.fields.contains(k)) {
            // Named, so the caller drops that one flag and goes on.
            return Err(Refusal::with("unsupported_field", format!(
                "this fleetd's {op} takes no field `{field}`. Nothing changed; run it again without that flag, or with the client of the service's own release"
            )).into());
        }
        if op == "settings.cli_read"
            && caller.is_none()
            && !request.contains_key("env")
            && credentials.as_ref().is_some_and(|c| caller::same_uid_alive(c.pid(), c.uid()))
        {
            request.insert("env".into(), Value::Object(Map::new()));
        }
        if op == "refusal.notice"
            && !credentials.as_ref().is_some_and(|c| caller::same_uid_alive(c.pid(), c.uid()))
        {
            return refuse("AUTH_DENIED");
        }
        if route.authenticated && caller.is_none() {
            // Either way its journal line says the call carried no key, so nobody reads the row as a seat's.
            note.no_key = op.starts_with("settings.");
            if op != "settings.cli_read" {
                return refuse(if self.identities.confirmed() { "authentication_required" } else { "identity_snapshot_unconfirmed" });
            }
        }
        let help_words = (op == WORDS_OP)
            .then(|| fleetd_infra::duty::words(&request))
            .flatten()
            .filter(|words| fleetd_infra::argv::asks_help(words));
        let served: &Served = if op == WORDS_OP {
            note.route_words(&self.registry, &request)?
        } else {
            match self.registry.ops.get(&op) {
                Some(served) => served,
                None => return Err(not_built(route, "not_implemented")),
            }
        };
        let duty = &served.duty;
        // The kept client sends `fab release` as cli.run ["release", ...]. Only grant the
        // check budget to a parsed check, not a publish, dry run or an argv containing a stray flag.
        let timeout = if op == WORDS_OP && duty.number() == 7
            && !self.settings.handler_deadlines.contains_key(WORDS_OP)
            && is_export_check(&request)
        {
            self.settings.release_export_check_timeout
        } else {
            self.deadline(route)
        };
        let deadline = Instant::now() + timeout;
        let writes = route.mutating || (route.writes_by_request && served.writes(&request));
        note.cli_write = (op == WORDS_OP).then_some(writes);
        let held = caller.is_some_and(|caller| fleetd_seats::identity::only_reads(&caller.capabilities)) && (writes || !crate::reads_only::may_ask(&op, &request));
        if let Some(caller) = caller.filter(|_| writes || held) {
            let words = if op == WORDS_OP { fleetd_infra::duty::words(&request).unwrap_or_default() } else { Vec::new() };
            let verb = request.get("verb").and_then(Value::as_str);
            if held {
                let left = if words.is_empty() { verb.unwrap_or(&op).to_owned() } else { words.iter().take(3).cloned().collect::<Vec<_>>().join(" ") };
                let _ = fleetd_infra::friction::append(&self.global, json!({"guard": "service", "seat": caller.name.as_deref(), "session": caller.name.as_deref(), "reason": format!("reads_only.{}", note.verb.as_deref().unwrap_or(op.as_str()))}));
                return Err(Refusal::with("reads_only", fleetd_seats::identity::reads_only_refusal(&left)).into());
            }
            let helper = if fleetd_infra::outside::watched(&self.global) && !fleetd_infra::outside::admits(&op, &words, verb) {
                credentials
                    .and_then(|c| caller::env_of(c.pid(), c.uid(), |name| name == fleetd_chat::delivery::HELPER_CALL || name == fleetd_chat::delivery::HELPER_AGENT_ENV))
                    .and_then(|env| env.get(fleetd_chat::delivery::HELPER_CALL).or_else(|| env.get(fleetd_chat::delivery::HELPER_AGENT_ENV)).cloned())
                    .and_then(|v| v.as_str().map(str::to_owned).filter(|h| !h.trim().is_empty()))
            } else {
                None
            };
            let why = caller.name.as_deref().and_then(|name| fleetd_infra::outside::refused(&self.global, name, &op, &words, verb, helper.as_deref()));
            // Whatever the owner made of the check before each tool (`judge.guard_modes`): that easing opens none of these.
            if let Some(why) = why {
                let _ = fleetd_infra::friction::append(&self.global, json!({"guard": "service", "seat": caller.name.as_deref(), "session": caller.name.as_deref(), "reason": format!("asked_from_outside.{}", note.verb.as_deref().unwrap_or(op.as_str()))}));
                return Err(Refusal::with("asked_from_outside", why).into());
            }
        }
        // Direct policy calls have the same estate boundary as `hook`, but keep their routed reply shape.
        if op == "hook.policy" {
            self.bind_hook_caller(credentials, &mut request)?;
        }
        let key: Option<Key> = match (attempt, caller) {
            (Some(attempt), Some(caller)) if writes => {
                let digest = sha256_hex(&fleetd_infra::json::encode(&request).unwrap_or_default());
                Some((caller.principal_id.clone(), op.clone(), attempt, digest))
            }
            _ => None,
        };
        let names = served.duty.caller_env_filter(&request);
        if !names.is_empty() {
            if let Some(env) = credentials.and_then(|c| caller::env_of(c.pid(), c.uid(), |name| names.admits(name))) {
                request.insert("env".into(), Value::Object(env));
            }
        }
        let mut caller_row = caller.map(|c| serde_json::to_value(c).unwrap_or(Value::Null));
        if let Some(row) = caller_row.as_mut() {
            keeper_at_door(row, &op, request.get("session").and_then(Value::as_str), &self.state_root);
        }
        caller_at_door(&op, credentials.as_ref(), &mut request);
        waiter_at_door(&op, credentials, &mut request);
        // Here, with the caller and its process named: the duty says how many places its waits need.
        if route.waits {
            let call = Call { op: &op, request: &request, caller: caller_row.as_ref(), roster: &*self.identities, deadline };
            if !slot.park_within(duty.wait_places(&call)) {
                return refuse("too_many_waits");
            }
        }
        // The row this call's io lands on: a routed `cli.run` verb gets its own (`cli.run:<verb>`), every other
        // call the route's. The duty still sees the route op — only the meter key differs.
        let meter_op = note.io_op.clone().unwrap_or_else(|| op.clone());
        let run = match key {
            Some(key) => {
                let start = || {
                    self.body(
                        slot,
                        duty,
                        &op,
                        &meter_op,
                        request,
                        caller_row,
                        deadline,
                        Some(key.clone()),
                    )
                };
                let (run, started) = self.attempts.run_noted(key.clone(), note.verb.clone(), start)?;
                note.joined = !started;
                run
            }
            None => self.body(slot, duty, &op, &meter_op, request, caller_row, deadline, None)?,
        };
        let mut data = match run.wait(deadline) {
            None => return refuse("handler_deadline"),
            Some(None) => return refuse("internal_error"),
            Some(Some(answer)) => answer?,
        };
        if let Some(words) = &help_words {
            help_answer(&mut data, words);
        }
        if op == "ops.stats" {
            if let Some(sample) = data.get_mut("front_answers") {
                // These counts belong to this process, not the release selected by filesystem links.
                sample["instance_id"] = Value::from(self.instance_id.as_str());
                if let Some(release) = &self.release {
                    sample["release"] = Value::from(release.as_str());
                }
            }
            data["attempts"] = match self.attempts.oldest_running_attempt() {
                Some(oldest) => {
                    let mut row = json!({
                        "running": oldest.running,
                        "oldest_age_s": (oldest.age_s * 1000.0).round() / 1000.0,
                        "oldest_op": oldest.op,
                    });
                    if let Some(verb) = oldest.verb {
                        row["oldest_verb"] = Value::from(verb);
                    }
                    row
                }
                None => json!({"running": 0}),
            };
        }
        match (paged, &route.pages, caller, data) {
            (true, Some(member), Some(caller), Value::Object(data)) => {
                Ok(self.pager.first(&caller.principal_id, member, data)?)
            }
            (_, _, _, data) => Ok(json!({"ok": true, "data": data})),
        }
    }

    /// The deadline a route's body gets: its setting, else the table's own, else `fleetd.handler_timeout_s`.
    fn deadline(&self, route: &Route) -> Duration {
        let own = route
            .deadline_s
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(fleetd_infra::time::safe_duration_secs);
        let handler = self
            .settings
            .handler_deadlines
            .get(&route.op)
            .copied()
            .or(own)
            .unwrap_or(self.settings.handler_timeout);
        let _client_budget_ms = self
            .routes
            .client_op_deadline_ms(&route.op, handler);
        handler
    }

    /// Start a duty's body on its own thread, which holds the call's slot until it ends. A keyed body leaves its answer
    /// in the attempts memo for the tries that come after it. `op` is the route op the duty sees; `meter_op` is the
    /// ops.stats row its io lands on — the same, except a routed `cli.run` verb's own (`cli.run:<verb>`).
    #[allow(clippy::too_many_arguments)]
    fn body(
        self: &Arc<Self>,
        slot: &Arc<AdmissionSlot>,
        duty: &Arc<dyn Duty>,
        op: &str,
        meter_op: &str,
        request: Map<String, Value>,
        caller: Option<Value>,
        deadline: Instant,
        key: Option<Key>,
    ) -> Result<Arc<Run>, Refusal> {
        let run = Arc::new(Run::default());
        let (done, front, slot, duty, op, meter_op) = (
            Arc::clone(&run),
            Arc::clone(self),
            Arc::clone(slot),
            Arc::clone(duty),
            op.to_owned(),
            meter_op.to_owned(),
        );
        let fresh = std::thread::Builder::new()
            .name("fleetd-body".into())
            .stack_size(self.settings.conn_stack_bytes);
        let body: Body = Box::new(move || {
            let call = Call {
                op: &op,
                request: &request,
                caller: caller.as_ref(),
                roster: &*front.identities,
                deadline,
            };
            // Only this thread knows when the duty ended, even after a caller deadline or a panic.
            let cpu = fleetd_infra::time::thread_cpu();
            let before = recorder::body_io_start();
            let mut ended = catch_unwind(AssertUnwindSafe(|| duty.call(&call))).ok();
            let closing =
                ended.as_mut().and_then(|outcome| front.refusal_notice.handle(&op, &request, caller.as_ref(), outcome));
            let io = recorder::CallIo::delta(before, recorder::call_io_snapshot());
            let spent = fleetd_infra::time::thread_cpu().zip(cpu).map(|(now, began)| now.saturating_sub(began));
            front.meter.record_body(meter_op, io, spent);
            if let Some(key) = &key {
                front.attempts.finished(key, &ended);
            }
            let whole = ended.is_some();
            done.finish(ended);
            drop(slot);
            if let Some(closing) = closing {
                front.refusal_notice.close_asks(closing, "caller said no permission change requested");
            }
            // A body that panicked may have left its thread's own state half set: that thread takes no other.
            whole
        });
        self.bodies
            .run(body, KEPT_THREADS, fresh, |body| body())
            .map_err(|e| {
                Refusal::with(
                    "work_saturated",
                    format!(
                        "no thread for the call's body ({e}); nothing ran, retry when a call ends"
                    ),
                )
            })?;
        Ok(run)
    }

    fn bind_hook_caller(
        &self,
        credentials: Option<PeerCredentials>,
        request: &mut Map<String, Value>,
    ) -> Result<(), Refused> {
        let unread = |caller::Unreadable(why)| {
            Refused::from(Refusal::with("hook_unavailable", format!("the caller cannot be read: {why}")))
        };
        let credentials = credentials.ok_or_else(|| unread(caller::Unreadable("PermissionError")))?;
        let asker = caller::read(credentials.pid()).map_err(unread)?;
        if !self.hook_home.as_ref().is_some_and(|home| asker.is_under(home, credentials.uid())) {
            return Err(Refusal::with("hook_unavailable", "the caller is under another fleet home").into());
        }
        request.insert("env".into(), Value::Object(asker.env));
        request.insert("cwd".into(), Value::String(asker.cwd));
        request.insert("pid".into(), Value::from(credentials.pid()));
        Ok(())
    }

    fn hook(
        self: &Arc<Self>,
        slot: &Arc<AdmissionSlot>,
        caller: Option<&Identity>,
        credentials: Option<PeerCredentials>,
        request: Map<String, Value>,
    ) -> Result<Value, Refused> {
        if request
            .keys()
            .any(|k| !["op", "event", "payload", "attempt"].contains(&k.as_str()))
        {
            return refuse("unsupported_field");
        }
        let event_ok = request.get("event").is_some_and(Value::is_string);
        let payload_ok = request.get("payload").is_none_or(Value::is_object);
        let attempt_ok = request
            .get("attempt")
            .is_none_or(|a| a.as_str().is_some_and(valid_hook_attempt));
        if !(event_ok && payload_ok && attempt_ok) {
            return refuse("invalid_request");
        }
        let Some(served) = self.registry.ops.get("hook.policy") else {
            return Err(hook_unavailable());
        };
        let policy_route = self
            .routes
            .get("hook.policy")
            .ok_or_else(hook_unavailable)?;
        let deadline = Instant::now() + self.deadline(policy_route);
        let mut policy_req = Map::new();
        self.bind_hook_caller(credentials, &mut policy_req)?;
        policy_req.insert("op".into(), Value::String("hook.policy".into()));
        if let Some(ev) = request.get("event") {
            policy_req.insert("event".into(), ev.clone());
        }
        let payload = request
            .get("payload")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        policy_req.insert("payload".into(), payload);
        if let Some(attempt) = request.get("attempt") {
            policy_req.insert("attempt".into(), attempt.clone());
        }
        let caller_row = caller.map(|c| serde_json::to_value(c).unwrap_or(Value::Null));
        let run = self.body(
            slot,
            &served.duty,
            "hook.policy",
            "hook.policy",
            policy_req,
            caller_row,
            deadline,
            None,
        )?;
        let data = match run.wait(deadline) {
            None => return refuse("hook_deadline"),
            Some(None) => return refuse("internal_error"),
            Some(Some(answer)) => answer?,
        };
        let mut out = match data {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("action".into(), other);
                map
            }
        };
        out.insert("ok".into(), Value::Bool(true));
        Ok(Value::Object(out))
    }

    fn next_page(
        &self,
        caller: Option<&Identity>,
        request: &Map<String, Value>,
    ) -> Result<Value, Refusal> {
        if request.keys().any(|k| k != "op" && k != "cursor") {
            return Err(Refusal::new("unsupported_field"));
        }
        let caller = caller.ok_or_else(|| Refusal::new(if self.identities.confirmed() { "authentication_required" } else { "identity_snapshot_unconfirmed" }))?;
        let cursor = request
            .get("cursor")
            .and_then(Value::as_str)
            .ok_or_else(|| Refusal::new("invalid_request"))?;
        self.pager.next(&caller.principal_id, cursor)
    }

    fn ping(&self, request: &Map<String, Value>) -> Result<Value, Refusal> {
        let mut restart_challenge = None;
        if request.len() != 1 {
            let Some(challenge) = request.get("restart_challenge").filter(|_| request.len() == 2) else {
                return Err(Refusal::new("unsupported_field"));
            };
            let challenge = challenge.as_str().filter(|v| {
                v.len() == CHALLENGE_BYTES * 2 && v.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }).ok_or_else(|| Refusal::new("invalid_request"))?;
            restart_challenge = Some(challenge);
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as u64;
        let mut data = json!({
            "proto": PROTO, "server_time_ms": now_ms, "instance_id": self.instance_id,
            "domain_id": self.domain.domain_id, "epoch": self.domain.epoch,
        });
        if let Some(generation) = self.identities.generation() {
            data["identity_generation"] = Value::from(generation);
        }
        if let Some(challenge) = restart_challenge {
            data["restart_challenge"] = Value::from(challenge);
            if let Some(release) = &self.release {
                data["release"] = Value::from(release.as_str());
            }
        }
        Ok(json!({"ok": true, "data": data}))
    }
}

/// The token a duty staged in its answer (`fleetd_infra::duty::SETTLE`): the hook frame's answer carries it at its top,
/// a routed op's in its data. Taken out, so the caller never sees it.
fn take_settle(answer: &mut Value) -> Option<String> {
    let top = answer.as_object_mut()?;
    let token = match top.remove(SETTLE) {
        Some(token) => token,
        None => top.get_mut("data")?.as_object_mut()?.remove(SETTLE)?,
    };
    token.as_str().map(str::to_owned)
}

/// The typed refusal for a hook call with no engine behind it.
fn hook_unavailable() -> Refused {
    Refused(
        Refusal::with(
            "hook_unavailable",
            "no hook engine in this front; the gated call ran unchecked and is counted",
        ),
        None,
    )
}

fn not_built(route: &Route, reason: &'static str) -> Refused {
    let detail = format!(
        "{} belongs to duty {} ({}), which is not built in fleet 0.1 yet; nothing ran",
        route.op, route.duty, route.duty_name
    );
    Refused(Refusal::with(reason, detail), Some(route.duty))
}

fn valid_attempt(a: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex_range(a, 16, 64)
}

fn valid_hook_attempt(a: &str) -> bool {
    (1..=64).contains(&a.len())
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn help_answer(data: &mut Value, words: &[String]) {
    let Some(obj) = data.as_object() else { return };
    if obj.get("rc").and_then(Value::as_i64) != Some(2) || obj.get("not_moved").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let text = |key: &str| -> Option<Vec<String>> {
        match obj.get(key) {
            None => Some(Vec::new()),
            Some(v) => v.as_array()?.iter().map(|l| l.as_str().map(str::to_owned)).collect(),
        }
    };
    let (Some(lines), Some(notes)) = (text("lines"), text("notes")) else { return };
    *data = fleetd_infra::duty::CliAnswer { lines, notes, rc: 2 }.as_help(words).to_value();
}

fn caller_at_door(op: &str, credentials: Option<&PeerCredentials>, request: &mut Map<String, Value>) {
    let word = |at: usize| request.get("words").and_then(|w| w.get(at)).and_then(Value::as_str);
    if !matches!(op, "work.claim" | "work.release") && !(op == WORDS_OP && word(0) == Some("projects") && word(1) == Some("account-key")) {
        return;
    }
    if let Some(pid) = credentials.map(|c| c.pid()).and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0) {
        request.insert("pid".into(), Value::from(pid));
    }
}

fn waiter_at_door(op: &str, credentials: Option<PeerCredentials>, request: &mut Map<String, Value>) {
    if op != "chat.wait" {
        return;
    }
    if let Some(pid) = credentials.map(|c| c.pid()).and_then(|p| u64::try_from(p).ok()).filter(|&p| p > 0) {
        request.insert("pid".into(), Value::from(pid));
        if let Some(start) = fleetd_chat::beacons::starttime(pid, Path::new("/proc")) {
            request.insert("start".into(), Value::from(start));
        }
    }
}

fn keeper_at_door(row: &mut Value, op: &str, session: Option<&str>, state_root: &Path) {
    if op != WORDS_OP {
        return;
    }
    let (Some(session), Some(name)) = (session, row.get("name").and_then(Value::as_str).map(str::to_owned)) else { return };
    let global = match state_root.file_name().and_then(|n| n.to_str()) {
        Some(dir) if dir == listen::DEFAULT_ROOT_DIR => state_root.parent().unwrap_or(state_root),
        _ => state_root,
    };
    let named = fleetd_seats::foldswitch::as_keeper(global, &name, session);
    if named != name {
        row["name"] = Value::from(named);
    }
}


#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
