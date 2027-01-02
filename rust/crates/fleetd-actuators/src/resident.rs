
use fleetd_bones::clock::{utc_to_system_time, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::loops::{DecodeAction, FileTail, RawEvent, ReadState};
use fleetd_bones::tails::py_str;
use fleetd_infra::install_kind::InstallKind;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use fleetd_infra::json::truthy as py_truthy;
use crate::fire::FireHome;
use crate::fire_cure::Fab;

/// A setting read as the catalog resolves it: the value, or Null when nothing names the key (the body's own default).
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;
/// One keyed machine DM: (seat, text, key).
pub type Tell = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// The seat that keeps main, where one does.
pub type Keeper = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub(crate) fn num(setting: &Setting, key: &str) -> f64 {
    let default = || fleetd_infra::settings_read::fleet_default_f64(key);
    match setting(key) {
        Value::Number(n) => n.as_f64().unwrap_or_else(default),
        Value::String(s) => s.trim().parse().unwrap_or_else(|_| default()),
        _ => default(),
    }
}

/// alive_toggles `enabled` for a plain Toggle: on only when the value reads exactly True (1 and 1.0 count, as Python's
/// `== True` does); `on` answers True when the setting is absent (Null here), never when it reads off.
pub(crate) fn toggle_on(setting: &Setting, key: &str) -> bool {
    match setting(key) {
        Value::Null => true,
        Value::Bool(b) => b,
        Value::Number(n) => n.as_f64() == Some(1.0),
        _ => false,
    }
}

fn instant(at: f64) -> SystemTime {
    fleetd_infra::time::safe_system_time(at)
}

fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(other) => py_str(other),
    }
}

fn get<'a>(o: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    o.get(k).filter(|v| !v.is_null())
}

fn row(line: &str) -> Option<Map<String, Value>> {
    match fleetd_infra::json::decode::<Value>(line.as_bytes()) {
        Ok(Value::Object(o)) => Some(o),
        _ => None,
    }
}

fn events(e: Vec<RawEvent>) -> DecodeAction {
    DecodeAction::Events(e)
}

pub(crate) fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `fleetd_bones::clock::now_system_time`, which is crate-private there: the wall clock as a SystemTime.
pub(crate) fn now_system_time() -> SystemTime {
    utc_to_system_time(fleetd_bones::clock::now_utc())
}


pub const FEEDBACK_SOURCE: &str = "feedback-checkins";
pub const FEEDBACK_TAIL_JOB: &str = "timer:kernel:source:feedback-checkin-tail (CheckinTail)";
pub const FEEDBACK_SUB: &str = "timer:kernel:sub:feedback-kudos";
pub const KUDOS_KEPT: usize = 64;

const KUDOS_KIND: &str = "kudos";

fn pain_text(row: &Map<String, Value>) -> String {
    ["blocker", "why", "win"]
        .iter()
        .map(|f| row.get(*f).map(py_str).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
}

fn pains_of(text: &str) -> Vec<String> {
    /// Python `\w` for the `\b` test: alphanumerics (unicode-aware, as `re` is on `str`) and `_`.
    fn word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = std::collections::BTreeSet::new();
    let mut i = 0usize;
    while i + 5 <= chars.len() {
        let is_pain = chars[i..i + 5]
            .iter()
            .zip("pain:".chars())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b));
        // `(?<![a-z0-9])` under re.I: the byte before `pain:` is not an ASCII letter or digit.
        let lookbehind_ok = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        if is_pain && lookbehind_ok {
            let start = i + 5;
            // The slug's run: `[a-z0-9-]` under re.I is ASCII alphanumeric or `-` (never `_`).
            let mut run = 0usize;
            while start + run < chars.len()
                && (chars[start + run].is_ascii_alphanumeric() || chars[start + run] == '-')
            {
                run += 1;
            }
            // The first char is `[a-z0-9]` (no `-`), the group is 2..=48 chars, and `\b` must hold at its end.
            if run >= 2 && chars[start].is_ascii_alphanumeric() {
                let hi = run.min(48);
                for e in (2..=hi).rev() {
                    let last_word = word(chars[start + e - 1]);
                    let next_word = chars.get(start + e).is_some_and(|c| word(*c));
                    if last_word != next_word {
                        out.insert(chars[start..start + e].iter().collect::<String>().to_lowercase());
                        break;
                    }
                }
            }
        }
        i += 1;
    }
    for word in fleetd_seats::moodsub::NO_CAUSE_PAINS {
        out.remove(*word);
    }
    out.into_iter().collect()
}

