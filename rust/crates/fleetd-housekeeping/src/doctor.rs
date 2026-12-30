
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::open_no_follow;
use fleetd_seats::state::{self, Facts, Verdict};
use fleetd_seats::Fact;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::CommandOutput;


pub const OK: &str = "ok";
pub const FAULT: &str = "FAULT";
pub const UNKNOWN: &str = "UNKNOWN";
pub const NA: &str = "n/a";

pub const SEAT_USAGE: &str = "usage: fleet seat doctor [<seat>] [--json]   (no seat: every seat this boot or the last pre-boot live set names, and every running seat)";
pub const ESTATE_USAGE: &str =
    "usage: fleet doctor [--json]   (the estate's checks, then `fleet seat doctor` over every expected seat)";
pub const SESSION_DOCTOR_USAGE: &str = "usage: fleet session doctor <sid-prefix>";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub verdict: String,
    pub detail: String,
    pub remedy: String,
    pub would_do: Option<String>,
    /// The stable CLASS of `remedy` where its text varies with its subject (a seat name, a folder).
    #[serde(skip)]
    pub remedy_kind: String,
}

impl Check {
    pub fn new(
        name: impl Into<String>,
        verdict: impl Into<String>,
        detail: impl Into<String>,
        remedy: impl Into<String>,
        would_do: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            verdict: verdict.into(),
            detail: detail.into(),
            remedy: remedy.into(),
            would_do,
            remedy_kind: String::new(),
        }
    }

    /// Name the stable class of this check's remedy when its text varies with its subject (`worktree resume` for
    /// "`fleet seat resume <this seat> --cwd DIR`"). Two checks agree on a class, never on the subject they name.
    fn remedy_class(mut self, kind: impl Into<String>) -> Self {
        self.remedy_kind = kind.into();
        self
    }

    pub fn say(
        name: impl Into<String>,
        verdict: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(name, verdict, detail, "", None)
    }

    pub fn unknown(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::say(name, UNKNOWN, detail)
    }
}

/// The remedy a seat with no waiter answers, whatever ended its last turn: one class, its text naming the seat's own arm.
const WAITER_REMEDY: &str = "waiter re-arm";

pub fn program_checks(
    seat: &str,
    read: &Result<(Verdict, Facts), String>,
    arm: &str,
    record: Option<&Map<String, Value>>,
) -> Vec<Check> {
    match read {
        Ok((verdict, facts)) => vec![
            state_check(seat, verdict),
            waiter_check(facts, arm),
            hooks_check(seat, facts, record, arm),
        ],
        Err(why) => ["state", "waiter", "hooks"].into_iter().map(|name| Check::unknown(name, why.as_str())).collect(),
    }
}

fn state_check(seat: &str, verdict: &Verdict) -> Check {
    const NAME: &str = "state";
    let detail = format!("{}: {}", verdict.state, verdict.reason);
    match verdict.state {
        state::CRASHED => Check::new(NAME, FAULT, detail, "resume it on its session", Some(format!("fleet seat resume {seat}"))),
        state::UNKNOWN => Check::new(NAME, UNKNOWN, detail, format!("`fleet seat state {seat}` names the fact that did not read"), None),
        _ => Check::say(NAME, OK, detail),
    }
}

/// Whether the seat's program did not read.
fn program_unread(facts: &Facts) -> bool {
    let set = |fact: &Fact| fact.is_read() && fact.truthy();
    !facts.program.is_read() && !set(&facts.retired) && !set(&facts.archived)
}

/// Whether a wake can reach the seat between its turns. A seat held on purpose owes no waiter.
fn waiter_check(facts: &Facts, arm: &str) -> Check {
    const NAME: &str = "waiter";
    let set = |fact: &Fact| fact.is_read() && fact.truthy();
    let detail = |key: &str| facts.details.get(key).map(String::as_str);
    let running = facts.program.as_word() == Some(state::RUNNING);
    let listener = facts.listener.as_word();
    if !(running && listener == Some(state::LISTENER_ARMED)) {
        let holds = [("paused", &facts.paused), ("frozen", &facts.frozen), ("park", &facts.park)];
        if let Some((key, _)) = holds.into_iter().find(|(_, fact)| set(fact)) {
            return Check::say(NAME, NA, format!("held on purpose: {}", detail(key).unwrap_or(key)));
        }
    }
    if program_unread(facts) {
        return Check::unknown(NAME, "its program did not read");
    }
    if !running {
        return Check::say(NAME, NA, "not running");
    }
    if set(&facts.hookless) {
        return Check::say(NAME, NA, "no hook: woken only by a pane line, so no waiter is owed");
    }
    match listener {
        Some(state::LISTENER_ARMED) => return Check::say(NAME, OK, detail("listener").unwrap_or("armed")),
        Some(state::LISTENER_NONE) => {}
        _ => return Check::unknown(NAME, detail("listener").unwrap_or("the waiter census did not read")),
    }
    let why = match facts.turn.as_word() {
        Some(state::TURN_MID) => return Check::say(NAME, NA, "no live waiter while it takes a turn"),
        Some(state::TURN_BETWEEN) => "no live waiter between turns".to_owned(),
        Some(state::TURN_JAMMED) => "no live waiter; the turn is jammed".to_owned(),
        Some(state::TURN_ERRORED) => format!("no live waiter; {}", detail("turn").unwrap_or("the last turn ended on an error")),
        _ => return Check::unknown(NAME, format!("no live waiter, and whether it is between turns does not read ({})", detail("turn").unwrap_or("turn unread"))),
    };
    Check::new(NAME, FAULT, why, format!("from the seat's top-level conversation, re-arm with {arm}"), None).remedy_class(WAITER_REMEDY)
}

/// Whether the seat's hooks answer in a turn: a guard whose hook is dead refuses nothing.
fn hooks_check(seat: &str, facts: &Facts, record: Option<&Map<String, Value>>, arm: &str) -> Check {
    const NAME: &str = "hooks";
    let detail = |key: &str| facts.details.get(key).map(String::as_str);
    if program_unread(facts) {
        return Check::unknown(NAME, "its program did not read");
    }
    if facts.program.as_word() != Some(state::RUNNING) {
        return Check::say(NAME, NA, "not running");
    }
    // `facts.hookless` answers whether only a pane line can WAKE the seat, not whether fleet writes it hooks: a family that
    // names a hook host but wakes no itself (devin, grok) is hookless for the wake and still carries a host. Only a family
    // with no host of its own is told it has none; a host that is named is read for its calls below, as any other seat's is.
    let host = record.and_then(|r| fleetd_seats::recipe::hook_host(
        r.get("harness").and_then(Value::as_str).unwrap_or(""),
        Some(r),
    ));
    let hookless = facts.hookless.is_read() && facts.hookless.truthy();
    let (host, pane_woken) = match host {
        Some(host) => (Some(host), false),
        // No host of its own: hookless for the wake, and nothing for a hook of fleet to answer.
        None if hookless => return Check::say(NAME, NA, "no hook: its harness installs no fleet hook host"),
        None => (None, hookless),
    };
    match facts.turn.as_word() {
        Some(state::TURN_MID) => {}
        Some(turn) if state::ENDED_TURNS.contains(&turn) => return Check::say(NAME, NA, "between turns: an idle seat makes no calls to see"),
        _ => return Check::unknown(NAME, format!("whether it is in a turn does not read ({})", detail("turn").unwrap_or("turn unread"))),
    }
    match &facts.answered {
        Fact::Bool(true) => Check::say(NAME, OK, detail("answered").unwrap_or("its hooks saw a call")),
        // A hooked family with no hook host of its own whose hooks record did not read: n/a with the wake named beside it,
        // never a claim that its harness installs no hook at all.
        Fact::Unknown if pane_woken => Check::say(
            NAME,
            NA,
            format!("its hook record does not read; only a pane line wakes it, re-arm with {arm}"),
        ),
        Fact::Unknown => Check::unknown(NAME, detail("answered").unwrap_or("its hook record does not read")),
        // A hooked family whose turn ran with no call of fleet's hooks: a relaunch re-binds them, as any hooked seat's do.
        Fact::Bool(false) => Check::new(
            NAME,
            FAULT,
            format!(
                "in a turn and its hooks are not answering: {}{}",
                detail("answered").unwrap_or("no recent call"),
                match host {
                    Some(host) => format!(" (a {} hook host fleet writes)", host),
                    None => String::new(),
                }
            ),
            "`fleet hooks status` names the wiring; a relaunch re-binds its hooks",
            Some(format!("fleet seat relaunch {seat}")),
        ),
        // The answered instrument read something other than a call or no call: what it read is named, not guessed at.
        read => Check::unknown(NAME, format!("its hook record reads {:?} ({})", read, detail("answered").unwrap_or("no reason"))),
    }
}

