
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::json::py_repr;
pub(crate) use fleetd_infra::text::repr as py_str;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub const SETTINGS_FILE: &str = "settings.json";

pub fn until_view(values: &Map<String, Value>, now: f64) -> Map<String, Value> {
    fleetd_infra::settings_until::until_view(values, now)
}

/// The protocol's frame ceiling (client/PROTOCOL.md v1.1: MaxFrameBytes). A wire constant, not a tunable: the settings
/// below may lower the bound, never raise it.
pub const MAX_WIRE_FRAME_BYTES: u64 = 16 << 20;

pub const ATTEMPT_MEMO_CAP: usize = 256;

/// What a setting holds.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// A whole number within [min, max].
    Count { default: u64, min: u64, max: u64 },
    /// Seconds, a finite number within [min, max].
    Seconds { default: f64, min: f64, max: f64 },
    /// A fraction within [min, max].
    Fraction { default: f64, min: f64, max: f64 },
    /// A file name relative to the state root, confined beneath it.
    File { default: &'static str },
    /// Seconds per op: an object of op names to numbers within [min, max]; none named by default.
    SecondsByOp { min: f64, max: f64 },
    /// True or false.
    Bool { default: bool },
}

pub const FRONT_PIECE: &str = "fleetd.";

/// Read one settings key from `<global>/settings.json` as a trimmed non-empty string, or None.
pub fn read_setting_str(global: &std::path::Path, key: &str) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(&global.join(SETTINGS_FILE)).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Unknown or retired keys found in Fleet's and Fab's settings files (host or registered project overrides).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnreadSettings {
    pub fleet: Vec<fleetd_store::settings::products::UnreadEntry>,
    pub fab: Vec<fleetd_store::settings::products::UnreadEntry>,
}

impl UnreadSettings {
    /// Every unread entry across Fleet and Fab in deterministic product-then-key order.
    pub fn all(&self) -> Vec<fleetd_store::settings::products::UnreadEntry> {
        let mut out = Vec::with_capacity(self.fleet.len() + self.fab.len());
        out.extend_from_slice(&self.fleet);
        out.extend_from_slice(&self.fab);
        out
    }
}

/// Every key in Fleet's and Fab's settings files (host or registered project overrides) this release does not know,
/// with stored value and current status/replacement, split by product. Uses the merged shipped catalogs matching
/// `SettingsDuty::with_homes`, and never double-scans when `fab_home` aliases `global`'s own directory.
pub fn unread_entries_with_fab(global: &std::path::Path, fab_home: &std::path::Path) -> UnreadSettings {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let (fleet_cat, fab_cat) = Catalog::shipped_merged_arcs();
    let fleet = Product::fleet(global, Some(fab_home), fleet_cat);
    let fab = Product::fab(fab_home, Some(global), fab_cat);
    let same_store = fleetd_infra::fabhome::same(&fab.own_path, &fleet.own_path)
        || fleetd_infra::fabhome::same(&fab.state_root, &fleet.state_root);
    if same_store {
        return UnreadSettings {
            fleet: fleet.unread_entries(),
            fab: Vec::new(),
        };
    }
    let fleet_wants = fleet.wants_project_scan();
    let fab_wants = fab.wants_project_scan();
    if !fleet_wants && !fab_wants {
        return UnreadSettings {
            fleet: fleet.unread_entries_with_projects(Some(&[])),
            fab: fab.unread_entries_with_projects(Some(&[])),
        };
    }
    let fleet_registered = if fleet_wants {
        fleet.registered_projects()
    } else {
        Ok(None)
    };
    let fleet_slice: Option<&[String]> = match &fleet_registered {
        Ok(Some(names)) => Some(names.as_slice()),
        Ok(None) => None,
        Err(_) => Some(&[]),
    };
    let fleet_entries = if fleet_wants {
        fleet.unread_entries_with_projects(fleet_slice)
    } else {
        fleet.unread_entries_with_projects(Some(&[]))
    };
    let fab_entries = if !fab_wants {
        fab.unread_entries_with_projects(Some(&[]))
    } else if !fleet_wants {
        fab.unread_entries()
    } else {
        let fab_own = fab.own_registered_projects();
        let fab_slice: Option<&[String]> = match &fab_own {
            Ok(Some(names)) => Some(names.as_slice()),
            Ok(None) => fleet_slice,
            Err(_) => Some(&[]),
        };
        fab.unread_entries_with_projects(fab_slice)
    };
    UnreadSettings {
        fleet: fleet_entries,
        fab: fab_entries,
    }
}

/// As [`unread_entries_with_fab`], resolving Fab's home through the front's `compose.homes` rule
/// (`fleetd_store::registry_bindings::resolve_fab_home`), matching `SettingsDuty::new_at`.
pub fn unread_entries_at(global: &std::path::Path, state_root: &std::path::Path) -> UnreadSettings {
    let fab_home = fleetd_store::registry_bindings::resolve_fab_home(state_root, global);
    unread_entries_with_fab(global, &fab_home)
}