fn at_of(row: &Map<String, Value>, now: f64) -> f64 {
    match get(row, "at").or_else(|| get(row, "ts")) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(now),
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64).unwrap_or(now),
        _ => now,
    }
}

/// Python `str(at)` for the `seat@<at>` key half: an int stays `1700000000`, a float keeps its `.0`, and `now` is a float.
fn at_key(row: &Map<String, Value>, now: f64) -> String {
    match get(row, "at").or_else(|| get(row, "ts")) {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
        Some(Value::Number(n)) => py_str(&Value::Number(n.clone())),
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s)
            .map(|t| py_str(&json!(t.as_unix_f64())))
            .unwrap_or_else(|| py_str(&json!(now))),
        _ => py_str(&json!(now)),
    }
}

fn decode_checkin(line: &str, now: f64) -> DecodeAction {
    let Some(row) = row(line) else { return events(Vec::new()) };
    let Some(Value::String(seat)) = get(&row, "seat") else { return events(Vec::new()) };
    if seat.is_empty() {
        return events(Vec::new());
    }
    let at = at_of(&row, now);
    let rid = py_str_or_empty(get(&row, "id"));
    if get(&row, "kind").and_then(Value::as_str) == Some(KUDOS_KIND) {
        if rid.is_empty() {
            return events(Vec::new());
        }
        let pick = |k: &str| get(&row, k).cloned().unwrap_or(Value::Null);
        return events(vec![RawEvent {
            etype: "feedback.kudos".into(),
            at,
            key: format!("kudos/{rid}"),
            data: json!({"seat": seat, "from": pick("from"), "sticker": pick("sticker"), "for": pick("for"), "why": pick("why")}),
        }]);
    }
    let rating = match get(&row, "rating") {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => json!(n.as_i64().unwrap_or(i64::MAX)),
        _ => Value::Null,
    };
    let base = if rid.is_empty() { format!("{seat}@{}", at_key(&row, now)) } else { rid };
    events(
        pains_of(&pain_text(&row))
            .into_iter()
            .map(|slug| RawEvent {
                etype: "feedback.pain".into(),
                at,
                key: format!("{base}:{slug}"),
                data: json!({"seat": seat, "slug": slug, "rating": rating}),
            })
            .collect(),
    )
}

#[derive(Clone, Debug)]
pub struct Kudos {
    pub seat: String,
    pub from: Value,
    pub sticker: Value,
    pub for_: Value,
    pub why: Value,
    pub key: String,
    pub at: f64,
}

#[derive(Debug, Default)]
pub struct Feedback {
    /// slug -> seat -> the newest `at` that seat named it.
    pub pains: BTreeMap<String, BTreeMap<String, f64>>,
    pub kudos: Vec<Kudos>,
    pub gaps: VecDeque<(f64, String)>,
    pub folded: u64,
    pub polled: bool,
    pub why: Option<String>,
}