pub fn worktree_check(seat: &str, tree: Option<&str>) -> Check {
    let resume = format!("`fleet seat resume {seat} --cwd DIR` starts it in one");
    match tree.filter(|s| !s.is_empty()) {
        None => Check::new("worktree", FAULT, "its record names no working folder", resume, None).remedy_class(WORKTREE_REMEDY),
        Some(tree) if !Path::new(tree).is_dir() => {
            Check::new("worktree", FAULT, format!("its working folder {tree} is not on disk"), resume, None).remedy_class(WORKTREE_REMEDY)
        }
        Some(tree) => Check::say("worktree", OK, tree),
    }
}

/// The remedy when `wall-door.json` or a wall rest is unreadable.
pub const WALL_DOOR_REMEDY: &str = "inspect <global>/.state/wall-door.json and the seat's rest record; use `fleet seat unpark <seat>` to clear a stale machine hold";

/// The seat's `walldoor` entry at `now`: `OK` when open and readable, `NA` when absent/closed, `FAULT` when
/// `wall-door.json` does not read.
pub fn wall_door_check(seat: &str, global: &Path, now: f64) -> Check {
    const NAME: &str = "wall door";
    match fleetd_seats::walldoor::Door::new(global).open_wall_at(seat, now) {
        Ok(Some((end, hold, id))) => Check::say(
            NAME,
            OK,
            format!("{hold} episode {} until {}", fleetd_seats::lifecycle::short_id(&id), fleetd_seats::wake::rest::epoch_ts(end)),
        ),
        Ok(None) => Check::say(NAME, NA, "no wall episode"),
        Err(why) => Check::new(NAME, FAULT, format!("wall-door: {why}"), WALL_DOOR_REMEDY, None),
    }
}

pub const UNBUILT_SEAT_CHECKS: [&str; 14] = [
    "boot brief", "roster", "launch env", "proxy", "hook pin", "mcp", "hook paths",
    "permission rules", "settings", "permission mode", "unanswered hooks", "skills", "saved session", "harness",
];

/// A Claude seat's home against fleet's harness keys (fleetd_seats::harnesskeys), read dry as its start would render them: FAULT naming each key off fleet's word, n/a for a seat with no Claude home or one `seatconfig.claude_homes` does not name.
pub fn harness_keys_check(record: &Map<String, Value>, global: &Path, state_root: &Path) -> Check {
    const NAME: &str = "harness keys";
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if !matches!(harness, "claude-native" | "claude-proxy") {
        return Check::say(NAME, NA, format!("a {harness} seat has no Claude home"));
    }
    let Some(home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.trim().is_empty()) else {
        return Check::say(NAME, NA, "its record names no config home");
    };
    match fleetd_seats::duty::harness_drift(global, state_root, Path::new(home)) {
        Ok(None) => Check::say(NAME, NA, format!("seatconfig.claude_homes does not name {home}")),
        Ok(Some(said)) if said.is_empty() => Check::say(NAME, OK, format!("{home} holds fleet's keys")),
        Ok(Some(said)) => Check::new(NAME, FAULT, format!("{home} is off fleet's keys: {}", said.join("; ")),
            "`fleet seat supervise --render-harness-keys --apply` renders them", None),
        Err(why) => Check::unknown(NAME, why),
    }
}

/// Default filename for this node's estate defaults file beneath the global dir.
const ESTATE_DEFAULTS_FILE: &str = "estate-defaults.json";
const EFFORT: &str = "effortLevel";
const MODELS: &str = "modelSettings";
const EFFORT_ENV: &str = "CLAUDE_CODE_EFFORT_LEVEL";
const EFFORT_REMEDY: &str = "effort relaunch";

struct EffortPolicy {
    retired_top: Vec<String>,
    retired_models: BTreeMap<String, Vec<String>>,
}

impl EffortPolicy {
    fn read_retired(_settings: &Settings, global: &Path) -> Option<EffortPolicy> {
        let path = global.join(ESTATE_DEFAULTS_FILE);
        // fail-open-allow: estate-defaults retired-value annotation is optional enrichment; seats.role_traits is the policy
        let raw = fs::read(&path).ok()?;
        let doc: Value = serde_json::from_slice(&raw).ok()?;
        let rows = doc.get("home_settings").and_then(Value::as_array)?;
        let mut policy = EffortPolicy { retired_top: Vec::new(), retired_models: BTreeMap::new() };
        for row in rows.iter().filter_map(Value::as_object) {
            let Some(keys) = row.get("keys").and_then(Value::as_array).filter(|k| k.last().and_then(Value::as_str) == Some(EFFORT)) else { continue };
            let retired: Vec<String> = row.get("retired").and_then(Value::as_array).into_iter().flatten()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).collect();
            if retired.is_empty() { continue; }
            if keys.len() == 1 {
                policy.retired_top = retired;
            } else if let (3, Some(MODELS), Some(model)) = (keys.len(), keys[0].as_str(), keys[1].as_str().filter(|m| !m.is_empty())) {
                policy.retired_models.insert(model.to_owned(), retired);
            }
        }
        Some(policy)
    }

    fn is_retired(&self, model: Option<&str>, level: &str) -> bool {
        if let Some(m) = model {
            if let Some(list) = self.retired_models.get(m) {
                if list.iter().any(|r| r == level) { return true; }
            }
        }
        self.retired_top.iter().any(|r| r == level)
    }
}

/// A launch argv's own `--flag VALUE` or `--flag=VALUE`.
fn launch_word<'a>(words: &'a [String], flag: &str) -> Option<&'a str> {
    let eq = format!("{flag}=");
    words.iter().enumerate().find_map(|(at, w)| {
        if w == flag {
            words.get(at + 1).map(String::as_str).filter(|v| !v.is_empty() && !v.starts_with('-'))
        } else {
            w.strip_prefix(eq.as_str()).filter(|v| !v.is_empty())
        }
    })
}

