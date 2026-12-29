
use crate::agreement;
use crate::names;
use crate::post;
use crate::postop::{Caller, Poster};
use crate::read::list_room_names;
use crate::roster;
use crate::rotate_flush;
use crate::types::FlushReport;
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore};
use crate::wait::WakePlane;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const FLUSH_WHO: &str = "chat-durability";
pub const INTERVAL_KEY: &str = "chat.log_flush_interval_s";
pub const AUTO_RESTORE_MAX_ATTEMPTS: i64 = 3;
const LOG_FLUSH_FIRST_S: f64 = 120.0;
const BOOT_RESTORE_FIRST_S: f64 = 0.0;
const SIGNING_LEASE_MAX_MS: u64 = 60_000;

/// Bounded hold/alarm delivery reservation lease in ms.
/// Finite positive `FLEET_CHAT_SIGNING_DELIVERY_LEASE_S` env takes precedence when provided.
pub(crate) fn signing_delivery_lease_ms(_settings: &Settings, env_override: Option<&str>) -> u64 {
    if let Some(secs) = env_override
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
    {
        return ((secs * 1000.0).round() as u64).max(1);
    }
    SIGNING_LEASE_MAX_MS
}
pub const FLOOR_S: f64 = 60.0;
const FLUSH_ALERT_STREAK: i64 = 2;
const HEALTH: &str = ".state/chat-flush-health.json";
const INTEGRATOR_SUFFIX: &str = "-integrator";

pub fn dur(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    for (cut, div, unit) in [(120i64, 1i64, "s"), (7200, 60, "m"), (172800, 3600, "h")] {
        if s < cut {
            return format!("{}{}", s / div, unit);
        }
    }
    format!("{}d", s / 86400)
}

fn s_suffix(n: i64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// How many refused rooms a flush's reason names, and how many characters of each room's own reason it keeps.
const REFUSED_NAMED: usize = 3;
const REFUSED_REASON_CHARS: usize = 120;

/// The refused rooms with each one's reason (`dm-x: DM redirect cycle: dm-x`), the first [`REFUSED_NAMED`] by name with a "+N more" tail, each reason cut to [`REFUSED_REASON_CHARS`] on one line.
pub fn refused_rooms(quarantined: &BTreeMap<String, String>) -> String {
    let mut out = quarantined
        .iter()
        .take(REFUSED_NAMED)
        .map(|(room, why)| {
            let why: String = fleetd_infra::text::dsan(why).split_whitespace().collect::<Vec<_>>().join(" ");
            let cut: String = why.chars().take(REFUSED_REASON_CHARS).collect();
            let more = if cut.len() < why.len() { "…" } else { "" };
            if cut.is_empty() { room.clone() } else { format!("{room}: {cut}{more}") }
        })
        .collect::<Vec<_>>()
        .join("; ");
    if quarantined.len() > REFUSED_NAMED {
        out.push_str(&format!(" +{} more", quarantined.len() - REFUSED_NAMED));
    }
    out
}

pub fn flush_outcome(appended: Option<i64>, error: Option<&str>, report: &Map<String, Value>) -> (String, String) {
    if let Some(e) = error {
        return ("failed".into(), format!("log-flush raised: {}", if e.is_empty() { "error" } else { e }));
    }
    if let Some(n) = appended {
        if n < 0 {
            let why = report.get("isolated").and_then(Value::as_str).unwrap_or("disabled");
            return ("off".into(), format!("log-flush refused: {why}"));
        }
    }
    if let Some(down) = report.get("lifecycle_down").and_then(Value::as_str).filter(|d| !d.is_empty()) {
        return ("failed".into(), format!("meld lifecycle leg DOWN ({down}) — no meld room can be mirrored while it is"));
    }
    let quarantined: BTreeMap<String, String> = report
        .get("quarantined")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(room, why)| (room.clone(), why.as_str().unwrap_or("").to_owned())).collect())
        .unwrap_or_default();
    let flushed = report.get("flushed_rooms").and_then(Value::as_i64).unwrap_or(0);
    if !quarantined.is_empty() && flushed == 0 {
        return (
            "failed".into(),
            format!(
                "all {} room{} refused ({}) — nothing reached disk",
                quarantined.len(),
                s_suffix(quarantined.len() as i64),
                refused_rooms(&quarantined)
            ),
        );
    }
    if !quarantined.is_empty() {
        let stranded = report.get("stranded_rows").and_then(Value::as_i64).unwrap_or(0);
        return (
            "degraded".into(),
            format!(
                "{} room{} refused ({}) — {} row{} stranded in RAM",
                quarantined.len(),
                s_suffix(quarantined.len() as i64),
                refused_rooms(&quarantined),
                stranded,
                s_suffix(stranded)
            ),
        );
    }
    if let Some(why) = report.get("flush_state_unlocked").and_then(Value::as_str).filter(|w| !w.is_empty()) {
        return (
            "degraded".into(),
            format!("flush-state lock unavailable ({why}) — marks written UNLOCKED, a concurrent writer can roll one back"),
        );
    }
    ("ok".into(), String::new())
}

pub fn flush_alert_text(st: &Map<String, Value>, now: f64, chat_dir: &Path) -> String {
    let since = st.get("since").and_then(Value::as_f64);
    let streak = st.get("streak").and_then(Value::as_i64).unwrap_or(0);
    let stranded = st.get("stranded_rows").and_then(Value::as_i64).unwrap_or(0);
    let at_risk = if stranded > 0 {
        format!(" {stranded} row{} stranded in RAM RIGHT NOW.", s_suffix(stranded))
    } else {
        String::new()
    };
    let age = since.map(|s| dur(now - s)).unwrap_or_else(|| "?".into());
    format!(
        "CHAT DURABILITY FAILING: log-flush has failed {} consecutive run{} over {}. {}.{} Chat lives in RAM ({}) and the \
         journal is its ONLY durable copy, so whatever it cannot flush dies with the machine. `fleet chat log-flush` shows \
         the refusal, `fleet doctor` shows how far behind the journal is.",
        streak,
        s_suffix(streak),
        age,
        st.get("reason").and_then(Value::as_str).unwrap_or("no reason recorded"),
        at_risk,
        chat_dir.display()
    )
}