impl Feedback {
    pub fn apply(&mut self, ev: &RawEvent) {
        if ev.etype == "source.gap" {
            if ev.data.get("source").and_then(Value::as_str) == Some(FEEDBACK_SOURCE) {
                self.gaps.push_back((ev.at, ev.data.get("why").map(py_str).unwrap_or_default()));
                while self.gaps.len() > 8 {
                    self.gaps.pop_front();
                }
            }
            return;
        }
        self.folded += 1;
        match ev.etype.as_str() {
            "feedback.pain" => {
                let slug = ev.data["slug"].as_str().unwrap_or_default().to_string();
                let seat = ev.data["seat"].as_str().unwrap_or_default().to_string();
                let seen = self.pains.get(&slug).and_then(|s| s.get(&seat)).copied().unwrap_or(ev.at);
                self.pains.entry(slug).or_default().insert(seat, ev.at.max(seen));
            }
            "feedback.kudos" => {
                let key = ev.key.clone();
                if self.kudos.iter().all(|k| k.key != key) {
                    let field = |k: &str| ev.data.get(k).cloned().unwrap_or(Value::Null);
                    self.kudos.push(Kudos {
                        seat: ev.data["seat"].as_str().unwrap_or_default().into(),
                        from: field("from"),
                        sticker: field("sticker"),
                        for_: field("for"),
                        why: field("why"),
                        key,
                        at: ev.at,
                    });
                    while self.kudos.len() > KUDOS_KEPT {
                        self.kudos.remove(0);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn rank(&self, now: f64, window_s: f64) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .pains
            .iter()
            .filter_map(|(slug, seats)| {
                let inside: Vec<&String> = seats.iter().filter(|(_, at)| now - **at <= window_s).map(|(s, _)| s).collect();
                if inside.is_empty() {
                    return None;
                }
                let last = inside
                    .iter()
                    .filter_map(|s| seats.get(*s))
                    .fold(f64::MIN, |a, b| a.max(*b));
                Some(json!({
                    "slug": slug,
                    "seats": inside.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    "count": inside.len(),
                    "last": last,
                }))
            })
            .collect();
        out.sort_by(|a, b| {
            b["count"]
                .as_u64()
                .cmp(&a["count"].as_u64())
                .then_with(|| {
                    b["last"]
                        .as_f64()
                        .unwrap_or(f64::MIN)
                        .total_cmp(&a["last"].as_f64().unwrap_or(f64::MIN))
                })
                .then(a["slug"].as_str().cmp(&b["slug"].as_str()))
        });
        out
    }

    pub fn query(&self, _setting: &Setting, now: f64) -> Vec<String> {
        let window = 604_800.0;
        let rows = self.rank(now, window);
        let mut out = vec![format!(
            "agent feedback: {} pain slug(s) inside {}s (feedback.window_s), {} kudos kept",
            rows.len(),
            window as i64,
            self.kudos.len()
        )];
        for r in &rows {
            let seats: Vec<String> = r["seats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            out.push(format!(
                "  pain:{}  {} seat(s): {}",
                r["slug"].as_str().unwrap_or(""),
                r["count"],
                seats.join(", ")
            ));
        }
        for (_, why) in &self.gaps {
            out.push(format!("  gap: {why}"));
        }
        out
    }
}

struct CheckinTail {
    state: Arc<Mutex<Feedback>>,
    tails: Vec<FileTail>,
}

impl CheckinTail {
    fn new(state: Arc<Mutex<Feedback>>, path: PathBuf) -> Self {
        let rolled = path.with_file_name(format!("{}.1", path.file_name().unwrap_or_default().to_string_lossy()));
        Self {
            state,
            tails: vec![
                FileTail::new(FEEDBACK_SOURCE, rolled),
                FileTail::new(FEEDBACK_SOURCE, path),
            ],
        }
    }
}


impl Body for CheckinTail {

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut polled = Vec::new();
        let mut faults = Vec::new();
        for tail in &mut self.tails {
            polled.extend(tail.poll(now, decode_checkin));
            if let Some(why) = &tail.why {
                faults.push(format!("{FEEDBACK_SOURCE}: {why}"));
            }
        }
        {
            let mut st = hold(&self.state);
            for e in &polled {
                st.apply(e);
            }
            st.polled = self.tails.iter().all(|t| t.read_state != ReadState::Never);
            st.why = self.tails.iter().find_map(|t| t.why.clone());
        }
        let moved = !polled.is_empty();
        for e in polled {
            ctx.emit_at(&e.etype, &e.key, e.data, instant(e.at));
        }
        if !faults.is_empty() {
            Outcome::Failed(faults.join("; "))
        } else if moved {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// The `fleet q feedback` projection body.
struct FeedbackQuery {
    state: Arc<Mutex<Feedback>>,
    setting: Setting,
}

impl Body for FeedbackQuery {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let st = hold(&self.state);
        Some(st.query(&self.setting, secs(now_system_time())))
    }
}

struct KudosSub {
    state: Arc<Mutex<Feedback>>,
    setting: Setting,
    tell: Tell,
    told: HashSet<String>,
    poll: Duration,
}

impl Body for KudosSub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.poll);
        // alive_toggles.on(setting, "teammates"): off only when the switch reads a value unequal to True.
        if !toggle_on(&self.setting, "alive.teammates") {
            return Outcome::Unchanged;
        }
        let now = secs(ctx.now);
        let fresh = 86_400.0;
        let mut due: Vec<Kudos> = hold(&self.state)
            .kudos
            .iter()
            .filter(|k| now - k.at <= fresh && !self.told.contains(&k.key))
            .cloned()
            .collect();
        due.sort_by(|a, b| a.key.cmp(&b.key));
        if due.is_empty() {
            return Outcome::Unchanged;
        }
        let mut delivered = false;
        let mut failed = Vec::new();
        for row in due {
            let sticker = row.sticker.as_str().unwrap_or("kudos");
            let text = format!(
                "[FYI] @{} {} gave you a {}{}{}",
                row.seat,
                row.from.as_str().unwrap_or("someone"),
                sticker,
                row.for_.as_str().filter(|f| !f.is_empty()).map(|f| format!(" for {f}")).unwrap_or_default(),
                row.why.as_str().filter(|w| !w.is_empty()).map(|w| format!(": {w}")).unwrap_or_default()
            );
            match (self.tell)(&row.seat, &text, &row.key) {
                Ok(()) => {
                    self.told.insert(row.key.clone());
                    delivered = true;
                }
                Err(why) => failed.push(format!("{}: {why}", row.key)),
            }
        }
        if failed.is_empty() {
            if delivered { Outcome::Changed } else { Outcome::Unchanged }
        } else {
            Outcome::Failed(failed.join("; "))
        }
    }
}

pub use crate::land_red::{
    cure_and_tell, cure_arm, cure_bridge, due, land_red_goal, land_red_trajectory_id, start_cure_record,
    CURES_IN_FLIGHT, CURE_FRESH_S, LAND_RED_SUB,
};
pub(crate) use crate::land_red::{
    asked_once, early, engine_logs, fast_speed, id_of, main_now, text_setting, LandRedScan,
    LandRedSubBody, StepinsQuery, MAIN, OUT,
};


pub const EXPERT_EXPIRE_JOB: &str = "timer:pass:expert-expire";

/// Default seconds between bones-clock sweeps that archive idle warm experts.
const EXPERT_EXPIRE_EVERY_S: f64 = 300.0;

pub struct ExpertExpire {
    setting: Setting,
    dir: PathBuf,
    /// Where the seat records lie, for the awake experts the pass stops.
    state_root: PathBuf,
    /// The row to whoever opened an expert that was ended with work left.
    tell: Tell,
    every_s: f64,
}

impl ExpertExpire {
    pub fn new(setting: Setting, dir: PathBuf, state_root: PathBuf, tell: Tell) -> Self {
        Self { setting, dir, state_root, tell, every_s: EXPERT_EXPIRE_EVERY_S }
    }