/// Read NUL-separated strings from a `/proc/<pid>/{cmdline,environ}` file (bounded to 1 MiB).
fn read_proc_nul(path: &Path) -> Result<Vec<String>, std::io::Error> {
    // fail-open-allow: procfs read error propagates via ? to Check::unknown; never fails open
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    // fail-open-allow: procfs read error propagates via ? to Check::unknown; never fails open
    file.take(1 << 20).read_to_end(&mut buf)?;
    Ok(buf.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
}

/// Find the live main process pid for `seat` in `census`, or `Err` when the process listing did not read.
fn live_main_pid(seat: &str, census: &fleetd_seats::census::Census) -> Result<Option<i32>, String> {
    if let fleetd_seats::census::Seats::Unknown(why) = census.seats() {
        return Err(format!("the process census did not read ({why})"));
    }
    if let Some(pids) = census.by_seat.get(seat) {
        if let Some(row) = census.rows.iter().find(|r| pids.contains(&r.pid) && !r.child && !r.headless) {
            return Ok(Some(row.pid));
        }
    }
    Ok(census.rows.iter()
        .find(|r| r.seat.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(seat)) && !r.child && !r.headless)
        .map(|r| r.pid))
}

/// What effort level fleet expects `seat` to run at, and why, through `fleetd-seats`'s single
/// [`fleetd_seats::duty::resolve_seat_effort`] helper so doctor, start, and where never drift.
fn expected_effort(seat: &str, record: &Map<String, Value>, settings: &Settings, global: &Path) -> fleetd_seats::duty::SeatEffort {
    let mut smap = Map::new();
    for key in ["seat.launch_flags", fleetd_seats::recipe::SEAT_ENV_KEY, "seats.native_family", fleetd_infra::role_traits::KEY] {
        let v = settings.value(key);
        if !v.is_null() {
            smap.insert(key.to_owned(), v);
        }
    }
    fleetd_seats::duty::resolve_seat_effort(global, seat, record, &smap, None)
}

/// Judged against the seat's expected level ([`fleetd_seats::duty::resolve_seat_effort`]:
/// `seat.launch_flags`, record overrides, `seat.env`, else `seats.role_traits` `effort` trait,
/// `high` by default). Nothing is rewritten; a mismatch recommends `fleet seat relaunch <seat>`.
/// A stopped seat reads `n/a` naming what its next start will pass.
pub fn effort_check(
    seat: &str,
    record: &Map<String, Value>,
    settings: &Settings,
    global: &Path,
    census: &fleetd_seats::census::Census,
    proc_root: &Path,
) -> Check {
    const NAME: &str = "effort";
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if !matches!(harness, "claude" | "claude-native" | "claude-proxy") {
        return Check::say(NAME, NA, format!("a {harness} seat runs no claude effort"));
    }
    let expected = expected_effort(seat, record, settings, global);
    let (want, want_why) = (expected.said.value, expected.said.why);
    let pid = match live_main_pid(seat, census) {
        Ok(Some(pid)) => pid,
        Ok(None) => {
            let how = if expected.pass_flag { format!("--effort {want}") } else { want.clone() };
            return Check::say(NAME, NA, format!("not running; next start sets {how} ({want_why})"));
        }
        Err(why) => return Check::unknown(NAME, why),
    };
    let pid_dir = proc_root.join(pid.to_string());
    let live_argv = match read_proc_nul(&pid_dir.join("cmdline")) {
        Ok(argv) => argv,
        Err(e) => return Check::unknown(NAME, format!("live process pid {pid} cmdline did not read ({e})")),
    };
    let live_env_raw = match read_proc_nul(&pid_dir.join("environ")) {
        Ok(env) => env,
        Err(e) => return Check::unknown(NAME, format!("live process pid {pid} environ did not read ({e})")),
    };
    let live_env: BTreeMap<String, String> = live_env_raw.into_iter()
        .filter_map(|item| item.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
        .collect();
    let rec_words: Vec<String> = record.get("launch_args").and_then(Value::as_array).into_iter().flatten()
        .map(|w| w.as_str().map_or_else(|| w.to_string(), str::to_owned)).collect();
    let model = launch_word(&live_argv, "--model")
        .or_else(|| record.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()))
        .or_else(|| launch_word(&rec_words, "--model"));
    let suffix = fleetd_seats::recipe::MODEL_WINDOW_SUFFIX;
    let model_name = model.map(|m| if !suffix.is_empty() { m.strip_suffix(suffix).unwrap_or(m) } else { m });
    let model_label = model_name.unwrap_or("its model");

    let (got, place) = if let Some(level) = launch_word(&live_argv, "--effort") {
        (Some(level.to_lowercase()), format!("--effort on live process pid {pid}"))
    } else if let Some(level) = live_env.get(EFFORT_ENV).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        (Some(level.to_lowercase()), format!("{EFFORT_ENV} on live process pid {pid}"))
    } else {
        let config_home = live_env.get("CLAUDE_CONFIG_DIR").map(String::as_str).filter(|s| !s.trim().is_empty())
            .or_else(|| record.get("config_home").and_then(Value::as_str).filter(|s| !s.trim().is_empty()));
        match home_settings_at(config_home, global) {
            Err(why) => return Check::unknown(NAME, why),
            Ok(doc) => match declared_live(&doc, model_name) {
                Some((level, key)) => (Some(level.to_lowercase()), format!("{key} in settings.json (live pid {pid}, no --effort flag)")),
                None => (None, format!("live pid {pid}, no --effort flag")),
            },
        }
    };

    let retired = EffortPolicy::read_retired(settings, global)
        .is_some_and(|p| got.as_deref().is_some_and(|g| p.is_retired(model_name, g)));
    let remedy = format!("`fleet seat relaunch {seat}` starts it with `--effort {want}`");
    let would_do = Some(format!("fleet seat relaunch {seat}"));
    match got {
        None => Check::say(NAME, OK, format!("no level set for {model_label} ({place}); {want_why} sets {want} at next start")),
        Some(got) if got == want => Check::say(NAME, OK, format!("{got} for {model_label} ({place})")),
        Some(got) if retired => Check::new(NAME, FAULT,
            format!("runs {got} for {model_label} ({place}), a retired value; {want_why} sets {want}"), remedy, would_do)
            .remedy_class(EFFORT_REMEDY),
        Some(got) => Check::new(NAME, FAULT,
            format!("runs {got} for {model_label} ({place}); {want_why} sets {want}"), remedy, would_do)
            .remedy_class(EFFORT_REMEDY),
    }
}

/// The level a settings.json declares for `model`: `modelSettings.<model>.effortLevel` first, then top-level
/// `effortLevel` (matching Claude Code's own fallback when a model has no entry of its own).
fn declared_live(doc: &Map<String, Value>, model: Option<&str>) -> Option<(String, String)> {
    if let Some(m) = model {
        let own = doc.get(MODELS).and_then(|ms| ms.get(m)).and_then(|r| r.get(EFFORT))
            .and_then(Value::as_str).map(str::trim).filter(|l| !l.is_empty());
        if let Some(level) = own {
            return Some((level.to_owned(), format!("{MODELS}.{m}.{EFFORT}")));
        }
    }
    doc.get(EFFORT).and_then(Value::as_str).map(str::trim).filter(|l| !l.is_empty())
        .map(|level| (level.to_owned(), EFFORT.to_owned()))
}