/// Every key in Fleet's and Fab's host (or registered project) settings files this release does not know, with stored
/// value and current status/replacement: an update leaves them where they are, and they change nothing.
pub fn unread_entries(global: &std::path::Path) -> Vec<fleetd_store::settings::products::UnreadEntry> {
    let fab_home = fleetd_infra::fabhome::for_global(global);
    unread_entries_with_fab(global, &fab_home).all()
}

pub fn ignored(values: &Map<String, Value>) -> Vec<String> {
    let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
    let mut keys: Vec<&String> = values
        .keys()
        .filter(|k| k.starts_with(FRONT_PIECE))
        .filter(|k| {
            SPECS.iter().all(|s| s.key != k.as_str())
                && !shipped.read_elsewhere.contains_key(k.as_str())
                && !shipped.has(k.as_str())
        })
        .collect();
    keys.sort();
    keys.into_iter()
        .map(|key| match shipped.retired_why(key.as_str()) {
            Some(why) => format!("{key}: IGNORED (retired: {why})"),
            None => format!(
                "{key}: REFUSED ({key} is not a settings key (fleet settings explain lists them)); the default stands"
            ),
        })
        .collect()
}

/// One setting: its key, kind and why it exists.
pub struct Spec {
    pub key: &'static str,
    pub kind: Kind,
    pub doc: &'static str,
}

/// Every setting the front reads.
pub const SPECS: &[Spec] = &[
    Spec {
        key: "fleetd.max_connections",
        kind: Kind::Count { default: 64, min: 1, max: 65535 },
        doc: "Calls the front holds at once. Past it a dial is closed unanswered (a hook caller reads that as unread).",
    },
    Spec {
        key: "fleetd.stop_budget_s",
        kind: Kind::Seconds { default: 5.0, min: 0.0, max: 85.0 },
        doc: "The whole stop's budget, not counting the 20 s wait for calls under way.",
    },
    Spec {
        key: "fleetd.watchdog_s",
        kind: Kind::Seconds { default: 120.0, min: 0.0, max: 3600.0 },
        doc: "The front's systemd watchdog timeout: the front arms it from its accept loop's first turn (sd_notify WATCHDOG_USEC=) and sends WATCHDOG=1 from its turns while calls are answered (none while its call pool is saturated with no call finishing since the last keepalive; a parked wait's end does not count), so a front that stops serving is restarted by systemd (Restart=on-failure). Reloads disarm the watchdog until the next front's loop arms it. 0 sends WATCHDOG_USEC=0 to disable.",
    },
    Spec {
        key: "fleetd.handler_deadlines_s",
        kind: Kind::SecondsByOp { min: 0.001, max: 3600.0 },
        doc: "A handler's own deadline, by op ({\"work.claim\": 100}), over the route table's deadline_s and the 30 s default handler timeout. An op the table does not hold refuses the start.",
    },
    Spec {
        key: "fleetd.malloc_trim_s",
        kind: Kind::Seconds { default: 60.0, min: 0.0, max: 86400.0 },
        doc: "Seconds between two trims of the front's heap (glibc malloc_trim(0)): once the arenas hold enough free bytes, free pages return to the kernel and ops.stats memory.trim reports RssAnon before and after. Re-read live before each trim; 0 disables.",
    },
    Spec {
        key: "fleetd.chat_dir",
        kind: Kind::File { default: "chat" },
        doc: "The chat store directory beneath the state root. Live, it is the link to the rooms in shared memory.",
    },
    Spec {
        key: "fleetd.heap_census_s",
        kind: Kind::Seconds { default: 300.0, min: 0.0, max: 86400.0 },
        doc: "Seconds between two heap census lines: what each call site holds by the allocator's own profile, beside glibc's mallinfo2, RssAnon and thread count, appended to heap-census.current.jsonl. Re-read live when host overrides change; 0 disables census writes while ops.stats still answers.",
    },
    Spec {
        key: "fleetd.nofile",
        kind: Kind::Count {
            default: fleetd_infra::nofile::DEFAULT_TARGET,
            min: 0,
            max: fleetd_infra::nofile::MAX_TARGET,
        },
        doc: "Soft RLIMIT_NOFILE target fleetd raises itself to at start (clamped to hard limit and macOS OPEN_MAX); spawned children restore the inherited soft limit. 0 disables raising.",
    },
    Spec {
        key: "fleetd.keep_awake",
        kind: Kind::Bool { default: false },
        doc: "macOS only: while fleetd runs, hold `caffeinate -i` so the Mac never idle-sleeps under it (a LaunchAgent install's whole point is an always-on front). The assertion is tied to fleetd's own pid, so it ends with the front however the front ends. Off ships: a Mac that should sleep still does.",
    },
    Spec {
        key: "chat.rooms_in_ram",
        kind: Kind::Bool { default: false },
        doc: "Place new Linux chat rooms in /dev/shm when the machine has room. Off by default. This chooses the location only on first setup; changing it never moves an existing chat directory or link.",
    },
];