    fn expire_idle(&self, now: f64) -> Result<(Vec<Value>, bool), String> {
        let expiry = fleetd_seats::experts::Expiry {
            idle_s: fleetd_seats::experts::IDLE_EXPIRE_S,
            lock_wait_s: fleetd_seats::experts::LOCK_WAIT_S,
            // `_setting_bool`: Python truthiness of the value; absent reads the default (False).
            bg_host: py_truthy(&(self.setting)("experts.claude_bg_host")),
        };
        let expired = fleetd_seats::experts::expire_idle(&self.dir, expiry, true, None, now).map_err(|e| e.to_string())?;
        let changed = expired.iter().any(|e| e["archived"] == json!(true));
        Ok((expired, changed))
    }
}

impl Body for ExpertExpire {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(self.every_s.max(1.0)));
        let now = secs(ctx.now);
        // Awake experts past their window first: a stop that fails is the pass's failure, said, and tried next time.
        if let Err(e) = fleetd_seats::duty::sleep_ended_experts(&self.dir, &self.state_root, now, Arc::clone(&self.tell)) {
            return Outcome::Failed(e);
        }
        match self.expire_idle(now) {
            Ok((expired, _)) => {
                let archived = expired.iter().filter(|e| e["archived"] == json!(true)).count() as u64;
                let cleanup_errors = expired.iter().filter(|e| e.get("cleanup_error").is_some()).count() as u64;
                if archived > 0 || cleanup_errors > 0 {
                    Outcome::Changed
                } else {
                    Outcome::Unchanged
                }
            }
            Err(e) => Outcome::Failed(e),
        }
    }
}

// ================================================================================================================
// Mount (called by fleetd-front's duties_at with the seams it owns)
// ================================================================================================================