/// The seat home's settings document at `home`, or why it does not read. A settings.json that is itself a link
/// is refused, as every settings writer refuses it.
fn home_settings_at(home: Option<&str>, global: &Path) -> Result<Map<String, Value>, String> {
    let fleet_home = global.parent().unwrap_or(global);
    let Some(home) = home.filter(|s| !s.trim().is_empty()) else {
        return Err("its config home is not one fleet manages (its record and live process name none)".into());
    };
    let path = expand_path(home, Some(fleet_home.parent().unwrap_or(fleet_home))).join("settings.json");
    let shown = path.display();
    match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_symlink() => return Err(format!("{shown} is a link, which a settings writer refuses")),
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(format!("{shown} does not exist")),
        Err(e) => return Err(format!("{shown} does not read ({e})")),
        Ok(_) => {}
    }
    // fail-open-allow: a settings file that will not read is the check's fault, named with its error, never a clean read
    let raw = fs::read(&path).map_err(|e| format!("{shown} does not read ({e})"))?;
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(doc)) => Ok(doc),
        Ok(_) => Err(format!("{shown} is not a settings object")),
        Err(_) => Err(format!("{shown} does not read (not JSON)")),
    }
}

/// The seat-exemption check (`fleetd_seats::exemptions`): the off-words naming `seat`, each with the ledger row that
/// wrote it. FAULT when one reads RED (its seat or what its reason rests on is gone, or it has no end and is past
/// the 14-day review bound), ok listing them otherwise, n/a when no off-word names the seat, UNKNOWN when the
/// review did not read. The doctor writes no setting: the cure is the operator's.
pub fn exemption_check(seat: &str, read: &Result<fleetd_seats::exemptions::Reading, String>) -> Check {
    const NAME: &str = "exemptions";
    let all = match read {
        Ok(reading) => &reading.exemptions,
        Err(why) => return Check::unknown(NAME, format!("the seat exemptions did not read: {why}")),
    };
    let mut mine: Vec<&fleetd_seats::exemptions::Exemption> = all.iter().filter(|e| e.seat.eq_ignore_ascii_case(seat)).collect();
    if mine.is_empty() {
        return Check::say(NAME, NA, "no off-word in the settings names this seat");
    }
    mine.sort_by_key(|e| !e.is_red());
    let detail = mine.iter().map(|e| e.line()).collect::<Vec<_>>().join(" | ");
    if mine.iter().any(|e| e.is_red()) {
        Check::new(
            NAME,
            FAULT,
            detail,
            "re-justify each RED word with `fleet settings set KEY WORDS --until TIME --because WHY`, or take it out \
             (`fleet settings history KEY` names who wrote it); the doctor changes no setting",
            None,
        )
    } else {
        Check::say(NAME, OK, detail)
    }
}

/// The near-ended seat words naming `seat` (`fleetd_seats::exemptions` TimedWord): a word whose end passed within seats.expired_word_lookback_days is a FAULT; one ending within seats.expiring_word_notice_h is ok, listed.
pub fn timed_words_check(seat: &str, read: &Result<fleetd_seats::exemptions::Reading, String>) -> Check {
    const NAME: &str = "timed words";
    let all = match read {
        Ok(reading) => &reading.timed,
        Err(why) => return Check::unknown(NAME, format!("the seat words did not read: {why}")),
    };
    let mut mine: Vec<&fleetd_seats::exemptions::TimedWord> = all.iter().filter(|t| t.seat.eq_ignore_ascii_case(seat)).collect();
    if mine.is_empty() {
        return Check::say(NAME, NA, "no seat word naming this seat lapsed lately or ends soon");
    }
    mine.sort_by_key(|t| !t.lapsed);
    let detail = mine.iter().map(|t| t.line()).collect::<Vec<_>>().join(" | ");
    if mine.iter().any(|t| t.lapsed) {
        Check::new(
            NAME,
            FAULT,
            detail,
            "renew a lapsed word with a later valid_until (`fleet settings set KEY WORDS --because WHY`), or take it out if its \
             end was meant; the doctor changes no setting",
            None,
        )
    } else {
        Check::say(NAME, OK, detail)
    }
}

/// The registered projects as one doctor call reads them: {name: record}, None when this estate has no registry, or why
/// the registry did not read.
pub type Projects = Result<Option<Map<String, Value>>, String>;

/// The one cure class under the `project` name: both its faults name the seat and the project to file it under.
const PROJECT_REMEDY: &str = "seat set --project";

fn related(one: &str, other: &str, projects: &Map<String, Value>) -> bool {
    let path = |name: &str| projects.get(name).and_then(|p| p.get("path")).and_then(Value::as_str).filter(|p| !p.is_empty()).map(Path::new);
    matches!((path(one), path(other)), (Some(a), Some(b)) if a.starts_with(b) || b.starts_with(a))
}

/// UNSET IS UNFEEDABLE FOR A RUNNING BUILD SLOT: the idle-seat wake reads the record's project as the seat's only scope,
/// so a running worker (role `worker` or unrecorded) with none is offered no row however long it idles. That is a FAULT
/// naming its worktree's project when the registry derives one, never a guessed name. `running` is asked only for a seat
/// whose record names no project; `derive` is the registry's answer for a folder.
pub fn project_check(seat: &str, record: &Map<String, Value>, running: &dyn Fn() -> bool, projects: &Projects,
                     derive: &dyn Fn(&str) -> Option<String>) -> Check {
    const NAME: &str = "project";
    let word = |key: &str| record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let (project, tree) = (word("project"), word("worktree"));
    let Some(project) = project else {
        if !fleetd_bones::seat_passes::is_build_slot(record.get("role").and_then(Value::as_str)) || !running() {
            return Check::say(NAME, NA, "its record names no project");
        }
        let derived = tree.filter(|_| projects.is_ok()).and_then(derive);
        let sits = derived.as_deref().map(|d| format!("; its worktree sits in {d}")).unwrap_or_default();
        return Check::new(
            NAME,
            FAULT,
            format!("role {} and its record names no project, so the idle-seat wake offers it no row (no scope){sits}", word("role").unwrap_or("unrecorded")),
            format!("`fleet seat set {seat} --project {}` lets the project feeders offer it rows", derived.as_deref().unwrap_or("NAME")),
            None,
        )
        .remedy_class(PROJECT_REMEDY);
    };
    let Some(tree) = tree else { return Check::say(NAME, NA, "its record names no worktree") };
    let projects = match projects {
        Ok(Some(p)) => p,
        Ok(None) => return Check::say(NAME, NA, "no project registry is here, so its worktree's project does not read"),
        Err(why) => return Check::unknown(NAME, format!("the project registry does not read ({why})")),
    };
    match derive(tree) {
        None => Check::say(NAME, NA, format!("{project}: no project claims its worktree, so there is nothing to disagree with")),
        Some(d) if d == project => Check::say(NAME, OK, project),
        Some(d) if related(project, &d, projects) => Check::say(NAME, OK, format!("{project} (its worktree sits in {d}, one inside the other)")),
        Some(d) => Check::new(
            NAME,
            FAULT,
            format!("its record names {project} but its worktree {tree} is in {d}, and neither project's path holds the other"),
            format!("`fleet seat set {seat} --project {d}` files it where its work does, or `fleet projects list` names which is right"),
            None,
        )
        .remedy_class(PROJECT_REMEDY),
    }
}