/// The settings the front runs under, read once at start (the heap census reads its own keys again as the host override
/// changes: crate::heap::Schedule).
#[derive(Clone, Debug)]
pub struct Settings {
    pub max_connections: usize,
    pub max_frame_bytes: usize,
    pub max_response_bytes: usize,
    pub hello_timeout: Duration,
    pub request_timeout: Duration,
    pub write_timeout: Duration,
    pub conn_stack_bytes: usize,
    pub stop_budget: Duration,
    pub stop_active: Duration,
    /// The stride between checks of admitted calls during the stop drain.
    pub stop_poll: Duration,
    pub identities_file: String,
    pub domain_file: String,
    /// The chat store, relative to the state root (`fleetd.chat_dir`).
    pub chat_dir: String,
    pub max_waits: usize,
    pub handler_timeout: Duration,
    pub release_export_check_timeout: Duration,
    pub handler_deadlines: HashMap<String, Duration>,
    pub attempt_memo: usize,
    pub attempt_memo_timeout: Duration,
    /// Max age an in-flight write attempt may run before front health and the hub alarm (1800 s).
    pub attempt_age_max: Duration,
    pub page_bytes: usize,
    pub page_hold: Duration,
    pub page_held_bytes: usize,
    /// How long a reload waits for the next front to arm at its gate.
    pub handover_arm: Duration,
    /// How long a reload waits for the manager to read the next front as the main process.
    pub handover_adopt: Duration,
    pub handover_call_wait: Duration,
    /// How long a start with no front to take over from waits for a held identity store.
    pub store_lock_wait: Duration,
    /// The systemd watchdog timeout the front arms from its accept loop; zero is off (`fleetd.watchdog_s`).
    pub watchdog: Duration,
    /// How long after ready the front asks its duties whether they are warm.
    pub ready_warm_wait: Duration,
    /// The stride between two of those asks.
    pub warm_poll: Duration,
    /// Between two trims of the heap's free pages; zero trims never (`fleetd.malloc_trim_s`).
    pub malloc_trim: Duration,
    /// Between two heap census lines; zero writes none (`fleetd.heap_census_s`).
    pub heap_census: Duration,
    pub heap_census_file: String,
    /// The census file's size past which it rotates to `.1` (`fleetd.heap_census_max_bytes`).
    pub heap_census_max_bytes: u64,
    /// The longest line a ledger reader holds (fleetd_infra::lines::LINE_MAX_BYTES).
    pub ledger_line_max_bytes: usize,
    /// Soft RLIMIT_NOFILE target fleetd raises itself to at start; 0 disables (`fleetd.nofile`).
    pub nofile: u64,
    /// Hold `caffeinate -i` against idle sleep for the front's life; macOS only (`fleetd.keep_awake`).
    pub keep_awake: bool,
    /// Whether fresh Linux estates keep chat rooms in `/dev/shm` (`chat.rooms_in_ram`, default `false`).
    pub chat_rooms_in_ram: bool,
    /// The trunk keeper's git bound in seconds (`keeper_lag.git_timeout_s`, duty 5's threads git source reads it too).
    pub keeper_lag_git_timeout_s: u64,
}