/// The seams duty 14's resident bodies need from the front.
pub struct Resident {
    pub setting: Setting,
    pub tell: Tell,
    /// Asks the landing engine whether a patched commit builds, and hands a cure in there. None: this front signs no such order.
    pub engine: Option<crate::fire_cure::WithEngine>,
    /// The seat that keeps main, and what the front knows of seats and their rows: who hears of a red of main where no change is named.
    pub desk: crate::cure_up::Desk,
    pub experts_dir: PathBuf,
    /// The front's seat-register state root (`<global>/fleetd-front`), where live seat records lie for `ExpertExpire`
    /// to stop awake experts past their window (distinct from `bones.state_root()`, which is `<global>`).
    pub seats_state_root: PathBuf,
    /// Test override for the expert-expire sweep interval (`None` uses [`EXPERT_EXPIRE_EVERY_S`]).
    pub expert_expire_every_s: Option<f64>,
}

/// Every ledger job whose setting says it should run but whose body is not mounted, one line each:
/// `<job>  (<duty>; <setting> reads <value>)`, in ledger order (the id order the registry keeps).
///
/// The setting is the registration's own schedule key (`schedule_setting`, else `interval_setting`): a row whose key
/// names a parenthesised or `LITERAL` word, or a job whose kind is its own body (a unit timer, a remedy, a projection)
/// is not judged. A key that reads off (`false`, `0`, `off`, `never`, `false`, `disabled`, ...) means the setting
/// itself says do not run, so it is not listed; a keyed family (`frictionpilot.*`) reads its `<family>.enabled`.
///
/// The value is the one the served front reads: `bones.settings()` is the file's values, and the shipped catalog
/// default stands in for a key the file omits (an absent key is the default, never "nothing"). `fire.cure_red` ships
/// false, so the cure-red rows (whose body reads that one switch; the ledger names no schedule key for them) are
/// silent until it is flipped on, and then they are named if no body is mounted to read it.
///
/// On a local install a shipped default is nobody's word: only a key its own settings file states is listed (the 0.1.3
/// walk: 39 such rows were most of what a fresh install printed first).
pub fn unmounted_should_run(bones: &fleetd_bones::Bones, kind: InstallKind) -> Vec<String> {
    let owed = |key: &str| kind == InstallKind::Deployed || bones.settings().raw(key).is_some();
    let mut out = Vec::new();
    for r in bones.registrations() {
        if r.is_unit_timer() || r.id.starts_with("timer:kernel:remedy:") || r.id.starts_with("timer:kernel:proj:") {
            continue;
        }
        // A job the ledger says is served elsewhere or dropped owes no body here, whatever its setting reads.
        if bones.job(&r.id).is_some_and(|j| {
            j.mounted || matches!(j.unbuilt(), Outcome::ServedElsewhere(_) | Outcome::Dropped(_))
        }) {
            continue;
        }
        let Some(key) = r.schedule_setting.as_deref().or(r.interval_setting.as_deref()) else {
            // The cure-red subscription: the ledger names no schedule key, its body reads `fire.cure_red`.
            if r.id.contains("fire-cure-red") {
                let value = effective_setting(bones, "fire.cure_red");
                if py_truthy(&value) && owed("fire.cure_red") {
                    out.push(format!("{}  ({}; fire.cure_red reads {value})", r.id, duty_of(r)));
                }
            }
            continue;
        };
        if key.is_empty() || key.starts_with('(') || key.starts_with("LITERAL") {
            continue;
        }
        // The ledger notes some keys beside their names (`bones.poll_s (polled each pass)`): the key is the first word.
        let key = key.split_whitespace().next().filter(|word| word.contains('.')).unwrap_or(key);
        let value = effective_setting(bones, key);
        // A keyed family (`frictionpilot.*`, `gcloop.*`) names its switch at `<family>.enabled`: read that when the
        // family key itself is no setting, so a family whose switch is off is not listed as should-run.
        let switch = key.strip_suffix(".*").filter(|_| value.is_null()).map(|family| format!("{family}.enabled"));
        let value = switch.as_deref().map_or(value, |s| effective_setting(bones, s));
        // A dotted key nobody set and no catalog ships is a retired switch: it says nothing.
        if value.is_null() && key.contains('.') {
            continue;
        }
        if setting_says_off(&value) || !owed(switch.as_deref().unwrap_or(key)) {
            continue;
        }
        out.push(format!("{}  ({}; {key} reads {value})", r.id, duty_of(r)));
    }
    out
}