/// The one cure class under the `worktree` name: its text names the seat whose row it is printed on, so the class, not
/// the text, is what two seats' faults share.
const WORKTREE_REMEDY: &str = "worktree resume";

pub const SKILLS_MISSING_NAME: &str = "seat home missing skills link";
pub const SKILLS_ELSEWHERE_NAME: &str = "seat home skills link points elsewhere";
const SKILLS_MISSING_REMEDY: &str = "the existing census owner may create only the absent skills symlink";
const SKILLS_VENDOR_RELINK_REMEDY: &str = "move the link or folder there aside, then `fleet skills sync --apply` links it to the hub";
const SKILLS_USER_RELINK_REMEDY: &str = "move the link or folder there aside, then `fleet skills sync --apply` links it to the hub; needs user";

/// Resolve the canonical skills hub directory from `FLEET_SKILLS_CANONICAL` / `MELD_SKILLS_CANONICAL`,
/// else `<fab_global>/registry-authored.json` `host.skills_canonical`.
pub fn read_skills_hub(fab_global: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let canon = |raw: &str| {
        let expanded = crate::gc_retain::expand_user(raw.trim());
        fs::canonicalize(&expanded).unwrap_or(expanded)
    };
    for env_key in ["FLEET_SKILLS_CANONICAL", "MELD_SKILLS_CANONICAL"] {
        if let Ok(val) = std::env::var(env_key) {
            if !val.trim().is_empty() {
                return Ok(Some(canon(&val)));
            }
        }
    }
    let Some(fab) = fab_global else {
        return Ok(None);
    };
    let unreadable = |e: &dyn std::fmt::Display| format!("canonical skills hub declaration unreadable ({e})");
    let path = fab.join("registry-authored.json");
    let file = match open_no_follow(&path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable(&e)),
    };
    if !file.metadata().map_err(|e| unreadable(&e))?.is_file() {
        return Err("canonical skills hub declaration is not a regular file".into());
    }
    let mut raw = Vec::new();
    file.take((4 << 20) + 1).read_to_end(&mut raw).map_err(|e| unreadable(&e))?;
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| unreadable(&e))?;
    let Some(host) = doc.get("host").and_then(Value::as_object) else {
        return Ok(None);
    };
    match host.get("skills_canonical") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(canon(s))),
        Some(Value::String(_)) => Ok(None),
        Some(_) => Err("canonical skills hub declaration is not a string".into()),
    }
}

fn resolve_skills_home(
    record: &Map<String, Value>,
    settings: &Settings,
    fleet_home: &Path,
) -> Result<PathBuf, String> {
    let harness = record
        .get("harness")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_home = fleet_home.parent().unwrap_or(fleet_home);
    match harness {
        "claude-native" | "claude-proxy" => {
            let Some(cfg) = record
                .get("config_home")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return Err("record names no config home".into());
            };
            Ok(expand_path(cfg, Some(user_home)))
        }
        "vendor-cli" => {
            let Some(cli) = record
                .get("cli")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| fleetd_seats::recipe::program_row(record).and_then(|f| f.cli))
                .or_else(|| record.get("family").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
            else {
                return Err("record has no catalog skills home; needs user".into());
            };
            let base_home = if cli == "agy" {
                fleetd_seats::home::agy_launch_home(record, user_home)
                    .unwrap_or_else(|| user_home.to_path_buf())
            } else {
                user_home.to_path_buf()
            };
            for entry in settings.words("seats.vendor_cli_skills_home") {
                if let Some((k, v)) = entry.split_once('=') {
                    if k.trim() == cli && !v.trim().is_empty() {
                        return Ok(expand_path(v.trim(), Some(&base_home)));
                    }
                }
            }
            Err("record has no catalog skills home; needs user".into())
        }
        _ => Err("record has no catalog skills home; needs user".into()),
    }
}

/// Distinguishes:
/// - absent `skills` leaf -> `FAULT` named [`SKILLS_MISSING_NAME`] with the create-only remedy;
/// - existing leaf pointing elsewhere / noncanonical -> named [`SKILLS_ELSEWHERE_NAME`]: `FAULT`
///   for `vendor-cli` (remedy: move it aside, then `fleet skills sync --apply`), `UNKNOWN` for Claude homes
///   (user decision, never adopted);
/// - symlink resolving to the canonical hub directory -> `ok`.
pub fn seat_skills_link_check(
    record: &Map<String, Value>,
    settings: &Settings,
    fleet_home: &Path,
    fab_global: Option<&Path>,
    hub_override: Option<&Path>,
) -> Check {
    let unreadable = |why: &str| {
        Check::unknown(SKILLS_MISSING_NAME, format!("skills home or canonical hub unreadable ({why}); needs user"))
    };
    let cdir = match resolve_skills_home(record, settings, fleet_home) {
        Ok(dir) => dir,
        Err(why) => return unreadable(&why),
    };
    let hub = match hub_override {
        Some(h) => Some(h.to_path_buf()),
        None => match read_skills_hub(fab_global) {
            Ok(h) => h,
            Err(why) => return unreadable(&why),
        },
    };
    let Some(hub) = hub.filter(|h| h.is_dir()) else {
        return Check::unknown(SKILLS_MISSING_NAME, "canonical skills hub is absent or unconfigured; needs user");
    };
    let Ok(parent_md) = fs::metadata(&cdir) else {
        return unreadable("FileNotFoundError");
    };
    if !parent_md.is_dir() {
        return unreadable("NotADirectoryError");
    }
    if fleetd_seats::home::effective_uid().is_some_and(|me| parent_md.uid() != me) {
        return Check::unknown(SKILLS_MISSING_NAME, "skills home is not owned by this user; needs user");
    }

    let leaf_path = cdir.join("skills");
    let leaf_md = match fs::symlink_metadata(&leaf_path) {
        Ok(md) => md,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Check::new(SKILLS_MISSING_NAME, FAULT, SKILLS_MISSING_NAME, SKILLS_MISSING_REMEDY, None);
        }
        Err(e) => return unreadable(&crate::py_exc_name(&e)),
    };

    if leaf_md.file_type().is_symlink() {
        if let Ok(raw_target) = fs::read_link(&leaf_path) {
            let resolved = if raw_target.is_absolute() { raw_target } else { cdir.join(raw_target) };
            if let (Ok(real_target), Ok(real_hub)) = (fs::canonicalize(&resolved), fs::canonicalize(&hub)) {
                if real_target == real_hub && real_target.is_dir() {
                    return Check::say(SKILLS_MISSING_NAME, OK, "skills resolves to canonical hub");
                }
            }
        }
    }

    match fleetd_seats::home::program_skills_lack(&leaf_path, &hub, false) {
        Some(0) => return Check::say(SKILLS_MISSING_NAME, OK, "each hub skill is linked in the program's own skills folder"),
        Some(n) => return Check::new(SKILLS_MISSING_NAME, FAULT, format!("{n} hub skill(s) not linked in the program's own skills folder"), SKILLS_MISSING_REMEDY, None),
        None => {}
    }

    let detail = "skills is an existing directory, file or noncanonical link; needs user; left untouched";
    if record.get("harness").and_then(Value::as_str) == Some("vendor-cli") {
        Check::new(
            SKILLS_ELSEWHERE_NAME,
            FAULT,
            format!("its skills folder does not resolve to the hub ({detail})"),
            SKILLS_VENDOR_RELINK_REMEDY,
            None,
        )
    } else {
        Check::new(SKILLS_ELSEWHERE_NAME, UNKNOWN, detail, SKILLS_USER_RELINK_REMEDY, None)
    }
}