pub fn flush_watchdog(
    appended: Option<i64>,
    report: &Map<String, Value>,
    health_path: &Path,
    deliver: &dyn Fn(&str, &str) -> bool,
    error: Option<&str>,
    now: f64,
    chat_dir: &Path,
) -> Map<String, Value> {
    let (state, raw_reason) = flush_outcome(appended, error, report);
    let settings_root = chat_dir.parent().unwrap_or(chat_dir);
    let reason = crate::names::safe_reason(&crate::settings::Settings::new(settings_root), &raw_reason);
    if state == "off" {
        let mut out = Map::new();
        out.insert("state".into(), json!(state));
        out.insert("reason".into(), json!(reason));
        out.insert("streak".into(), json!(0));
        out.insert("fired".into(), json!(false));
        out.insert("delivered".into(), json!(false));
        out.insert("recovered".into(), json!(false));
        return out;
    }
    let prior: Map<String, Value> = fleetd_infra::fs::read_regular(health_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let prior_streak = prior.get("streak").and_then(Value::as_i64).unwrap_or(0);
    let prior_alerted = prior.get("alerted_streak").and_then(Value::as_i64).unwrap_or(0);
    let prior_alerted_state = prior.get("alerted_state").and_then(Value::as_str).map(str::to_string);

    let mut st = Map::new();
    if state == "ok" {
        st.insert("state".into(), json!("ok"));
        st.insert("streak".into(), json!(0));
        st.insert("reason".into(), json!(""));
        st.insert("last_ok".into(), json!(now));
        st.insert("since".into(), Value::Null);
        st.insert("alerted_streak".into(), json!(0));
        st.insert("alerted_state".into(), Value::Null);
        st.insert("quarantined".into(), json!([]));
        st.insert("stranded_rows".into(), json!(0));
    } else {
        st.insert("state".into(), json!(state));
        st.insert("streak".into(), json!(prior_streak + 1));
        st.insert("reason".into(), json!(reason));
        st.insert("since".into(), prior.get("since").cloned().unwrap_or(json!(now)));
        st.insert("alerted_streak".into(), json!(prior_alerted));
        st.insert(
            "quarantined".into(),
            json!(report
                .get("quarantined")
                .and_then(Value::as_object)
                .map(|m| {
                    let mut v: Vec<String> = m.keys().cloned().collect();
                    v.sort();
                    v
                })
                .unwrap_or_default()),
        );
        st.insert("stranded_rows".into(), json!(report.get("stranded_rows").and_then(Value::as_i64).unwrap_or(0)));
    }
    st.insert("last_run".into(), json!(now));
    let streak = st.get("streak").and_then(Value::as_i64).unwrap_or(0);
    let worsened = state == "failed" && !matches!(prior_alerted_state.as_deref(), None | Some("failed"));
    let fired = streak >= FLUSH_ALERT_STREAK && (worsened || streak >= FLUSH_ALERT_STREAK.max(prior_alerted.saturating_mul(2)));
    let recovered = state == "ok" && prior_alerted > 0;
    let mut delivered = false;
    if fired {
        delivered = deliver(&flush_alert_text(&st, now, chat_dir), FLUSH_WHO);
        if delivered {
            st.insert("alerted_streak".into(), json!(streak));
            st.insert("alerted_state".into(), json!(state));
            st.insert("alerted_at".into(), json!(now));
        }
    }
    if recovered {
        let n = if prior_streak > 0 { prior_streak } else { prior_alerted };
        delivered = deliver(
            &format!(
                "CHAT DURABILITY RESTORED: log-flush succeeded again after {} consecutive failure{}. The rows that were in RAM \
                 only are on disk.",
                n,
                s_suffix(n)
            ),
            FLUSH_WHO,
        );
    }
    if let Some(parent) = health_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = crate::store::atomic_write(health_path, &serde_json::to_vec(&st).unwrap_or_default());
    let mut out = Map::new();
    out.insert("state".into(), json!(state));
    out.insert("reason".into(), json!(reason));
    out.insert("streak".into(), json!(streak));
    out.insert("fired".into(), json!(fired));
    out.insert("delivered".into(), json!(delivered));
    out.insert("recovered".into(), json!(recovered));
    out
}

pub fn integrator_seat(store: &ChatStore, settings: &Settings) -> (Option<String>, String) {
    let (rows, failed) = roster::roster_checked(store);
    let want = settings
        .foreign("seats.integrator_seat")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
        .trim()
        .to_string();
    if failed {
        return (
            None,
            format!("roster unreadable, so {want:?} cannot be confirmed live — refusing to name an unverified integrator"),
        );
    }
    if rows.get(&want).is_some_and(Value::is_object) {
        return (Some(want), String::new());
    }
    let live: Vec<String> = rows
        .iter()
        .filter(|(n, r)| n.ends_with(INTEGRATOR_SUFFIX) && r.is_object())
        .map(|(n, _)| n.clone())
        .collect();
    if live.len() == 1 {
        return (live.into_iter().next(), String::new());
    }
    (
        None,
        format!(
            "integrator seat {want:?} does not resolve in the roster ({} candidate(s) ending {INTEGRATOR_SUFFIX}: {}) — set \
             FLEET_INTEGRATOR_SEAT or fix the roster row",
            live.len(),
            if live.is_empty() { "none".into() } else { live.join(", ") }
        ),
    )
}

pub fn deliver(store: &ChatStore, settings: &Settings, wake: &WakePlane, text: &str, who: &str, key: Option<&str>) -> bool {
    let (to, _why) = match fleetd_seats::realms::keeper_of(store.fleet_global(), None, &[fleetd_seats::here!()]) {
        Some(seat) => (Some(seat), String::new()),
        None => integrator_seat(store, settings),
    };
    let mut membership = "ABSENT".to_string();
    if let Some(ref seat) = to {
        let poster = Poster::new(store, settings, wake, Caller { name: who.to_string(), public_key_hex: String::new(), principal_id: None, project_id: None });
        membership = poster.membership(seat);
    }
    if to.is_some() && membership != "ABSENT" {
        if let Some(ref seat) = to {
            if let Some(canon) = names::canonical(seat) {
                let seed = agreement::load_machine_seed(store).ok().flatten();
                let lane = store.resolve_dm_target(&dm_room(&canon)).unwrap_or_else(|_| dm_room(&canon));
                let addressed = crate::store::address_dm_text(&canon, text);
                if post::machine_row(store, &lane, who, &addressed, seed.as_ref(), key).is_ok() && membership == "JOINED" {
                    return true;
                }
            }
        }
    }
    let body = match &to {
        Some(seat) => format!("@{} {}", seat, text),
        None => text.to_string(),
    };
    let room = "alerts";
    let seed = agreement::load_machine_seed(store).ok().flatten();
    post::machine_row(store, room, who, &body, seed.as_ref(), key).is_ok()
}

fn flush_report(rep: &FlushReport) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("flushed_rooms".into(), json!(rep.rooms_ok));
    m.insert("rows_flushed".into(), json!(rep.rows_flushed));
    m.insert("journal_file".into(), json!(rep.journal_file));
    if let Some(why) = &rep.isolated {
        m.insert("isolated".into(), json!(why));
    }
    if !rep.quarantined.is_empty() {
        m.insert("quarantined".into(), json!(rep.quarantined));
        m.insert("stranded_rows".into(), json!(rep.stranded_rows));
    }
    m
}

/// Returns `Ok((expired_rows, cut_byte))` where `cut_byte` is an exact byte offset (or conservative
/// upper bound when blank/unparseable lines precede the cut) for the prefix that `window_retention`
/// could drop. When `expired_rows == 0` or `cut_byte < chat.room_window_min_drop_bytes`, the sweep
/// skips both `read_room_all` and `window_retention`, reading only the small aged prefix (typically
/// tens to hundreds of KiB) instead of reading the entire multi-MB room twice on every flush pass.
fn expired_prefix(path: &Path, floor: f64, stop_at_bytes: u64) -> Result<(usize, u64), String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e.to_string()),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Ok((0, 0));
    }
    let mut expired_rows = 0usize;
    let mut cut_byte = 0u64;
    let mut lines = fleetd_infra::lines::Lines::new(&file, 0);
    while let Some(line) = lines.next_line().map_err(|e| e.to_string())? {
        let long = if line.over_long {
            match fleetd_infra::lines::read_span(&file, line.at, line.len) {
                Ok(bytes) => Some(bytes),
                Err(_) => continue,
            }
        } else {
            None
        };
        let raw = long
            .as_deref()
            .map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(raw) {
            if let Ok(row) = serde_json::from_str::<crate::types::ChatRow>(text) {
                let older = crate::meld::meeting::row_time(Some(row.ts.as_str()))
                    .map(|e| (e as f64) < floor)
                    .unwrap_or(false);
                if older {
                    expired_rows += 1;
                    cut_byte = line.at.saturating_add(line.len);
                    if cut_byte >= stop_at_bytes {
                        break;
                    }
                    continue;
                }
                // First in-window (or unparseable-timestamp) row ends the cut prefix.
                break;
            }
        }
    }
    Ok((expired_rows, cut_byte))
}