/// The duty whose body a registration is, for a print: `duty 14`, or `unowned`. The ledger's `producer_duty` (whose
/// crate mounts the body) wins over its `duty` (the clock it rides), as `fleet q jobs` lists it.
fn duty_of(r: &fleetd_bones::registry::Registration) -> String {
    r.producer_duty
        .as_u64()
        .and_then(|d| u8::try_from(d).ok())
        .or_else(|| r.duty())
        .map_or("unowned".to_string(), |d| format!("duty {d}"))
}

/// A setting as the file has it, else its shipped catalog default (an absent key is the default, never "nothing").
fn effective_setting(bones: &fleetd_bones::Bones, key: &str) -> Value {
    if let Some(v) = bones.settings().raw(key) {
        return v.clone();
    }
    static CATALOG: std::sync::OnceLock<fleetd_store::settings::catalog::Catalog> = std::sync::OnceLock::new();
    let catalog = CATALOG.get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fleet);
    catalog.default_of(key).map(fleetd_store::settings::val::to_serde).unwrap_or(Value::Null)
}

/// `q.rs setting_disables_interval`'s own reading of a value, one definition: a boolean false, a number <= 0, or one
/// of the words a schedule reads as off.
fn setting_says_off(v: &Value) -> bool {
    match v {
        Value::Bool(false) => true,
        Value::Number(n) => n.as_f64().is_some_and(|x| x <= 0.0),
        Value::String(s) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "" | "0" | "off" | "never" | "false" | "disabled")
        }
        _ => false,
    }
}

/// The release print: one line per job [`unmounted_should_run`] finds, or one line saying every job whose setting
/// says run is mounted (a local install with none prints nothing). Written to stderr (the start log's stream) and
/// returned, so a test reads what the release said.
pub fn report_unmounted(bones: &fleetd_bones::Bones, kind: InstallKind) -> Vec<String> {
    let rows = unmounted_should_run(bones, kind);
    let lines = if rows.is_empty() && kind == InstallKind::Local {
        Vec::new()
    } else if rows.is_empty() {
        vec!["duty 14 release: every ledger job whose setting says run is mounted".to_string()]
    } else {
        rows.into_iter()
            .map(|row| format!("duty 14 release: unmounted but its setting says run: {row}"))
            .collect()
    };
    for line in &lines {
        eprintln!("{line}");
    }
    lines
}