/// Check name for one isolated `agy` seat's account home config (`skills`, `skills.json`, `hooks.json`, `rules`).
pub const AGY_HOME_CONFIG_NAME: &str = "agy account home config";
/// Estate-level check name over every `<fleet_home>/agy-homes/<acct>` directory on disk.
pub const AGY_ESTATE_HOMES_NAME: &str = "agy account homes";
const AGY_HOME_CONFIG_REMEDY: &str =
    "`fleet skills sync --apply` links missing Fleet config into agy account homes; move any non-symlink conflict aside first";

fn agy_shared_hooks_path(settings: &Settings, user_home: &Path) -> Option<PathBuf> {
    for entry in settings.words("seats.vendor_cli_hooks_file") {
        if let Some((k, v)) = entry.split_once('=') {
            if k.trim() == "agy" && !v.trim().is_empty() {
                return Some(expand_path(v.trim(), Some(user_home)));
            }
        }
    }
    None
}

fn agy_audit_hub(fleet_home: &Path, fab_global: Option<&Path>, hub_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(h) = hub_override {
        return h.is_dir().then(|| h.to_path_buf());
    }
    if let Ok(Some(h)) = read_skills_hub(fab_global) {
        if h.is_dir() {
            return Some(h);
        }
    }
    let fallback = fleet_home.join("_global/skills-hub");
    fallback.is_dir().then_some(fallback)
}

fn format_agy_report_fault(label: &str, report: &fleetd_seats::home::AgyAccountConfigReport) -> String {
    let mut parts = Vec::new();
    if !report.missing.is_empty() {
        parts.push(format!("missing {}", report.missing.join(", ")));
    }
    if !report.conflicts.is_empty() {
        parts.push(format!("conflict {}", report.conflicts.join(", ")));
    }
    format!("{label}: {}", parts.join("; "))
}

/// Check whether an isolated `agy` seat's account home (`HOME=~/.fleet/agy-homes/<acct>`) has Fleet's
/// `skills`, `skills.json`, `hooks.json`, and `rules` wired (or shares `~/.gemini/config` via whole-dir symlink).
pub fn agy_seat_config_check(
    record: &Map<String, Value>,
    settings: &Settings,
    fleet_home: &Path,
    fab_global: Option<&Path>,
    hub_override: Option<&Path>,
) -> Check {
    let user_home = fleet_home.parent().unwrap_or(fleet_home);
    let Some(acct_home) = fleetd_seats::home::agy_launch_home(record, user_home) else {
        return Check::say(AGY_HOME_CONFIG_NAME, NA, "not an isolated agy account home");
    };
    let vwords = settings.words("seats.vendor_cli_skills_home");
    let shared_cfg = fleetd_seats::home::agy_shared_config_dir(&vwords, user_home);
    let shared_hooks = agy_shared_hooks_path(settings, user_home);
    let hub = agy_audit_hub(fleet_home, fab_global, hub_override);
    let label = acct_home
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("agy-home");
    match fleetd_seats::home::sync_agy_account_config(
        label,
        &acct_home,
        &shared_cfg,
        shared_hooks.as_deref(),
        hub.as_deref(),
        fleet_home,
        false,
    ) {
        Ok(report) if report.is_ok() => Check::say(
            AGY_HOME_CONFIG_NAME,
            OK,
            if report.shared_whole_dir {
                "whole-dir symlink to shared agy config"
            } else {
                "agy account home wired to shared Fleet config"
            },
        ),
        Ok(report) => Check::new(
            AGY_HOME_CONFIG_NAME,
            FAULT,
            format_agy_report_fault(label, &report),
            AGY_HOME_CONFIG_REMEDY,
            None,
        ),
        Err(why) => Check::unknown(AGY_HOME_CONFIG_NAME, format!("agy account home unreadable ({why})")),
    }
}

/// Estate-level check across every `<fleet_home>/agy-homes/<acct>` directory on disk (including dormant accounts
/// with no currently-active seat). Returns `n/a` when the host has no `agy-homes/` entries.
pub fn agy_account_homes_check(
    fleet_home: &Path,
    settings: &Settings,
    fab_global: Option<&Path>,
    hub_override: Option<&Path>,
) -> Check {
    let homes = fleetd_seats::home::agy_account_homes(fleet_home);
    if homes.is_empty() {
        return Check::say(AGY_ESTATE_HOMES_NAME, NA, "no agy account homes");
    }
    let user_home = fleet_home.parent().unwrap_or(fleet_home);
    let vwords = settings.words("seats.vendor_cli_skills_home");
    let shared_cfg = fleetd_seats::home::agy_shared_config_dir(&vwords, user_home);
    let shared_hooks = agy_shared_hooks_path(settings, user_home);
    let hub = agy_audit_hub(fleet_home, fab_global, hub_override);
    let mut problems = Vec::new();
    for (acct_name, acct_home) in &homes {
        match fleetd_seats::home::sync_agy_account_config(
            acct_name,
            acct_home,
            &shared_cfg,
            shared_hooks.as_deref(),
            hub.as_deref(),
            fleet_home,
            false,
        ) {
            Ok(report) if report.is_ok() => {}
            Ok(report) => problems.push(format_agy_report_fault(acct_name, &report)),
            Err(why) => problems.push(format!("{acct_name}: unreadable ({why})")),
        }
    }
    if problems.is_empty() {
        Check::say(
            AGY_ESTATE_HOMES_NAME,
            OK,
            format!("{} agy account home(s) wired", homes.len()),
        )
    } else {
        Check::new(
            AGY_ESTATE_HOMES_NAME,
            FAULT,
            problems.join("; "),
            AGY_HOME_CONFIG_REMEDY,
            None,
        )
    }
}

/// One check name answering more than one remedy: the incident census bins every FAULT by its check name and runs
/// that name's one remedy, so the second cure could never run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemedyConflict {
    pub name: String,
    /// One entry per remedy CLASS: the `remedy_kind` where a check names one, else the remedy's own words.
    pub remedies: Vec<String>,
}

/// The FAULT-bearing names whose checks answer two DIFFERENT remedies. PURE.
///
/// Only FAULTs are compared, because only FAULTs are what the census bins and runs (an OK, n/a or UNKNOWN reading's
/// advice is not a cure). The identity compared is the check's stable `remedy_kind` where it names one, so a remedy
/// whose text carries its subject (`fleet seat resume <this seat>`) is one class across seats, and the remedy's own
/// words otherwise, so a planted second remedy under one name still fails.
pub fn remedy_conflicts(checks: &[Check]) -> Vec<RemedyConflict> {
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for c in checks.iter().filter(|c| c.verdict == FAULT) {
        let identity = if c.remedy_kind.trim().is_empty() {
            c.remedy.trim()
        } else {
            c.remedy_kind.trim()
        };
        if identity.is_empty() {
            continue;
        }
        let held = by_name.entry(c.name.as_str()).or_default();
        if !held.contains(&identity) {
            held.push(identity);
        }
    }
    by_name
        .into_iter()
        .filter(|(_, remedies)| remedies.len() > 1)
        .map(|(name, remedies)| RemedyConflict {
            name: name.to_string(),
            remedies: remedies.into_iter().map(str::to_owned).collect(),
        })
        .collect()
}