/// Debug-build test seam for inlined front timing constants (matches `handover.rs`'s `#[cfg(debug_assertions)]` test fixtures).
fn test_env_secs(var: &str, default: f64) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(secs) = std::env::var(var).ok().and_then(|s| s.parse::<f64>().ok()) {
        if secs.is_finite() && secs >= 0.0 {
            return fleetd_infra::time::safe_duration_secs(secs);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = var;
    fleetd_infra::time::safe_duration_secs(default)
}

impl Settings {
    /// The settings with no file: every default.
    pub fn defaults() -> Settings {
        let (settings, refused) = Settings::from_values(&Map::new());
        debug_assert!(
            refused.is_empty(),
            "the named defaults are within their own bounds"
        );
        settings
    }

    /// Read the fleet's host override, `<global>/settings.json` (`global`: listen::global_dir_from_env, the fleet home's `_global`, or the one root an explicit `FLEETD_STATE_ROOT` names).
    pub fn load(global: &Path) -> Result<Settings, String> {
        Settings::read(global).map(|(settings, _)| settings)
    }

    /// As `load`, with what a start says about the file, one line each, naming it.
    ///
    /// The one error is a clock that does not read, which the `--until` deadlines need.
    pub fn read(global: &Path) -> Result<(Settings, Vec<String>), String> {
        let path = global.join(SETTINGS_FILE);
        let file = path.display();
        let unread = |why: String| {
            (
                Settings::defaults(),
                vec![format!("{file} {why}; the defaults stand")],
            )
        };
        let values = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) {
                Ok(Value::Object(map)) => map,
                Ok(_) => return Ok(unread("is not a JSON object".into())),
                Err(e) => return Ok(unread(format!("did not read: {e}"))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Ok(unread(format!("did not read: {e}"))),
        };
        let now = UtcTimestamp::now()
            .map(UtcTimestamp::as_unix_f64)
            .ok_or_else(|| format!("{file}: the clock does not read"))?;
        let view = until_view(&values, now);
        let (settings, refused) = Settings::from_values(&view);
        let said = refused
            .into_iter()
            .chain(ignored(&view))
            .map(|line| format!("{file}: {line}"))
            .collect();
        Ok((settings, said))
    }

    pub fn from_values(values: &Map<String, Value>) -> (Settings, Vec<String>) {
        let mut refused = Vec::new();
        let mut get = |key: &str| -> Value {
            let spec = SPECS
                .iter()
                .find(|s| s.key == key)
                .expect("a key the front reads has a spec");
            checked(spec, values.get(key)).unwrap_or_else(|why| {
                refused.push(format!("{key}: REFUSED ({why}); the default stands"));
                spec.default()
            })
        };
        let mut count = |key: &str| get(key).as_u64().expect("checked as a count");
        let max_connections = count("fleetd.max_connections") as usize;
        let max_frame_bytes = MAX_WIRE_FRAME_BYTES as usize;
        let max_response_bytes = MAX_WIRE_FRAME_BYTES as usize;
        let conn_stack_bytes: usize = 2 << 20;
        let max_waits: usize = 64;
        let attempt_memo: usize = ATTEMPT_MEMO_CAP;
        let page_bytes: usize = 1 << 20;
        let page_held_bytes: usize = 512 << 20;
        let ready_warm_wait = Duration::from_millis(240_000);
        let heap_census_max_bytes: u64 = 64 << 20;
        let ledger_line_max_bytes: usize = fleetd_infra::lines::LINE_MAX_BYTES;
        let nofile = count("fleetd.nofile");
        let keep_awake = get("fleetd.keep_awake").as_bool().expect("checked as a bool");
        let chat_rooms_in_ram = get("chat.rooms_in_ram").as_bool().expect("checked as a bool");
        const KEEPER_LAG_GIT_TIMEOUT_S: u64 = 60;
        let keeper_lag_git_timeout_s = KEEPER_LAG_GIT_TIMEOUT_S;
        let mut secs =
            |key: &str| fleetd_infra::time::safe_duration_secs(get(key).as_f64().expect("checked as seconds"));
        let hello_timeout = Duration::from_secs(2);
        let request_timeout = test_env_secs("FLEETD_TEST_REQUEST_TIMEOUT_S", 5.0);
        let write_timeout = Duration::from_secs(2);
        let stop_budget = secs("fleetd.stop_budget_s");
        let stop_active = test_env_secs("FLEETD_TEST_STOP_ACTIVE_S", 20.0);
        let stop_poll = test_env_secs("FLEETD_TEST_STOP_POLL_S", 0.02);
        let handler_timeout = test_env_secs("FLEETD_TEST_HANDLER_TIMEOUT_S", 30.0);
        let release_export_check_timeout = Duration::from_secs(55);
        let attempt_memo_timeout = Duration::from_secs(120);
        let attempt_age_max = Duration::from_secs(1800);
        let page_hold = Duration::from_secs(30);
        let warm_poll = Duration::from_millis(250);
        let malloc_trim = secs("fleetd.malloc_trim_s");
        let heap_census = secs("fleetd.heap_census_s");
        let handover_arm = test_env_secs("FLEETD_TEST_HANDOVER_ARM_S", 120.0);
        let handover_adopt = Duration::from_secs(10);
        let handover_call_wait = Duration::from_secs(30);
        let store_lock_wait = test_env_secs("FLEETD_TEST_STORE_LOCK_WAIT_S", 5.0);
        let watchdog = test_env_secs("FLEETD_TEST_WATCHDOG_S", get("fleetd.watchdog_s").as_f64().expect("checked as seconds"));
        let mut text = |key: &str| get(key).as_str().expect("checked as a file").to_owned();
        let identities_file = "identities.json".to_owned();
        let domain_file = "domain.json".to_owned();
        let chat_dir = text("fleetd.chat_dir");
        let heap_census_file = "heap-census.current.jsonl".to_owned();
        let handler_deadlines = get("fleetd.handler_deadlines_s")
            .as_object()
            .expect("checked as seconds by op")
            .iter()
            .map(|(op, s)| {
                (
                    op.clone(),
                    fleetd_infra::time::safe_duration_secs(s.as_f64().expect("checked")),
                )
            })
            .collect();
        let settings = Settings {
            max_connections,
            max_frame_bytes,
            max_response_bytes,
            hello_timeout,
            request_timeout,
            write_timeout,
            conn_stack_bytes,
            stop_budget,
            stop_active,
            stop_poll,
            identities_file,
            domain_file,
            chat_dir,
            max_waits,
            handler_timeout,
            release_export_check_timeout,
            handler_deadlines,
            attempt_memo,
            attempt_memo_timeout,
            attempt_age_max,
            page_bytes,
            page_hold,
            page_held_bytes,
            handover_arm,
            handover_adopt,
            handover_call_wait,
            store_lock_wait,
            watchdog,
            ready_warm_wait,
            warm_poll,
            malloc_trim,
            heap_census,
            heap_census_file,
            heap_census_max_bytes,
            ledger_line_max_bytes,
            nofile,
            keep_awake,
            chat_rooms_in_ram,
            keeper_lag_git_timeout_s,
        };
        (settings, refused)
    }
}

impl Spec {
    /// The value this key takes when the file names none, or names one its law refuses.
    fn default(&self) -> Value {
        match self.kind {
            Kind::Count { default, .. } => Value::from(default),
            Kind::Seconds { default, .. } | Kind::Fraction { default, .. } => Value::from(default),
            Kind::File { default } => Value::from(default),
            Kind::SecondsByOp { .. } => Value::Object(Map::new()),
            Kind::Bool { default } => Value::from(default),
        }
    }
}

fn checked(spec: &Spec, given: Option<&Value>) -> Result<Value, String> {
    let Some(v) = given else {
        return Ok(spec.default());
    };
    let key = spec.key;
    match spec.kind {
        Kind::Count { min, max, .. } => {
            let whole = match v {
                Value::Number(n) if !n.is_f64() => {
                    n.as_i64().map(i128::from).or(n.as_u64().map(i128::from))
                }
                _ => None,
            };
            let Some(n) = whole else {
                return Err(format!("{key} must be a whole number, not {}", py_repr(v)));
            };
            if n < i128::from(min) {
                Err(format!("{key} {n} is under its floor of {min}"))
            } else if n > i128::from(max) {
                Err(format!("{key} {n} is over its ceiling of {max}"))
            } else {
                Ok(Value::from(n as u64))
            }
        }
        Kind::Seconds { min, max, .. } | Kind::Fraction { min, max, .. } => {
            let Some(x) = v.as_f64().filter(|x| x.is_finite()) else {
                return Err(format!("{key} must be a finite number, not {}", py_repr(v)));
            };
            if x < min {
                Err(format!(
                    "{key} {} is under its floor of {}",
                    py_repr(v),
                    py_bound(min)
                ))
            } else if x > max {
                Err(format!(
                    "{key} {} is over its ceiling of {}",
                    py_repr(v),
                    py_bound(max)
                ))
            } else {
                Ok(Value::from(x))
            }
        }
        Kind::File { .. } => match v {
            Value::String(name) if !name.trim().is_empty() => {
                if confined(name) {
                    Ok(Value::from(name.as_str()))
                } else {
                    Err(format!(
                        "{key} {} is outside fleetd's state root: it must be a path beneath the state root, best written relative to it{}",
                        py_repr(v),
                        if key == "fleetd.chat_dir" {
                            ", because chat join confines every identity file beneath the state root and refuses any other chat dir"
                        } else {
                            ""
                        }
                    ))
                }
            }
            _ => Err(format!("{key} must be non-empty text, not {}", py_repr(v))),
        },
        Kind::Bool { .. } => match v {
            Value::Bool(b) => Ok(Value::from(*b)),
            _ => Err(format!("{key} must be true or false, not {}", py_repr(v))),
        },
        Kind::SecondsByOp { min, max } => match v {
            Value::Object(by_op)
                if by_op.values().all(|s| {
                    s.as_f64()
                        .is_some_and(|x| x.is_finite() && x >= min && x <= max)
                }) =>
            {
                Ok(v.clone())
            }
            _ => Err(format!(
                "{key} must be a map of op names to seconds from {} to {}, not {}",
                py_bound(min),
                py_bound(max),
                py_repr(v)
            )),
        },
    }
}

/// `fleetd.keep_awake`'s macOS half: `caffeinate -i -w <pid>` holds an idle-sleep assertion until `pid` exits —
/// the front's own, so the assertion ends with the front however the front ends. A missing caffeinate is said,
/// never fatal: the front still serves.
#[cfg(target_os = "macos")]
pub fn hold_awake(pid: u32) {
    match std::process::Command::new("caffeinate")
        .args(["-i", "-w", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            // Reaped on a thread of its own: caffeinate outlives nothing but the front, and a front that runs
            // for months must not leave it a zombie.
            let _ = std::thread::Builder::new()
                .name("fleetd-caffeinate".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(e) => eprintln!("fleetd: caffeinate (fleetd.keep_awake): {e}"),
    }
}

fn py_bound(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// A relative path with no `..`, no empty and no absolute part: a file beneath the state root.
fn confined(name: &str) -> bool {
    let path = Path::new(name);
    !name.is_empty()
        && path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with(doc: Value) -> (Settings, Vec<String>) {
        Settings::from_values(doc.as_object().unwrap())
    }

    #[test]
    fn defaults_match_front_spec() {
        let s = Settings::defaults();
        assert_eq!(s.max_connections, 64);
        assert_eq!(s.page_bytes, 1 << 20, "list pages default to 1 MiB, not legacy 8 MiB (divergence fleetd-page-bytes-1mib)");
        assert_eq!(s.request_timeout, Duration::from_secs(5));
        assert_eq!(s.max_frame_bytes, 16 << 20);
        assert_eq!(s.ledger_line_max_bytes, fleetd_infra::lines::LINE_MAX_BYTES);
        let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
        let missing: Vec<&str> = SPECS.iter().map(|spec| spec.key).filter(|k| !shipped.has(k)).collect();
        assert!(missing.is_empty(), "front SPECS keys missing from shipped_fleet.json: {missing:?}");
    }

    #[test]
    fn the_shipped_unit_stop_timeout_outlasts_the_front_stop() {
        let unit = fleetd_release::units::UnitsSettings::DEFAULT_RESIDENT_STOP_TIMEOUT_S;
        let s = Settings::defaults();
        let front = s.stop_active + s.stop_budget + crate::handover::EXIT_TAIL;
        assert!(Duration::from_secs(unit) > front, "TimeoutStopSec {unit} s is not past the front's {front:?} stop");
    }

    #[test]
    fn a_refused_value_reads_its_default_and_reports_reason() {
        let (s, said) = with(json!({
            "fleetd.max_connections": "many", "fleetd.stop_budget_s": 100,
            "fleetd.malloc_trim_s": true, "fleetd.chat_dir": "",
            "fleetd.nofile": 1.5,
        }));
        let defaults = Settings::defaults();
        assert_eq!(s.max_connections, defaults.max_connections);
        assert_eq!(s.stop_budget, defaults.stop_budget);
        assert_eq!(s.chat_dir, defaults.chat_dir);
        let mut said = said;
        said.sort();
        assert_eq!(said, vec![
            "fleetd.chat_dir: REFUSED (fleetd.chat_dir must be non-empty text, not ''); the default stands",
            "fleetd.malloc_trim_s: REFUSED (fleetd.malloc_trim_s must be a finite number, not True); the default stands",
            "fleetd.max_connections: REFUSED (fleetd.max_connections must be a whole number, not 'many'); the default stands",
            "fleetd.nofile: REFUSED (fleetd.nofile must be a whole number, not 1.5); the default stands",
            "fleetd.stop_budget_s: REFUSED (fleetd.stop_budget_s 100 is over its ceiling of 85); the default stands",
        ]);
        assert_eq!(
            with(json!({"fleetd.max_connections": 0})).1,
            vec!["fleetd.max_connections: REFUSED (fleetd.max_connections 0 is under its floor of 1); the default stands"]
        );
        assert_eq!(
            with(json!({"fleetd.max_connections": 70000})).1,
            vec!["fleetd.max_connections: REFUSED (fleetd.max_connections 70000 is over its ceiling of 65535); the default stands"]
        );
        assert_eq!(
            with(json!({"fleetd.chat_dir": "../elsewhere"})).1,
            vec!["fleetd.chat_dir: REFUSED (fleetd.chat_dir '../elsewhere' is outside fleetd's state root: it must be a path beneath the state root, best written relative to it, because chat join confines every identity file beneath the state root and refuses any other chat dir); the default stands"]
        );
    }

    #[test]
    fn the_watchdog_seconds_come_from_the_setting_and_zero_is_off() {
        assert!(SPECS.iter().any(|spec| spec.key == "fleetd.watchdog_s"), "the front names the key again");
        assert_eq!(with(json!({})).0.watchdog, Duration::from_secs(120), "the shipped default");
        assert_eq!(with(json!({"fleetd.watchdog_s": 7})).0.watchdog, Duration::from_secs(7), "a setting reaches the watchdog");
        assert_eq!(with(json!({"fleetd.watchdog_s": 0})).0.watchdog, Duration::ZERO, "0 is off: the rollback");
        let (s, said) = with(json!({"fleetd.watchdog_s": 3601}));
        assert_eq!(s.watchdog, Duration::from_secs(120), "a value over the ceiling reads the default");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("fleetd.watchdog_s: REFUSED"), "{said:?}");
    }

    #[test]
    fn nofile_and_malloc_trim_come_from_settings_and_zero_is_off() {
        assert!(SPECS.iter().any(|spec| spec.key == "fleetd.nofile"), "the front names fleetd.nofile");
        assert!(SPECS.iter().any(|spec| spec.key == "fleetd.malloc_trim_s"), "the front names fleetd.malloc_trim_s");
        assert_eq!(with(json!({})).0.nofile, fleetd_infra::nofile::DEFAULT_TARGET);
        assert_eq!(with(json!({"fleetd.nofile": 4096})).0.nofile, 4096);
        assert_eq!(with(json!({"fleetd.nofile": 0})).0.nofile, 0, "0 disables raising");
        let (s, said) = with(json!({"fleetd.nofile": fleetd_infra::nofile::MAX_TARGET + 1}));
        assert_eq!(s.nofile, fleetd_infra::nofile::DEFAULT_TARGET);
        assert!(said.len() == 1 && said[0].starts_with("fleetd.nofile: REFUSED"), "{said:?}");
        assert_eq!(with(json!({})).0.malloc_trim, Duration::from_secs(60));
        assert_eq!(with(json!({"fleetd.malloc_trim_s": 15})).0.malloc_trim, Duration::from_secs(15));
        assert_eq!(with(json!({"fleetd.malloc_trim_s": 0})).0.malloc_trim, Duration::ZERO, "0 trims never");
        let (s, said) = with(json!({"fleetd.malloc_trim_s": 86401}));
        assert_eq!(s.malloc_trim, Duration::from_secs(60));
        assert!(said.len() == 1 && said[0].starts_with("fleetd.malloc_trim_s: REFUSED"), "{said:?}");
    }

    #[test]
    fn keep_awake_is_a_bool_that_ships_off() {
        assert!(SPECS.iter().any(|spec| spec.key == "fleetd.keep_awake"), "the front names fleetd.keep_awake");
        assert!(!with(json!({})).0.keep_awake, "off ships: a Mac that should sleep still does");
        assert!(with(json!({"fleetd.keep_awake": true})).0.keep_awake);
        assert!(!with(json!({"fleetd.keep_awake": false})).0.keep_awake);
        let (s, said) = with(json!({"fleetd.keep_awake": 1}));
        assert!(!s.keep_awake, "1 is not a bool: the default stands");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("fleetd.keep_awake: REFUSED"), "{said:?}");
        assert!(said[0].contains("must be true or false"), "{said:?}");
    }

    #[test]
    fn chat_rooms_in_ram_ships_off_in_catalog_and_front_settings() {
        let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
        let entry = shipped.entry("chat.rooms_in_ram").expect("chat.rooms_in_ram must exist in shipped_fleet.json");
        assert_eq!(entry.get("type").and_then(fleetd_store::settings::val::Value::as_str), Some("bool"));
        assert_eq!(entry.get("default"), Some(&fleetd_store::settings::val::Value::Bool(false)));
        assert!(SPECS.iter().any(|spec| spec.key == "chat.rooms_in_ram"));
        assert!(!with(json!({})).0.chat_rooms_in_ram, "chat.rooms_in_ram defaults to false");
        assert!(with(json!({"chat.rooms_in_ram": true})).0.chat_rooms_in_ram);
        assert!(!with(json!({"chat.rooms_in_ram": false})).0.chat_rooms_in_ram);
        let (s, said) = with(json!({"chat.rooms_in_ram": "yes"}));
        assert!(!s.chat_rooms_in_ram);
        assert!(said.len() == 1 && said[0].starts_with("chat.rooms_in_ram: REFUSED"), "{said:?}");
    }

    #[test]
    fn the_front_s_own_keys_keep_their_bounds() {
        let refused = |doc: Value| !with(doc).1.is_empty();
        assert!(
            refused(json!({"fleetd.max_connections": 65536})),
            "never past the connection ceiling"
        );
        assert!(refused(json!({"fleetd.stop_budget_s": -1})));
        assert!(refused(json!({"fleetd.chat_dir": "../keys.json"})));
        assert!(refused(json!({"fleetd.chat_dir": "/etc/keys.json"})));
        assert_eq!(Settings::defaults().handler_timeout, Duration::from_secs(30));
        assert_eq!(Settings::defaults().request_timeout, Duration::from_secs(5));
        assert!(refused(
            json!({"fleetd.handler_deadlines_s": {"chat.wait": 0}})
        ));
        assert!(refused(json!({"fleetd.handler_deadlines_s": [1]})));
        assert_eq!(
            with(json!({"fleetd.handler_deadlines_s": {"work.claim": 100}}))
                .0
                .handler_deadlines["work.claim"],
            Duration::from_secs(100)
        );
        let (s, said) = with(json!({"some.other.duty": true}));
        assert_eq!(
            (s.max_connections, said.len()),
            (64, 0),
            "other duties' keys are theirs"
        );
    }

    #[test]
    fn a_front_key_nobody_reads_is_left_and_reported() {
        let doc = json!({"fleetd.max_conections": 8, "fleetd.rust_tasks": true,
                         "fleetd.hook_policy_workers": 4, "ptyhold.enabled": true});
        assert!(
            with(doc.clone()).1.is_empty(),
            "a stored key the front does not read is no refused value"
        );
        let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
        let rust_tasks_why = shipped.retired_why("fleetd.rust_tasks").expect("fleetd.rust_tasks must be in shipped retired");
        assert_eq!(
            ignored(doc.as_object().unwrap()),
            vec![
                "fleetd.hook_policy_workers: REFUSED (fleetd.hook_policy_workers is not a settings key (fleet settings explain lists them)); the default stands".to_owned(),
                "fleetd.max_conections: REFUSED (fleetd.max_conections is not a settings key (fleet settings explain lists them)); the default stands".to_owned(),
                format!("fleetd.rust_tasks: IGNORED (retired: {rust_tasks_why})"),
            ],
            "the catalog's own keys and other pieces' keys are not said"
        );
    }

    #[test]
    fn a_timed_write_reads_with_deadline_semantics() {
        let doc = json!({
            "fleetd.malloc_trim_s": 7, "fleetd.stop_budget_s": 9, "fleetd.heap_census_s": 8,
            "fleetd.max_connections": 3,
            "_settings_until": {
                "fleetd.malloc_trim_s": {"value": 7, "until": 4102444800u64, "prior": 6, "prior_present": true},
                "fleetd.stop_budget_s": {"value": 9.0, "until": 1000000000, "prior": 4, "prior_present": true},
                "fleetd.heap_census_s": {"value": 8, "until": 1000000000, "prior": null, "prior_present": false},
                "fleetd.max_connections": {"value": 99, "until": 1000000000, "prior": 1, "prior_present": true},
            },
        });
        let view = until_view(doc.as_object().unwrap(), 1_800_000_000.0);
        assert_eq!(
            view["fleetd.malloc_trim_s"],
            json!(7),
            "live until 2100"
        );
        assert_eq!(
            view["fleetd.stop_budget_s"],
            json!(4),
            "expired: the prior, 9.0 matching 9"
        );
        assert!(
            !view.contains_key("fleetd.heap_census_s"),
            "expired with no prior: absent"
        );
        assert_eq!(
            view["fleetd.max_connections"],
            json!(3),
            "a record for another value is not this write's"
        );
        let (s, _) = Settings::from_values(&view);
        assert_eq!(s.stop_budget, Duration::from_secs(4));
        assert_eq!(s.heap_census, Settings::defaults().heap_census);
    }

    #[test]
    fn until_view_accepts_iso_string_deadlines_and_was_priors() {
        let doc = json!({
            "fleetd.malloc_trim_s": 7,
            "fleetd.stop_budget_s": 9,
            "fleetd.heap_census_s": 8,
            "fleetd.max_connections": 3,
            "_settings_until": {
                "fleetd.malloc_trim_s": {"value": 7, "until": "2099-01-01T00:00:00Z", "was": 6},
                "fleetd.stop_budget_s": {"value": 9.0, "until": "2020-01-01T00:00:00Z", "was": 4},
                "fleetd.heap_census_s": {"value": 8, "until": "2020-01-01T00:00:00Z", "was": null},
                "fleetd.max_connections": {"value": 3, "until": "2020-01-01T00:00:00Z", "prior": 12, "prior_present": true},
            },
        });
        let view = until_view(doc.as_object().unwrap(), 1_800_000_000.0);
        assert_eq!(view["fleetd.malloc_trim_s"], json!(7), "live ISO deadline holds value");
        assert_eq!(view["fleetd.stop_budget_s"], json!(4), "expired ISO deadline restores `was`");
        assert!(!view.contains_key("fleetd.heap_census_s"), "expired ISO deadline with `was: null` clears override");
        assert_eq!(view["fleetd.max_connections"], json!(12), "expired ISO deadline with `prior_present: true` restores `prior`");
    }

    #[test]
    fn heap_census_keys_are_accepted_and_not_refused() {
        let doc = json!({
            "fleetd.heap_census_s": 120,
        });
        let map = doc.as_object().unwrap();
        let (_, refused) = Settings::from_values(map);
        assert!(refused.is_empty(), "valid heap census settings must not be refused: {refused:?}");
        let ign = ignored(map);
        assert!(ign.is_empty(), "heap census settings must be recognized by SPECS, not refused as unknown: {ign:?}");
    }

    /// The trunk keeper's git timeout is inlined at its shipped 60 s default.
    #[test]
    fn the_keeper_lag_git_timeout_defaults_to_60() {
        assert_eq!(Settings::defaults().keeper_lag_git_timeout_s, 60);
    }

    #[test]
    fn settings_read_refuses_symlinked_settings_json() {
        let base = std::env::temp_dir().join(format!("g5-front-settings-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real_global = base.join("real");
        let link_global = base.join("linked");
        std::fs::create_dir_all(&real_global).unwrap();
        std::fs::create_dir_all(&link_global).unwrap();
        let outside = base.join("outside.json");
        std::fs::write(&outside, r#"{"fleetd.max_connections": 777}"#).unwrap();

        // Positive control: regular settings.json applies override.
        std::fs::copy(&outside, real_global.join(SETTINGS_FILE)).unwrap();
        let (reg, reg_said) = Settings::read(&real_global).unwrap();
        assert_eq!(reg.max_connections, 777);
        assert!(reg_said.is_empty(), "regular settings.json should read cleanly: {reg_said:?}");

        // Symlinked settings.json must not be followed; defaults stand and a read error is reported.
        std::os::unix::fs::symlink(&outside, link_global.join(SETTINGS_FILE)).unwrap();
        let (linked, linked_said) = Settings::read(&link_global).unwrap();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(
            linked.max_connections,
            Settings::defaults().max_connections,
            "Settings::read followed symlinked settings.json"
        );
        assert!(
            linked_said.iter().any(|l| l.contains("did not read")),
            "Settings::read must report refusal on symlinked settings.json: {linked_said:?}"
        );
    }
}