/// Mount every duty-14 resident body owned by `fleetd-actuators`. `timer:pass:friction` is mounted by `fleetd-front`
/// (`frictionpass::mount`) because it binds `fleetd-hooks` and `fleetd-tasks`.
pub fn mount(bones: &fleetd_bones::Bones, r: &Resident) -> Result<(), String> {
    let poll = fleetd_infra::time::safe_duration_secs(num(&r.setting, "bones.poll_s").max(1.0));
    let add = |job: &str, label: &str, inputs: Vec<Input>, due_in: Option<Duration>, doc: &str, body: Box<dyn Body>| {
        bones
            .mount(job, Mount { inputs, due_in, at_start: true, doc: doc.into(), body })
            .map_err(|e| format!("duty 14 {label}: {e}"))
    };
    let proj = |name: &str, label: &str, doc: &str, body: Box<dyn Body>| {
        bones
            .project(name, 14, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: doc.into(), body })
            .map_err(|e| format!("duty 14 {label}: {e}"))
    };

    // -- feedback: tail source, projection, kudos subscription ---------------------------------------------
    let feedback = Arc::new(Mutex::new(Feedback::default()));
    let mood = bones.state_root().join(".state").join("seat-mood.jsonl");
    add(
        FEEDBACK_TAIL_JOB,
        "feedback tail",
        vec![Input::File(mood.with_file_name("seat-mood.jsonl.1")), Input::File(mood.clone())],
        None,
        "the check-in history's pain tags and kudos, as feedback.pain/feedback.kudos",
        Box::new(CheckinTail::new(Arc::clone(&feedback), mood)),
    )?;
    proj(
        "feedback",
        "feedback projection",
        "the pains seats name (the planner lifts rows pinned to them) and kudos told to their seat",
        Box::new(FeedbackQuery { state: Arc::clone(&feedback), setting: Arc::clone(&r.setting) }),
    )?;
    add(
        FEEDBACK_SUB,
        "feedback-kudos",
        vec![Input::Job(FEEDBACK_TAIL_JOB.into())],
        Some(poll),
        "each fresh kudos told once to its seat while the teammates control is on",
        Box::new(KudosSub {
            state: Arc::clone(&feedback),
            setting: Arc::clone(&r.setting),
            tell: Arc::clone(&r.tell),
            told: HashSet::new(),
            poll,
        }),
    )?;

    proj(
        "stepins",
        "stepins projection",
        "how often the owner stepped in and said something again, per day and last 7 days, from .state/second-time.jsonl (last row per id; no words)",
        Box::new(StepinsQuery {
            path: fleetd_infra::stepins::ledger_path(bones.state_root()),
            setting: Arc::clone(&r.setting),
        }),
    )?;

    let fire_root = r.experts_dir.join("fire");
    let fire_home = Arc::new(FireHome::open(&fire_root).map_err(|e| format!("duty 14 fire home: {e}"))?);
    add(
        LAND_RED_SUB,
        "fire-cure-red-land",
        Vec::new(),
        Some(poll),
        "one cure-a-red trajectory per red of main at its second red run, and per red whose change is named, while fire.cure_red is on",
        Box::new(LandRedSubBody {
            fleet_home: r.experts_dir.parent().unwrap_or(&r.experts_dir).to_path_buf(),
            home: Arc::clone(&fire_home),
            setting: Arc::clone(&r.setting),
            poll,
            fab: r.engine.clone().map_or_else(|| Arc::new(crate::fire_cure::FabCli) as Arc<dyn Fab>, |engine| Arc::new(engine)),
            tell: Arc::clone(&r.tell),
            desk: r.desk.clone(),
            looked_up: Default::default(),
            inflight: Arc::new(Mutex::new(HashSet::new())),
            scan: Arc::new((Mutex::new(LandRedScan::default()), std::sync::Condvar::new())),
        }),
    )?;

    // -- experts idle expiry pass -----------------------------------------------------------------------------
    let expire_every = r.expert_expire_every_s.unwrap_or(EXPERT_EXPIRE_EVERY_S).max(1.0);
    let mut expire = ExpertExpire::new(
        Arc::clone(&r.setting),
        r.experts_dir.clone(),
        r.seats_state_root.clone(),
        Arc::clone(&r.tell),
    );
    expire.every_s = expire_every;
    add(
        EXPERT_EXPIRE_JOB,
        "expert-expire",
        vec![Input::File(r.experts_dir.join("session-experts.json"))],
        Some(fleetd_infra::time::safe_duration_secs(expire_every)),
        "awake experts past their window stopped, warm ones idle past 3600s archived, every 300s",
        Box::new(expire),
    )?;

    Ok(())
}

#[cfg(test)]
mod checkin_pain_tests {
    use super::*;

    #[test]
    fn decode_checkin_files_no_pain_event_for_the_asks_placeholder() {
        let now = 1_700_000_000.0_f64;
        let line = |blocker: &str| json!({"seat": "alpha", "blocker": blocker, "at": now}).to_string();
        let DecodeAction::Events(pains) = decode_checkin(&line("nothing blocking pain:slug"), now) else {
            panic!("a check-in with a placeholder blocker decodes to events");
        };
        assert!(pains.is_empty(), "pain:slug is no tag, no feedback.pain event: {pains:?}");
        let DecodeAction::Events(pains) = decode_checkin(&line("a comment reaches the other at its next stop pain:other"), now) else {
            panic!("a check-in naming pain:other decodes to events");
        };
        assert!(pains.is_empty(), "task/26400: pain:other is no tag, no feedback.pain event: {pains:?}");
        let DecodeAction::Events(pains) = decode_checkin(&line("pain:slow-build hurts"), now) else {
            panic!("a check-in with a real tag decodes to events");
        };
        assert_eq!(pains.len(), 1, "a real tag still files: {pains:?}");
        assert_eq!(pains[0].etype, "feedback.pain");
        assert_eq!(pains[0].data["slug"].as_str(), Some("slow-build"));
    }
}