/// The one-name-one-remedy rule as a refusal, naming each name and every remedy it answers.
pub fn names_answer_one_remedy(checks: &[Check]) -> Result<(), String> {
    let conflicts = remedy_conflicts(checks);
    if conflicts.is_empty() {
        return Ok(());
    }
    let said: Vec<String> = conflicts
        .iter()
        .map(|c| {
            let remedies: Vec<String> = c.remedies.iter().map(|r| format!("\"{r}\"")).collect();
            format!("`{}` answers {}", c.name, remedies.join(" and "))
        })
        .collect();
    Err(format!(
        "the incident census bins FAULTs by check name, so one of these remedies can never run: {}",
        said.join("; ")
    ))
}

pub const UNREAD_SETTINGS_NAME: &str = "unread settings";
const UNREAD_SETTINGS_REMEDY: &str =
    "`fleet settings diff` lists them; `fleet settings revert <KEY> --because TEXT` removes each";

/// Report every key present in `settings.json` (and per-project overrides) that this release's catalog no longer
/// knows, naming the user's stored value and what now stands in its place. Never mutates `settings.json`.
pub fn unread_settings_check(fleet_global: &Path) -> Check {
    use fleetd_store::settings::{
        catalog::Catalog,
        products::{format_unread_notice, Product},
    };
    let product = Product::fleet(fleet_global, None, Catalog::shipped_fleet_arc());
    match product.unread_entries_checked() {
        Err(why) => Check::unknown(UNREAD_SETTINGS_NAME, format!("settings.json {why}")),
        Ok(entries) => match format_unread_notice(&entries) {
            None => Check::say(
                UNREAD_SETTINGS_NAME,
                OK,
                "no unknown or retired settings in settings.json",
            ),
            Some(notice) => Check::new(
                UNREAD_SETTINGS_NAME,
                FAULT,
                notice,
                UNREAD_SETTINGS_REMEDY,
                None,
            ),
        },
    }
}

/// The estate's `orca projects` check over one read-only host-project sweep (fleetd_seats::hostprojects): FAULT naming
/// each project whose folder is gone, UNKNOWN when the list did not read, n/a when no host keeps projects or none runs.
pub fn orca_projects_check(got: &fleetd_seats::hostprojects::Swept) -> Check {
    const NAME: &str = "orca projects";
    if let Some(why) = &got.unread {
        return Check::unknown(NAME, format!("the project list did not read: {why}"));
    }
    let Some(listed) = got.projects else {
        return Check::say(NAME, NA, got.lines.join("; "));
    };
    if got.missing.is_empty() {
        return Check::say(NAME, OK, format!("{listed} projects, none with a missing folder"));
    }
    let paths: Vec<&str> = got.missing.iter().map(|p| p.path.as_str()).collect();
    Check::new(
        NAME,
        FAULT,
        format!("{} of {listed} projects name a folder that is gone: {}", paths.len(), paths.join(", ")),
        "fleet gc --step orca-projects --apply",
        Some(format!("remove {} project{} through Orca's own remove call; their folders are already gone", paths.len(), if paths.len() == 1 { "" } else { "s" })),
    )
}

/// Hold an assembled check set to the rule, surfacing a breach as a FAULT of its own: a future check that reuses a
/// name is then caught by the doctor itself rather than by a cure that silently never ran.
pub fn guard_check_names(mut checks: Vec<Check>) -> Vec<Check> {
    if let Err(why) = names_answer_one_remedy(&checks) {
        checks.push(Check::new("doctor check names", FAULT, why, "", None));
    }
    checks
}

fn check_lines(subject: &str, checks: &[Check]) -> Vec<String> {
    let mut lines = Vec::new();
    for c in checks
        .iter()
        .filter(|c| matches!(c.verdict.as_str(), FAULT | UNKNOWN) || (c.verdict == OK && c.name == "this computer"))
    {
        let verdict_word = if c.verdict == OK && c.name == "this computer" { "OK" } else { c.verdict.as_str() };
        let mut line = format!("{subject}: {verdict_word} {}: {}", c.name, c.detail);
        if c.verdict == FAULT && !c.remedy.is_empty() {
            line.push_str(&format!(" -> {}", c.remedy));
        }
        if let Some(would) = c.would_do.as_ref().filter(|s| !s.is_empty()) {
            line.push_str(&format!(" [would do: {would}]"));
        }
        lines.push(line);
    }
    if !checks.iter().any(|c| matches!(c.verdict.as_str(), FAULT | UNKNOWN)) {
        let na = checks.iter().filter(|c| c.verdict == NA).count();
        lines.push(format!("{subject}: no fault in the {} checks that ran ({na} n/a)", checks.len()));
    }
    lines
}

/// This is the COMMON assembled-check boundary: both installed read paths (`fleet doctor`, `fleet seat doctor`) hand
/// their seats and estate here, so the one-name-one-remedy rule is held over the whole assembled set, not merely
/// inside one seat's or the estate's own assembly. A breach renders as its own `doctor check names` FAULT rather than
/// a lost cure.
pub fn render_doctor(
    seats: &[(String, Vec<Check>)],
    estate: Option<&[Check]>,
    retired: &[String],
    unread: bool,
    as_json: bool,
) -> CommandOutput {
    let live = |checks: &[Check]| -> Vec<Check> { checks.iter().filter(|c| !retired.contains(&c.name)).cloned().collect() };
    let seats: Vec<(String, Vec<Check>)> = seats.iter().map(|(seat, checks)| (seat.clone(), live(checks))).collect();
    let seats = seats.as_slice();
    let mut estate_rows: Vec<Check> = estate.map(live).unwrap_or_default();
    let assembled: Vec<Check> = seats
        .iter()
        .flat_map(|(_, rows)| rows.iter().cloned())
        .chain(estate_rows.iter().cloned())
        .collect();
    if let Err(why) = names_answer_one_remedy(&assembled) {
        estate_rows.push(Check::new("doctor check names", FAULT, why, "", None));
    }
    let estate: Option<&[Check]> = if estate.is_some() || !estate_rows.is_empty() {
        Some(estate_rows.as_slice())
    } else {
        None
    };
    let faults = seats
        .iter()
        .flat_map(|(_, rows)| rows)
        .chain(estate.unwrap_or(&[]))
        .filter(|c| c.verdict == FAULT)
        .count();
    let stderr = if unread {
        let verb = if estate.is_some() {
            "fleet doctor"
        } else {
            "fleet seat doctor"
        };
        format!("{verb}: a live set does not read, so the expected set is a floor")
    } else {
        String::new()
    };

    let seats_map: Map<String, Value> = seats
        .iter()
        .map(|(seat, checks)| (seat.clone(), serde_json::to_value(checks).unwrap_or(Value::Null)))
        .collect();
    let recorded = seats.iter().any(|(_, rows)| !rows.iter().all(|c| c.name == "record"));
    let ran = |name: &str| seats.iter().any(|(_, rows)| rows.iter().any(|c| c.name == name)) || retired.iter().any(|r| r == name);
    let not_run: Vec<&str> = UNBUILT_SEAT_CHECKS.into_iter().filter(|name| recorded && !ran(name)).collect();
    let mut payload_map = Map::new();
    if !not_run.is_empty() {
        payload_map.insert("not_run".into(), json!(not_run));
    }
    if let Some(est) = estate {
        payload_map.insert("estate".into(), serde_json::to_value(est).unwrap_or(Value::Null));
    }
    payload_map.insert("faults".into(), json!(faults));
    payload_map.insert("seats".into(), Value::Object(seats_map));
    let payload = Value::Object(payload_map);

    let stdout = if as_json {
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    } else {
        let mut lines = estate.map_or_else(Vec::new, |checks| check_lines("estate", checks));
        for (seat, checks) in seats {
            lines.extend(check_lines(seat, checks));
        }
        let unknown = seats
            .iter()
            .flat_map(|(_, rows)| rows)
            .chain(estate.unwrap_or(&[]))
            .filter(|c| c.verdict == UNKNOWN)
            .count();
        let unrun = if not_run.is_empty() { String::new() } else {
            format!(" in the checks that ran; NOT RUN on any seat ({}, this doctor does not make them yet): {}", not_run.len(), not_run.join(", "))
        };
        lines.push(format!("{} seat(s), {faults} fault(s), {unknown} unknown{unrun}", seats.len()));
        lines.join("\n")
    };

    CommandOutput {
        rc: i32::from(faults > 0),
        stdout,
        stderr,
        payload,
    }
}