fn room_window_sweep(
    store: &ChatStore,
    settings: &Settings,
    now: f64,
    quarantined: &BTreeMap<String, String>,
) -> Result<(usize, usize, Vec<String>), String> {
    let window_s = store.room_window_s;
    if window_s <= 0.0 {
        return Ok((0, 0, Vec::new()));
    }
    let cap = settings.usize("chat.room_size_cap_bytes") as u64;
    let min_drop = store.room_window_min_drop_bytes;
    let floor = now - window_s;
    let mut looked = 0usize;
    let mut cut = 0usize;
    let mut torn_notes = Vec::new();
    let rooms = list_room_names(store, true).map_err(|e| e.to_string())?;
    for room in rooms {
        if let Some(why) = quarantined.get(&room) {
            // A room quarantined only for torn/undecodable lines can still be trimmed by
            // `window_retention_before`, which sets torn lines in its cut prefix aside whole in
            // `<room>.torn` so the pass itself clears the blockage without manual repair.
            if !why.starts_with("torn rows:") && !why.starts_with("undecodable lines:") {
                continue;
            }
        }
        let path = store.room_path(&room);
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size < cap || crate::meld::standing::is_standing_room(&slug(&room)) {
            continue;
        }
        // Stream only the aged prefix: when no rows are older than `floor` OR the aged prefix is
        // still below `effective_min_drop` (at least `size / 16` for large active rooms when
        // `min_drop > 0`, capping rewrite amplification to <= 16x), skip the full-file retention cut.
        let effective_min_drop = if min_drop == 0 { 0 } else { min_drop.max(size / 16) };
        let (expired_rows, cut_byte) = match expired_prefix(&path, floor, effective_min_drop.max(1)) {
            Ok(got) => got,
            Err(_) => continue,
        };
        looked += 1;
        if expired_rows == 0 || cut_byte < effective_min_drop {
            continue;
        }
        if let Ok(rep) = rotate_flush::window_retention_before(store, &room, floor) {
            if rep.dropped_rows > 0 {
                cut += 1;
            }
            if rep.torn_quarantined > 0 {
                if let Some(tp) = rep.torn_path {
                    torn_notes.push(format!(
                        "fleet chat: quarantined {} torn line{} from {} -> {}",
                        rep.torn_quarantined,
                        s_suffix(rep.torn_quarantined as i64),
                        room,
                        tp
                    ));
                }
            }
        }
    }
    Ok((cut, looked, torn_notes))
}

/// Set aside torn/undecodable lines in any quarantined room that `room_window_sweep` did not clear
/// (rooms under `chat.room_size_cap_bytes`, standing rooms, `chat.room_window_s <= 0`, or tears
/// standing inside the kept/in-window region). Zero work when `quarantined` is empty.
fn torn_quarantine_sweep(
    store: &ChatStore,
    quarantined: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut notes = Vec::new();
    for (room, why) in quarantined {
        if !why.starts_with("torn rows:") && !why.starts_with("undecodable lines:") {
            continue;
        }
        match rotate_flush::quarantine_room_torn_lines(store, room) {
            Ok(rep) if rep.torn_quarantined > 0 => {
                if let Some(tp) = rep.torn_path {
                    notes.push(format!(
                        "fleet chat: quarantined {} torn line{} from {} -> {}",
                        rep.torn_quarantined,
                        s_suffix(rep.torn_quarantined as i64),
                        room,
                        tp
                    ));
                }
            }
            Ok(_) => {}
            Err(e) => notes.push(format!(
                "fleet chat: torn-line quarantine refused on {room} — {e}"
            )),
        }
    }
    notes
}

/// What one pass produced, for the body's outcome and for `fleet chat log-flush`'s notes.
#[derive(Debug, Default)]
pub struct PassOut {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i64,
    pub state: String,
    /// This boot's restore was owed and did not finish: the body counts the attempt and the next pass tries again.
    pub restore_pending: bool,
    /// Rows the boot restore put back (0 when none was owed).
    pub rows_restored: usize,
    /// Rows this pass journaled.
    pub rows_flushed: usize,
    /// Rooms whose RAM file `room_window_sweep` trimmed this pass.
    pub rooms_cut: usize,
}

pub struct Pass<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
    pub wake: &'a WakePlane,
    pub global_dir: &'a Path,
    lock: Mutex<()>,
    restore_bound: bool,
    restore_attempts: i64,
}

impl<'a> Pass<'a> {
    pub fn new(store: &'a ChatStore, settings: &'a Settings, wake: &'a WakePlane, global_dir: &'a Path) -> Self {
        Self { store, settings, wake, global_dir, lock: Mutex::new(()), restore_bound: false, restore_attempts: 0 }
    }

    /// Bind the boot restore (`bound`), with the failed attempts this boot already spent.
    pub fn with_restore(mut self, bound: bool, attempts: i64) -> Self {
        self.restore_bound = bound;
        self.restore_attempts = attempts;
        self
    }

    pub fn restore_owed(&self) -> bool {
        self.restore_bound && !self.store.restored_sentinel().exists()
    }

    pub fn health_path(&self) -> PathBuf {
        self.global_dir.join(HEALTH)
    }

    pub fn run(&self, now: f64) -> PassOut {
        let _one = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.run_locked(now)
    }