/// Outcome of invoking `cv doctor <sid> --json`.
#[derive(Debug, Clone)]
pub enum CvRun {
    Absent,
    TimedOut,
    OsErr(String),
    Done {
        rc: i32,
        stdout: String,
        stderr: String,
    },
}

pub fn run_cv(cv_bin: &str, args: &[&str], timeout: Duration) -> CvRun {
    let mut cmd = Command::new(cv_bin);
    cmd.args(args);
    match fleetd_infra::child::capped(&mut cmd, None, timeout, 4 << 20) {
        Err(e) if e.kind() == ErrorKind::NotFound => CvRun::Absent,
        Err(e) => CvRun::OsErr(crate::doctor_estate::io_class(&e).to_string()),
        Ok(got) if !got.finished() => CvRun::TimedOut,
        Ok(got) => CvRun::Done { rc: got.code().unwrap_or(1), stdout: got.out_text(), stderr: got.err_text() },
    }
}

pub use fleetd_infra::cv::CV_CLAUSE;

use crate::py_g;
use fleetd_infra::json::truthy_opt as value_truthy;

fn resolve_session<R: Fn(&[&str]) -> CvRun>(sid: &str, timeout_s: f64, cv: &R) -> Result<String, String> {
    let sid = sid.trim();
    if sid.chars().count() < 6 {
        return Err("need a session id (or a unique prefix, 6+ chars)".into());
    }
    let stdout = match cv(&["ls", "--json"]) {
        CvRun::Absent => return Err(CV_CLAUSE.into()),
        CvRun::TimedOut => {
            return Err(format!(
                "cv ls did not answer within {}s, so nothing is known about the sessions",
                py_g(timeout_s)
            ))
        }
        CvRun::OsErr(class) => return Err(format!("cv ls: {class}")),
        CvRun::Done { rc, .. } if rc != 0 => return Err(format!("cv ls: rc={rc}")),
        CvRun::Done { stdout, .. } => stdout,
    };
    let Ok(Value::Array(found)) = serde_json::from_str::<Value>(&stdout) else {
        return Err("cv ls: no JSON".into());
    };
    let ids: Vec<String> = found
        .iter()
        .filter_map(|row| row.get("id"))
        .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
        .collect();
    if ids.iter().any(|id| id == sid) {
        return Ok(sid.to_string());
    }
    let mut hits: Vec<&String> = ids.iter().filter(|id| id.starts_with(sid)).collect();
    hits.dedup();
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => Err(format!("unknown session {sid} (not in catalog)")),
        n => Err(format!("ambiguous prefix {sid} matches {n} sessions")),
    }
}

/// The cv program `session doctor` asks, from `sessions.cv_exe`; else its whole answer: off where there is no cv, a fault
/// for a set path that does not run.
pub fn session_doctor_cv(args: &[&str], exe: &str) -> Result<String, CommandOutput> {
    // A wrong word count is answered with the usage, which needs no cv.
    if args.len() != 1 {
        return Ok(String::new());
    }
    match fleetd_infra::cv::cv_here(exe) {
        Ok(Ok(program)) => Ok(program),
        Ok(Err(why)) => Err(CommandOutput::err(1, format!("fleet session doctor: {why}"), json!({ "error": why }))),
        Err(_) => Err(CommandOutput::ok(format!("fleet session doctor: off ({})", fleetd_infra::cv::NO_CV_HERE), json!({ "state": "off" }))),
    }
}

pub fn serve_session_doctor<R>(args: &[&str], timeout_s: f64, cv: R) -> CommandOutput
where
    R: Fn(&[&str]) -> CvRun,
{
    if args.len() != 1 {
        return CommandOutput::err(2, SESSION_DOCTOR_USAGE, json!({ "usage": SESSION_DOCTOR_USAGE }));
    }
    let sid = match resolve_session(args[0], timeout_s, &cv) {
        Ok(sid) => sid,
        Err(why) => {
            return CommandOutput::err(1, format!("fleet session doctor: {why}"), json!({ "error": why }));
        }
    };
    let sid = sid.as_str();
    let fail = |msg: String, payload: Value| CommandOutput::err(1, format!("fleet session doctor: {msg}"), payload);
    match cv(&["doctor", sid, "--json"]) {
        CvRun::Absent => fail(CV_CLAUSE.into(), json!({ "error": "cv_absent" })),
        CvRun::TimedOut => fail("cv doctor failed (TimeoutExpired)".into(), json!({ "error": "cv_timeout" })),
        CvRun::OsErr(class) => fail(format!("cv doctor failed ({class})"), json!({ "error": "cv_os_error", "class": class })),
        CvRun::Done { rc, stdout, stderr } => {
            if rc != 0 {
                let msg = if !stderr.trim().is_empty() { stderr.trim() } else { stdout.trim() };
                return fail(format!("cv doctor failed: {msg}"), json!({ "error": "cv_failed", "rc": rc, "detail": msg }));
            }
            let trimmed = stdout.trim();
            let doc: Value = if trimmed.is_empty() {
                json!({})
            } else {
                serde_json::from_str(trimmed).unwrap_or_else(|_| json!({}))
            };
            let compacted = value_truthy(doc.get("compactions"))
                || value_truthy(doc.get("compact_boundaries"));
            let mut kinds = vec![if compacted { "compacted" } else { "normal" }];
            if value_truthy(doc.get("forked_from")) || value_truthy(doc.get("forkedFrom")) {
                kinds.push("forked");
            }
            let short_sid: String = sid.chars().take(12).collect();
            let mut lines = vec![
                format!("fleet session doctor {short_sid}"),
                format!("  kind: {}", kinds.join(" / ")),
            ];
            if let Some(first) = trimmed.lines().next().filter(|l| !l.is_empty()) {
                lines.push(format!("  cv doctor: {first}"));
            }
            lines.push(
                "  lane: checkpoint/port as needed (basic: live-pane and memory-only classification not moved)"
                    .to_string(),
            );
            CommandOutput::ok(
                lines.join("\n"),
                json!({
                    "sid": sid,
                    "kind": kinds,
                    "cv_doctor": doc,
                }),
            )
        }
    }
}