    fn run_locked(&self, now: f64) -> PassOut {
        let mut out = PassOut::default();
        let mut report = Map::new();
        let health_path = self.health_path();
        let _lease_ms = signing_delivery_lease_ms(
            self.settings,
            std::env::var("FLEET_CHAT_SIGNING_DELIVERY_LEASE_S").ok().as_deref(),
        );
        let deliver = |t: &str, w: &str| deliver(self.store, self.settings, self.wake, t, w, None);
        let chat_dir = self.store.chat_dir.clone();

        if self.restore_owed() {
            let attempt = self.restore_attempts + 1;
            let max = AUTO_RESTORE_MAX_ATTEMPTS;
            let refused = match fleetd_bones::clock::note_spent("boot_restore", || rotate_flush::restore_journal(self.store)) {
                Ok(r) if !r.rooms_lock_refused.is_empty() => Err(format!(
                    "room lock unavailable on {} — {} room{} NOT restored",
                    r.rooms_lock_refused.join(", "),
                    r.rooms_lock_refused.len(),
                    s_suffix(r.rooms_lock_refused.len() as i64)
                )),
                Ok(r) => Ok(r),
                Err(e) => Err(e.to_string()),
            };
            match refused {
                Err(why) if attempt < max => {
                    out.notes.push(format!("fleet chat: boot restore pending (attempt {attempt}/{max}): {why}"));
                    out.rc = 1;
                    out.state = "failed".into();
                    out.restore_pending = true;
                    return out;
                }
                Err(why) => {
                    let err = format!("boot restore refused after {attempt} attempts: {why}");
                    // Never fall through to log_flush on a failed boot restore (flushing an empty wiped bus would
                    // overwrite the failed health streak back to ok and hide the refusal) and alert immediately.
                    fleetd_bones::clock::note_spent("flush_watchdog", || {
                        flush_watchdog(None, &report, &health_path, &deliver, Some(&err), now, &chat_dir)
                    });
                    let _ = deliver(
                        &format!(
                            "CHAT BOOT RESTORE FAILED after {attempt} attempts: {why}. Nothing was flushed; \
                             run `fleet chat restore-journal` after clearing the fault."
                        ),
                        FLUSH_WHO,
                    );
                    out.notes.push(format!("fleet chat: {err}"));
                    out.rc = 1;
                    out.state = "failed".into();
                    out.restore_pending = true;
                    return out;
                }
                Ok(r) => {
                    out.rows_restored = r.rows_restored;
                    let mut line = format!(
                        "{} file{}, {} room{}, {} row{}",
                        r.files_read,
                        s_suffix(r.files_read as i64),
                        r.rooms_restored,
                        s_suffix(r.rooms_restored as i64),
                        r.rows_restored,
                        s_suffix(r.rows_restored as i64)
                    );
                    let moved = r.cursors_reanchored + r.cursors_at_start + r.cursors_shifted + r.cursors_rewound + r.cursors_wake_at_marker;
                    if moved > 0 {
                        line.push_str(&format!(
                            "; {moved} cursor{} put on the restored files ({} after their row, {} at the start, {} moved down, {} back to the start: their row did not come back; {} wake cursors after the restore marker)",
                            s_suffix(moved as i64),
                            r.cursors_reanchored,
                            r.cursors_at_start,
                            r.cursors_shifted,
                            r.cursors_rewound,
                            r.cursors_wake_at_marker
                        ));
                    }
                    if r.cursors_unreadable > 0 {
                        line.push_str(&format!(
                            "; {} cursor file{} would not read and stand where the keep put them: {}",
                            r.cursors_unreadable,
                            s_suffix(r.cursors_unreadable as i64),
                            r.cursors_unreadable_paths.join(", ")
                        ));
                    }
                    report.insert("restore".into(), json!(line.clone()));
                    out.notes.push(format!("fleet chat: boot restore {line}"));
                }
            }
        }

        match fleetd_bones::clock::note_spent("log_flush", || rotate_flush::log_flush(self.store, None, None)) {
            Err(e) => {
                let err = e.to_string();
                fleetd_bones::clock::note_spent("flush_watchdog", || {
                    flush_watchdog(None, &report, &health_path, &deliver, Some(&err), now, &chat_dir)
                });
                out.notes.push(format!("fleet chat: log-flush FAILED — {err}"));
                out.rc = 1;
                out.state = "failed".into();
                return out;
            }
            Ok(rep) => {
                out.rows_flushed = rep.rows_flushed;
                for (k, v) in flush_report(&rep) {
                    report.insert(k, v);
                }
                let n = if rep.isolated.is_some() { -1 } else { rep.rows_flushed as i64 };
                match fleetd_bones::clock::note_spent("room_window", || room_window_sweep(self.store, self.settings, now, &rep.quarantined)) {
                    Ok((cut, _looked, torn_notes)) => {
                        out.rooms_cut = cut;
                        report.insert("window_cut".into(), json!(cut));
                        out.notes.extend(torn_notes);
                    }
                    Err(e) => out.notes.push(format!("fleet chat: room window raised — {e}")),
                }
                // Any torn/undecodable room that room_window_sweep skipped (under 2 MiB, standing
                // room, window off, or tear in the kept region) still gets its torn lines set aside
                // whole on disk so the next pass recovers cleanly instead of staying degraded.
                if rep.isolated.is_none() && !rep.quarantined.is_empty() {
                    out.notes.extend(fleetd_bones::clock::note_spent("torn_quarantine", || torn_quarantine_sweep(self.store, &rep.quarantined)));
                }
                let health = fleetd_bones::clock::note_spent("flush_watchdog", || {
                    flush_watchdog(Some(n), &report, &health_path, &deliver, None, now, &chat_dir)
                });
                out.lines.push(format!(
                    "fleet chat: log-flush appended {} row{} -> {}",
                    n,
                    s_suffix(n),
                    self.store.journal_dir().display()
                ));
                let state = health.get("state").and_then(Value::as_str).unwrap_or("ok").to_string();
                if state != "ok" && state != "off" {
                    let streak = health.get("streak").and_then(Value::as_i64).unwrap_or(0);
                    let alerted = health.get("delivered").and_then(Value::as_bool).unwrap_or(false);
                    out.notes.push(format!(
                        "fleet chat: log-flush {} — {}{}",
                        state.to_uppercase(),
                        health.get("reason").and_then(Value::as_str).unwrap_or(""),
                        if streak > 0 {
                            format!(" [consecutive failure {}{}]", streak, if alerted { "; alerted" } else { "" })
                        } else {
                            String::new()
                        }
                    ));
                }
                out.rc = if state == "failed" { 1 } else { 0 };
                out.state = state;
            }
        }
        out
    }

    /// Whether the scheduled flush pass is enabled (`chat.log_flush_interval_s > 0`; 0 turns the pass off).
    pub fn enabled(&self) -> bool {
        let i = self.settings.number(INTERVAL_KEY);
        i.is_finite() && i > 0.0
    }

    pub fn interval_s(&self) -> f64 {
        let i = self.settings.number(INTERVAL_KEY);
        if i.is_finite() && i > 0.0 { i } else { FLOOR_S }
    }

    /// First delay, read once at compose: boot-restore delay while this boot still
    /// owes the restore (the sentinel absent), else at most `LOG_FLUSH_FIRST_S`.
    pub fn first_delay_s(&self) -> f64 {
        if self.restore_owed() {
            return BOOT_RESTORE_FIRST_S;
        }
        let interval = self.settings.number(INTERVAL_KEY);
        if interval.is_finite() && interval > 0.0 {
            interval.min(LOG_FLUSH_FIRST_S)
        } else {
            LOG_FLUSH_FIRST_S
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Map<String, Value> {
        Map::new()
    }

    #[test]
    fn flush_outcome_maps_all_states() {
        assert_eq!(flush_outcome(Some(3), None, &report()), ("ok".into(), String::new()));
        assert_eq!(
            flush_outcome(None, Some("boom"), &report()),
            ("failed".into(), "log-flush raised: boom".into())
        );
        let mut r = report();
        r.insert("isolated".into(), json!("disabled by setting"));
        assert_eq!(flush_outcome(Some(-1), None, &r).0, "off");
        let mut r = report();
        r.insert("lifecycle_down".into(), json!("seat-x"));
        assert!(flush_outcome(Some(0), None, &r).1.contains("meld lifecycle leg DOWN"));
        let mut r = report();
        r.insert("quarantined".into(), json!({"a": {}, "b": {}}));
        r.insert("flushed_rooms".into(), json!(0));
        assert_eq!(flush_outcome(Some(0), None, &r).0, "failed");
        r.insert("flushed_rooms".into(), json!(2));
        r.insert("stranded_rows".into(), json!(7));
        let (st, why) = flush_outcome(Some(0), None, &r);
        assert_eq!(st, "degraded");
        assert!(why.contains("2 rooms refused") && why.contains("7 rows stranded"), "{why}");
        // Each refused room is said with its own reason, bounded.
        let mut r = report();
        r.insert("quarantined".into(), json!({"dm-x-1": "DM redirect cycle: dm-x-1", "main": format!("torn rows: 3 {}", "z".repeat(400))}));
        r.insert("flushed_rooms".into(), json!(1));
        let (st, why) = flush_outcome(Some(0), None, &r);
        assert_eq!(st, "degraded");
        assert!(why.contains("2 rooms refused (dm-x-1: DM redirect cycle: dm-x-1; main: torn rows: 3 z"), "{why}");
        assert!(why.len() < 400, "a room's reason is bounded: {} chars", why.len());
        r.insert("flushed_rooms".into(), json!(0));
        assert!(flush_outcome(Some(0), None, &r).1.contains("dm-x-1: DM redirect cycle"), "the all-refused reason names why too");
        let many: Map<String, Value> = (0..5).map(|i| (format!("r{i}"), json!("x"))).collect();
        let mut r = report();
        r.insert("quarantined".into(), Value::Object(many));
        r.insert("flushed_rooms".into(), json!(1));
        assert!(flush_outcome(Some(0), None, &r).1.contains("r2: x +2 more"));
        let mut r = report();
        r.insert("flush_state_unlocked".into(), json!("busy"));
        assert_eq!(flush_outcome(Some(1), None, &r).0, "degraded");
    }

    #[test]
    fn watchdog_counts_the_streak_and_pages_from_the_second_failure() {
        let dir = std::env::temp_dir().join(format!("flushwatch-{}", std::process::id()));
        let chat_dir = dir.join("chat");
        let health = dir.join(".state/chat-flush-health.json");
        let _ = fs::remove_dir_all(&dir);
        let sent = std::cell::RefCell::new(Vec::new());
        let deliver = |t: &str, w: &str| {
            sent.borrow_mut().push((t.to_string(), w.to_string()));
            true
        };
        let mut r = report();
        r.insert("flushed_rooms".into(), json!(0));
        let got = flush_watchdog(None, &r, &health, &deliver, Some("io"), 1000.0, &chat_dir);
        assert_eq!(got["state"], "failed");
        assert_eq!(got["streak"], 1);
        assert_eq!(got["fired"], false);
        let got = flush_watchdog(None, &r, &health, &deliver, Some("io"), 1060.0, &chat_dir);
        assert_eq!(got["fired"], true);
        assert_eq!(got["delivered"], true);
        assert_eq!(sent.borrow().len(), 1);
        assert!(sent.borrow()[0].0.contains("CHAT DURABILITY FAILING"), "{}", sent.borrow()[0].0);
        assert_eq!(sent.borrow()[0].1, FLUSH_WHO);
        let got = flush_watchdog(None, &r, &health, &deliver, Some("io"), 1120.0, &chat_dir);
        assert_eq!(got["fired"], false);
        assert_eq!(sent.borrow().len(), 1);
        let got = flush_watchdog(None, &r, &health, &deliver, Some("io"), 1180.0, &chat_dir);
        assert_eq!(got["fired"], true);
        assert_eq!(sent.borrow().len(), 2);
        let got = flush_watchdog(Some(4), &report(), &health, &deliver, None, 1240.0, &chat_dir);
        assert_eq!(got["recovered"], true);
        assert_eq!(got["state"], "ok");
        assert!(sent.borrow()[2].0.contains("CHAT DURABILITY RESTORED"), "{}", sent.borrow()[2].0);
        let got = flush_watchdog(Some(1), &report(), &health, &deliver, None, 1300.0, &chat_dir);
        assert_eq!(got["recovered"], false);
        assert_eq!(sent.borrow().len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watchdog_off_state_never_reads_or_writes_health() {
        let dir = std::env::temp_dir().join(format!("flushwatch-off-{}", std::process::id()));
        let chat_dir = dir.join("chat");
        let health = dir.join("health.json");
        let mut r = report();
        r.insert("isolated".into(), json!("x"));
        let got = flush_watchdog(Some(-1), &r, &health, &|_, _| true, None, 1.0, &chat_dir);
        assert_eq!(got["state"], "off");
        assert!(!health.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dur_formats_time_buckets() {
        assert_eq!(dur(5.0), "5s");
        assert_eq!(dur(300.0), "5m");
        assert_eq!(dur(10_000.0), "2h");
        assert_eq!(dur(300_000.0), "3d");
    }

    #[test]
    fn integrator_seat_prefers_the_configured_row_then_the_suffix() {
        let dir = std::env::temp_dir().join(format!("flushwatch-seat-{}", std::process::id()));
        let store = ChatStore::new(dir.join("chat"), dir.clone());
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&dir);
        let (seat, why) = integrator_seat(&store, &settings);
        assert!(seat.is_none() && why.contains("does not resolve"), "{why}");
        roster::join(&store, "capable-integrator", "alerts").unwrap();
        let (seat, _) = integrator_seat(&store, &settings);
        assert_eq!(seat.as_deref(), Some("capable-integrator"));
        roster::join(&store, "other-integrator", "alerts").unwrap();
        let (seat, why) = integrator_seat(&store, &settings);
        assert!(seat.is_none() && why.contains("2 candidate"), "{why}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pass_flushes_and_records_ok_health() {
        let dir = std::env::temp_dir().join(format!("flushwatch-pass-{}", std::process::id()));
        let chat_dir = dir.join("chat");
        let store = ChatStore::new(&chat_dir, &dir);
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&dir);
        let wake = WakePlane::new();
        let pass = Pass::new(&store, &settings, &wake, &dir);
        // No rooms: the flush is a clean ok, and an unbound pass (not the live bus) restores nothing.
        let out = pass.run(1_700_000_000.0);
        assert_eq!(out.rc, 0, "{:?}", out.notes);
        assert_eq!(out.state, "ok");
        let health: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&pass.health_path()).unwrap()).unwrap();
        assert_eq!(health["state"], "ok");
        assert!(!store.restored_sentinel().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

    /// Hub Phase 5 regression + A/B `/proc/thread-self/io` proof for `timer:pass:chat-flush`:
    /// Appending 1 row to a >2 MiB in-window room must flush incrementally and skip full-room window
    /// sweeps (O(delta) rchar, not 4x room size = 12+ MiB). Also proves old rooms still trim properly.
    fn scratch_store(tag: &str) -> (PathBuf, ChatStore) {
        let dir = std::env::temp_dir().join(format!(
            "{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        (dir, store)
    }

    #[test]
    fn p5_chat_flush_appended_room_and_window_sweep_reads_delta_only() {
        let (dir, store) = scratch_store("flushwatch-p5-delta");
        let settings = Settings::new(&dir);
        let wake = WakePlane::new();
        let pass = Pass::new(&store, &settings, &wake, &dir);

        let now = 1_797_200_000.0;
        let ts_in_window = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - 60.0) as i64, 0)
            .unwrap()
            .format_utc_seconds();
        // Seed a ~3 MiB room (> default 2 MiB chat.room_size_cap_bytes) with in-window timestamps.
        let room_path = store.room_path("bigroom");
        {
            use std::io::Write;
            let mut w = std::io::BufWriter::new(fs::File::create(&room_path).unwrap());
            let pad = "a".repeat(260);
            for i in 0..9_000usize {
                let row = json!({
                    "id": format!("r-{i:06}"),
                    "ts": ts_in_window,
                    "from": "seat-a",
                    "room": "bigroom",
                    "text": pad,
                });
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let room_bytes = fs::metadata(&room_path).unwrap().len();
        assert!(room_bytes > 2_500_000, "seeded room must exceed 2 MiB cap: {room_bytes}");

        // Cold pass 1: reads and flushes all 9,000 rows, seeding FLUSH_CLEAN.
        let (c0, cs0) = thread_io();
        let out1 = pass.run(now);
        let (c1, cs1) = thread_io();
        let cold_rchar = c1.saturating_sub(c0);
        let cold_syscr = cs1.saturating_sub(cs0);
        assert_eq!(out1.rc, 0, "{:?}", out1.notes);
        assert_eq!(out1.rows_flushed, 9_000);
        assert_eq!(out1.rooms_cut, 0);

        // Append 1 single row (~350 bytes) to the 3 MiB room.
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&room_path).unwrap();
            let row = json!({
                "id": "r-append-1",
                "ts": ts_in_window,
                "from": "seat-a",
                "room": "bigroom",
                "text": "delta-row",
            });
            writeln!(f, "{row}").unwrap();
        }

        // Warm pass 2: must verify tail fingerprint + flush ONLY the 1 appended row and peek only line 0 in window sweep.
        let (w0, ws0) = thread_io();
        let out2 = pass.run(now + 180.0);
        let (w1, ws1) = thread_io();
        let warm_rchar = w1.saturating_sub(w0);
        let warm_syscr = ws1.saturating_sub(ws0);
        eprintln!("AB_CHAT_FLUSH: room_bytes={room_bytes} cold=({cold_rchar} B, {cold_syscr} syscr) warm_append=({warm_rchar} B, {warm_syscr} syscr)");
        assert_eq!(out2.rc, 0, "{:?}", out2.notes);
        assert_eq!(out2.rows_flushed, 1, "must flush exactly the 1 appended row");
        assert_eq!(out2.rooms_cut, 0, "in-window room must not be trimmed");
        assert!(
            warm_rchar < 256_000,
            "appended flush + window sweep must be O(delta), not re-reading {room_bytes} B room: warm_rchar={warm_rchar} (cold={cold_rchar}), warm_syscr={warm_syscr} (cold={cold_syscr})"
        );

        // Regression tooth: a room whose first row IS older than chat.room_window_s (7d) must still be trimmed.
        let ts_old = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - 10.0 * 86_400.0) as i64, 0)
            .unwrap()
            .format_utc_seconds();
        let old_room_path = store.room_path("oldroom");
        {
            use std::io::Write;
            let mut w = std::io::BufWriter::new(fs::File::create(&old_room_path).unwrap());
            let pad = "b".repeat(260);
            for i in 0..8_000usize {
                let ts = if i < 6_000 { &ts_old } else { &ts_in_window };
                let row = json!({
                    "id": format!("o-{i:06}"),
                    "ts": ts,
                    "from": "seat-a",
                    "room": "oldroom",
                    "text": pad,
                });
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let out3 = pass.run(now + 360.0);
        assert_eq!(out3.rc, 0, "{:?}", out3.notes);
        assert_eq!(out3.rooms_cut, 1, "room with old prefix must still be trimmed by room_window_sweep");

        // Phase 6 tooth: a large (> cap) room whose leading aged prefix is BELOW
        // `chat.room_window_min_drop_bytes` (e.g. a busy room like example-room.jsonl)
        // must stream only that small prefix and NOT read the whole multi-MB room
        // twice on every flush pass.
        let sub_min_path = store.room_path("subminroom");
        {
            use std::io::Write;
            let mut w = std::io::BufWriter::new(fs::File::create(&sub_min_path).unwrap());
            let pad = "c".repeat(320);
            // ~50 KiB of old rows (< default 512 KiB min_drop), followed by ~3 MiB of in-window rows.
            for i in 0..7_500usize {
                let ts = if i < 120 { &ts_old } else { &ts_in_window };
                let row = json!({
                    "id": format!("sm-{i:06}"),
                    "ts": ts,
                    "from": "seat-a",
                    "room": "subminroom",
                    "text": pad,
                });
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let sub_bytes = fs::metadata(&sub_min_path).unwrap().len();
        assert!(sub_bytes > 2_500_000, "fixture must exceed 2.5 MiB: {sub_bytes}");
        // Cold pass flushes subminroom into the journal.
        let out4 = pass.run(now + 540.0);
        assert_eq!(out4.rc, 0, "{:?}", out4.notes);
        assert_eq!(out4.rooms_cut, 0, "sub-min_drop aged prefix must not trigger rotation");

        // 4 steady-state passes with 1 appended row each: previously read 2 * sub_bytes per pass
        // (~24 MiB total); now streams only the ~50 KiB aged prefix per pass (< 1 MiB total).
        let (s0, _) = thread_io();
        for k in 1..=4usize {
            {
                use std::io::Write;
                let mut f = fs::OpenOptions::new().append(true).open(&sub_min_path).unwrap();
                writeln!(
                    f,
                    "{}",
                    json!({"id": format!("sm-delta-{k}"), "ts": ts_in_window, "from": "seat-a", "room": "subminroom", "text": "hi"})
                )
                .unwrap();
            }
            let out_k = pass.run(now + 540.0 + (k as f64) * 180.0);
            assert_eq!(out_k.rc, 0, "{:?}", out_k.notes);
            assert_eq!(out_k.rooms_cut, 0);
        }
        let (s1, _) = thread_io();
        let sub_delta = s1.saturating_sub(s0);
        eprintln!(
            "AB_CHAT_FLUSH_SUB_MIN_DROP: room_bytes={sub_bytes} 4_passes_rchar={sub_delta} B (baseline ~{} B)",
            sub_bytes * 8
        );
        assert!(
            sub_delta < 1_024 * 1_024,
            "4 flush passes on {sub_bytes} B room with sub-min_drop old prefix read {sub_delta} B (expected < 1 MiB)"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signing_delivery_lease_ms_clamps_catalog_and_honours_env_override() {
        let dir = std::env::temp_dir().join(format!("g5-chat-lease-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let settings = Settings::new(&dir);

        assert_eq!(signing_delivery_lease_ms(&settings, None), 60_000);
        // Finite positive env override takes precedence, including fractions.
        assert_eq!(signing_delivery_lease_ms(&settings, Some("2.5")), 2_500);
        // Invalid env falls back to default.
        assert_eq!(signing_delivery_lease_ms(&settings, Some("nope")), 60_000);

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: a room with a torn line in its expired prefix was skipped by room_window_sweep and stayed untrimmed forever until repaired by hand
    #[test]
    fn flush_pass_trims_room_with_torn_line_in_expired_prefix_and_recovers() {
        let dir = std::env::temp_dir().join(format!("flushwatch-torn-heal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        let mut store = ChatStore::new(&chat_dir, &dir);
        store.room_window_min_drop_bytes = 0;
        store.room_window_s = 60.0;
        store.ensure_dirs().unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"chat.room_size_cap_bytes": 4096}"#,
        )
        .unwrap();
        let settings = Settings::new(&dir);
        let wake = WakePlane::new();
        let pass = Pass::new(&store, &settings, &wake, &dir);

        let now = 1_797_200_000.0;
        let ts_old = "2020-01-01T00:00:00Z";
        let ts_fresh = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - 10.0) as i64, 0)
            .unwrap()
            .format_utc_seconds();
        let rp = store.room_path("ops");
        let pad = "q".repeat(1200);
        let old0 = json!({"id": "aa0000000000", "ts": ts_old, "from": "alice", "text": format!("old0 {pad}")}).to_string();
        let old1 = json!({"id": "aa0000000001", "ts": ts_old, "from": "alice", "text": format!("old1 {pad}")}).to_string();
        let old2 = json!({"id": "aa0000000002", "ts": ts_old, "from": "alice", "text": format!("old2 {pad}")}).to_string();
        let fresh = json!({"id": "aa0000000003", "ts": ts_fresh, "from": "alice", "text": format!("fresh {pad}")}).to_string();
        fs::write(&rp, format!("{old0}\n{old1}\n{old2}\n{fresh}\n")).unwrap();
        assert_eq!(rotate_flush::log_flush(&store, Some("2026-12-25"), None).unwrap().rows_flushed, 4);

        // Inject a torn line inside the expired flushed prefix.
        let torn = "{broken-line-in-expired-prefix\n";
        fs::write(&rp, format!("{old0}\n{torn}{old1}\n{old2}\n{fresh}\n")).unwrap();

        // Pass 1: log_flush flags the torn line, and room_window_sweep sets it aside whole in ops.torn and trims.
        let out1 = pass.run(now);
        assert_eq!(out1.rooms_cut, 1, "pass must trim room despite torn line in expired prefix: {out1:?}");
        assert!(
            out1.notes.iter().any(|n| n.contains("quarantined 1 torn line from ops")),
            "pass notes must report quarantined torn line: {:?}",
            out1.notes
        );
        let torn_file = rotate_flush::torn_path(&store, "ops");
        assert!(torn_file.starts_with(store.journal_dir()) && !torn_file.starts_with(&store.chat_dir));
        assert_eq!(fs::read_to_string(&torn_file).unwrap(), torn);
        assert_eq!(fs::read_to_string(&rp).unwrap(), format!("{fresh}\n"));

        // Pass 2: room is now clean, so appending a new row flushes cleanly with state ok.
        let fresh2 = json!({"id": "aa0000000004", "ts": ts_fresh, "from": "alice", "text": "after-heal"}).to_string();
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&rp).unwrap();
            writeln!(f, "{fresh2}").unwrap();
        }
        let out2 = pass.run(now + 10.0);
        assert_eq!(out2.state, "ok", "next pass must recover to ok: {out2:?}");
        assert_eq!(out2.rows_flushed, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: a room under 2 MiB or a standing room with a torn line is never window-cut, so it stayed degraded forever and re-read whole every 180 s
    #[test]
    fn flush_pass_quarantines_torn_lines_in_small_and_standing_rooms_and_recovers() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!(
            "flushwatch-torn-small-standing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        let mut store = ChatStore::new(&chat_dir, &dir);
        store.room_window_min_drop_bytes = 0;
        store.room_window_s = 60.0;
        store.ensure_dirs().unwrap();
        // Default 2 MiB cap so small-room is well under cap; standing room is never window-cut regardless.
        fs::write(
            dir.join("settings.json"),
            r#"{"chat.room_size_cap_bytes": 2097152}"#,
        )
        .unwrap();
        let settings = Settings::new(&dir);
        let wake = WakePlane::new();
        let pass = Pass::new(&store, &settings, &wake, &dir);

        let now = 1_797_200_000.0;
        let ts_fresh = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - 10.0) as i64, 0)
            .unwrap()
            .format_utc_seconds();

        let small_room = "small-room";
        let standing_room = "meld-0-standing-ops";
        assert!(crate::meld::standing::is_standing_room(&slug(standing_room)));

        let mk_row = |id: &str, text: &str| {
            json!({"id": id, "ts": ts_fresh, "from": "alice", "text": text}).to_string()
        };
        let s0 = mk_row("aa1000000000", "small zero");
        let s1 = mk_row("aa1000000001", "small one");
        let s2 = mk_row("aa1000000002", "small two");
        let st0 = mk_row("bb1000000000", "standing zero");
        let st1 = mk_row("bb1000000001", "standing one");
        let st2 = mk_row("bb1000000002", "standing two");

        let small_path = store.room_path(small_room);
        let standing_path = store.room_path(standing_room);
        fs::write(&small_path, format!("{s0}\n{s1}\n{s2}\n")).unwrap();
        fs::write(&standing_path, format!("{st0}\n{st1}\n{st2}\n")).unwrap();
        assert_eq!(rotate_flush::log_flush(&store, Some("2026-12-25"), None).unwrap().rows_flushed, 6);

        // Inject torn + undecodable lines into small-room (< 2 MiB) and a torn line into standing room.
        let small_torn_json = b"{broken-in-small-room\n";
        let small_torn_utf8 = b"\xff\xfe-bad-utf8-small\n";
        let mut small_raw = Vec::new();
        small_raw.extend_from_slice(s0.as_bytes());
        small_raw.push(b'\n');
        small_raw.extend_from_slice(small_torn_json);
        small_raw.extend_from_slice(small_torn_utf8);
        let old_s1_start = small_raw.len() as u64;
        small_raw.extend_from_slice(s1.as_bytes());
        small_raw.push(b'\n');
        let old_s2_start = small_raw.len() as u64;
        small_raw.extend_from_slice(s2.as_bytes());
        small_raw.push(b'\n');
        fs::write(&small_path, &small_raw).unwrap();
        assert!(fs::metadata(&small_path).unwrap().len() < 2_097_152);

        let standing_torn = b"{broken-in-standing-room\n";
        let mut standing_raw = Vec::new();
        standing_raw.extend_from_slice(st0.as_bytes());
        standing_raw.push(b'\n');
        standing_raw.extend_from_slice(standing_torn);
        let old_st1_start = standing_raw.len() as u64;
        standing_raw.extend_from_slice(st1.as_bytes());
        standing_raw.push(b'\n');
        let old_st2_start = standing_raw.len() as u64;
        standing_raw.extend_from_slice(st2.as_bytes());
        standing_raw.push(b'\n');
        fs::write(&standing_path, &standing_raw).unwrap();

        // Plant cursors on both rooms pointing past row 1 with a held token on row 1.
        for (room, path, r1_start, r2_start, anchor) in [
            (small_room, &small_path, old_s1_start, old_s2_start, "aa1000000001"),
            (standing_room, &standing_path, old_st1_start, old_st2_start, "bb1000000001"),
        ] {
            let meta = fs::metadata(path).unwrap();
            let mut cur = crate::cursor::state(
                meta.dev(),
                meta.ino(),
                r2_start,
                Some(anchor),
                None,
                true,
                0,
                crate::cursor::Anchor::Key(anchor),
            );
            crate::cursor::set_tokens(
                &mut cur,
                "held",
                std::collections::BTreeSet::from([crate::cursor::occurrence(meta.dev(), meta.ino(), r1_start)]),
            );
            let _held = crate::cursor::moving(&store, room, "bob", None).unwrap();
            crate::cursor::commit(&store, room, "bob", None, Some(cur), None).unwrap();
        }

        // Pass 1: log_flush journals good rows & reports torn rooms; sweep must quarantine torn lines in both rooms.
        let out1 = pass.run(now);
        assert!(
            out1.notes.iter().any(|n| n.contains("quarantined 2 torn lines from small-room")),
            "small-room torn lines must be quarantined: {:?}",
            out1.notes
        );
        assert!(
            out1.notes.iter().any(|n| n.contains("quarantined 1 torn line from meld-0-standing-ops")),
            "standing room torn line must be quarantined: {:?}",
            out1.notes
        );

        let small_torn_file = rotate_flush::torn_path(&store, small_room);
        let standing_torn_file = rotate_flush::torn_path(&store, standing_room);
        assert!(small_torn_file.starts_with(store.journal_dir()) && !small_torn_file.starts_with(&store.chat_dir));
        assert!(standing_torn_file.starts_with(store.journal_dir()) && !standing_torn_file.starts_with(&store.chat_dir));
        assert_eq!(fs::symlink_metadata(&small_torn_file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::symlink_metadata(&standing_torn_file).unwrap().mode() & 0o777, 0o600);
        let mut expected_small_torn = Vec::new();
        expected_small_torn.extend_from_slice(small_torn_json);
        expected_small_torn.extend_from_slice(small_torn_utf8);
        assert_eq!(fs::read(&small_torn_file).unwrap(), expected_small_torn);
        assert_eq!(fs::read(&standing_torn_file).unwrap(), standing_torn);

        // Zero good rows lost in either room.
        let small_clean = fs::read_to_string(&small_path).unwrap();
        let standing_clean = fs::read_to_string(&standing_path).unwrap();
        assert_eq!(small_clean, format!("{s0}\n{s1}\n{s2}\n"));
        assert_eq!(standing_clean, format!("{st0}\n{st1}\n{st2}\n"));

        // Cursors on both rooms remapped to exact new offsets and new inodes.
        for (room, path, clean, r1, r2) in [
            (small_room, &small_path, &small_clean, &s1, &s2),
            (standing_room, &standing_path, &standing_clean, &st1, &st2),
        ] {
            let new_meta = fs::metadata(path).unwrap();
            let new_r1_start = clean.find(r1.as_str()).unwrap() as u64;
            let new_r2_start = clean.find(r2.as_str()).unwrap() as u64;
            let (got, fault) = crate::cursor::checked(&store, room, "bob", None, false);
            assert!(fault.is_none());
            let got = got.expect("bob cursor present");
            assert_eq!(got.get("dev").and_then(Value::as_u64), Some(new_meta.dev()));
            assert_eq!(got.get("ino").and_then(Value::as_u64), Some(new_meta.ino()));
            assert_eq!(got.get("off").and_then(Value::as_u64), Some(new_r2_start));
            let held_tokens: Vec<&str> = got
                .get("held")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            assert_eq!(
                held_tokens,
                vec![crate::cursor::occurrence(new_meta.dev(), new_meta.ino(), new_r1_start)]
            );
        }

        // Pass 2: appending 1 new row to each room flushes cleanly with state ok (no longer degraded).
        {
            use std::io::Write;
            writeln!(
                fs::OpenOptions::new().append(true).open(&small_path).unwrap(),
                "{}",
                mk_row("aa1000000003", "small three")
            )
            .unwrap();
            writeln!(
                fs::OpenOptions::new().append(true).open(&standing_path).unwrap(),
                "{}",
                mk_row("bb1000000003", "standing three")
            )
            .unwrap();
        }
        let out2 = pass.run(now + 10.0);
        assert_eq!(out2.state, "ok", "next pass must be clean ok after torn quarantine: {out2:?}");
        assert_eq!(out2.rows_flushed, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: a 39 MiB active room rotated every 12 min to trim 256 KiB (0.65% of file), thrashing disk I/O and invalidating every stat-keyed cache
    #[test]
    fn room_window_sweep_scales_min_drop_proportionally_for_large_rooms() {
        use std::io::Write;
        let (dir, store) = scratch_store("flushwatch-prop-mindrop");
        let settings = Settings::new(&dir);
        let wake = WakePlane::new();
        let pass = Pass::new(&store, &settings, &wake, &dir);

        let now = 1_797_200_000.0;
        let ts_old = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - 10.0 * 86_400.0) as i64, 0)
            .unwrap()
            .format_utc_seconds();
        let ts_fresh = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - 60.0) as i64, 0)
            .unwrap()
            .format_utc_seconds();

        // Seed a ~6.5 MiB room whose aged prefix is ~300 KiB (> 256 KiB default min_drop, but < size / 16 ≈ 406 KiB).
        let rp = store.room_path("bigactive");
        let pad = "w".repeat(1000);
        {
            let mut w = std::io::BufWriter::new(fs::File::create(&rp).unwrap());
            for i in 0..6_000usize {
                let ts = if i < 275 { &ts_old } else { &ts_fresh };
                let row = json!({"id": format!("ba{i:010x}"), "ts": ts, "from": "seat-a", "text": format!("row {i} {pad}")});
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let sz = fs::metadata(&rp).unwrap().len();
        assert!(sz > 6_200_000, "expected >6.2 MiB fixture: {sz}");

        let out1 = pass.run(now);
        assert_eq!(out1.rc, 0, "{:?}", out1.notes);
        assert_eq!(out1.rooms_cut, 0, "300 KiB aged prefix on {sz} B room (< size/16) must not trigger rotation");

        // Once the aged prefix exceeds size / 16 (e.g. >500 KiB aged on the same 6.5 MiB room), sweep MUST cut it.
        let rp2 = store.room_path("bigactive-ready");
        {
            let mut w = std::io::BufWriter::new(fs::File::create(&rp2).unwrap());
            for i in 0..6_000usize {
                let ts = if i < 600 { &ts_old } else { &ts_fresh };
                let row = json!({"id": format!("br{i:010x}"), "ts": ts, "from": "seat-a", "text": format!("row {i} {pad}")});
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let out2 = pass.run(now + 180.0);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(out2.rc, 0, "{:?}", out2.notes);
        assert_eq!(out2.rooms_cut, 1, "aged prefix >= size/16 must trigger rotation");
    }

    #[test]
    fn deliver_pages_the_chat_areas_keeper_before_the_integrator() {
        let dir = std::env::temp_dir().join(format!("flushwatch-keeper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), dir.clone());
        store.ensure_dirs().unwrap();
        let settings = Settings::new(&dir);
        let wake = WakePlane::new();
        roster::join(&store, "capable-integrator", "alerts").unwrap();
        roster::join(&store, "keeper-seat", "alerts").unwrap();
        // The keeper's claim under the fleet global's front seats, covering this file's area.
        let seats = dir.join("fleetd-front").join("seats");
        fs::create_dir_all(&seats).unwrap();
        fs::write(
            seats.join("keeper-seat.json"),
            json!({"v": 2, "seat": "keeper-seat", "area": "rust/crates/fleetd-chat/ | the chat crates"}).to_string(),
        )
        .unwrap();

        assert!(deliver(&store, &settings, &wake, "MARKER-K-15576 first", FLUSH_WHO, Some("test/keeper/1")));
        let dm = store.room_path(&dm_room("keeper-seat"));
        let text = fleetd_infra::fs::read_regular(&dm).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        assert!(text.contains("MARKER-K-15576 first") && text.contains("keeper-seat"), "the keeper's DM holds the alert: {text}");
        let integrator_dm = store.room_path(&dm_room("capable-integrator"));
        assert!(!integrator_dm.exists() || !String::from_utf8_lossy(&fs::read(&integrator_dm).unwrap_or_default()).contains("MARKER-K-15576 first"), "the integrator was not paged");

        // Nobody claims the area: the configured live integrator stands, as before.
        fs::remove_file(seats.join("keeper-seat.json")).unwrap();
        assert!(deliver(&store, &settings, &wake, "MARKER-I-15576 second", FLUSH_WHO, Some("test/keeper/2")));
        let text = fleetd_infra::fs::read_regular(&store.room_path(&dm_room("capable-integrator"))).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        assert!(text.contains("MARKER-I-15576 second"), "with no keeper the integrator's DM holds the alert: {text}");
        let _ = fs::remove_dir_all(&dir);
    }
}