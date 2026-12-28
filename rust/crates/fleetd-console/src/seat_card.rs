//! - nine green/yellow/red trait badges per seat (hooks, rules, skills, MCPs, carry, project, face, name, cred
//!   home), each read from the seat's own files, opened without following a symlink and bounded; the waiter badge;
//!   and the harness badge, the seat-harness pass's last reading against the board's lag bound ([`eval_harness`]);
//! - a TEST seat's end date: a stopped test seat past it is archived into the archive book
//!   ([fleetd_seats::record::archive_mark]), where the gatherer reads Archived, never a field on the seat record.

pub use crate::backing::{read_face_book as faces, Faces};
use crate::backing::{read_cached_bounded_bytes, ReadError};
pub(crate) use crate::seat_carry::{eval_carry, CarrySnapshot};
use fleetd_seats::lifecycle::parse_ts_epoch;
use fleetd_seats::record::{archive_mark, archive_read, judge_names, valid_name, NameRow, CANONICAL, KEPT};
use serde_json::{json, Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The twelve traits, in the order a row draws them.
pub const TRAITS: [&str; 12] = ["hooks", "rules", "skills", "mcps", "carry", "project", "face", "name", "cred_home", "waiter", "harness", "isolation"];

/// The writer the end-date archive names in the book (by and role).
pub const AUTO_ARCHIVE_BY: (&str, &str) = ("fleet-console", "auto-archive");

pub(crate) enum SettingsRead { NoHome, Missing(PathBuf), Ready(PathBuf, Map<String, Value>), Broken(String) }

fn safe_seat_name(seat: &str) -> bool { valid_name(seat) && !seat.contains("..") }

fn read_regular_bounded(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    said(path, max_bytes, read_cached_bounded_bytes(path, max_bytes).map(|arc| arc.to_vec()))
}

fn said(path: &Path, max_bytes: usize, read: Result<Vec<u8>, ReadError>) -> Result<Option<Vec<u8>>, String> {
    match read {
        Ok(bytes) => Ok(Some(bytes)),
        Err(ReadError::NotFound) => Ok(None),
        Err(ReadError::TooLarge) => Err(format!("{} exceeds {max_bytes} byte bound", path.display())),
        Err(ReadError::Io(e)) if e.contains("not a regular file") => {
            Err(format!("{} is not a regular file", path.display()))
        }
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn read_json_object(path: &Path, max_bytes: usize) -> Result<Option<Map<String, Value>>, String> {
    json_object(path, read_regular_bounded(path, max_bytes)?)
}

fn json_object(path: &Path, bytes: Option<Vec<u8>>) -> Result<Option<Map<String, Value>>, String> {
    let Some(bytes) = bytes else { return Ok(None) };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(format!("{} is not a JSON object", path.display())),
        Err(e) => Err(format!("{} invalid JSON: {e}", path.display())),
    }
}

pub(crate) fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    read_regular_bounded(path, max_bytes)
}

pub(crate) fn read_json_doc(path: &Path, max_bytes: usize) -> Result<Option<Map<String, Value>>, String> {
    read_json_object(path, max_bytes)
}

/// A file that is present as a regular file (not a symlink), by its metadata alone: Ok(false) when absent.
pub(crate) fn regular_file_present(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(format!("{} is a symlink", path.display())),
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
    }
}

pub(crate) fn str_opt<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn badge(color: &str, detail: impl Into<String>) -> Value {
    json!({"color": color, "detail": detail.into()})
}

/// A yellow badge that states a fact nobody is to act on (a name waiting for the owner's word, a program with no hooks):
/// the Agents page keeps it out of "Not all right", so nothing watches it.
pub(crate) fn badge_standing(detail: impl Into<String>) -> Value {
    json!({"color": "yellow", "detail": detail.into(), "standing": true})
}

/// A part this seat's program does not have: no sign, nothing asked, and said as "not in this program".
pub(crate) fn badge_absent(detail: impl Into<String>) -> Value {
    json!({"color": "yellow", "detail": detail.into(), "standing": true, "absent": true})
}

pub fn dots_of(page: &crate::backing::PageData) -> Result<Vec<fleetd_seats::seatdots::SeatDots>, String> {
    if page.state != "ok" || page.facts.get("records").and_then(Value::as_array).is_none() {
        let why = page.sources.iter().find_map(|s| s.why.as_deref()).filter(|w| !w.is_empty()).unwrap_or("no records");
        return Err(format!("the seat cards did not read: {why}"));
    }
    Ok(crate::pages_people_trace::signs(page).into_iter().map(|(seat, state, faults, unread)| {
        let mut dots = Map::new();
        for f in faults {
            let said = if f.why.is_empty() { f.words } else { format!("{}: {}", f.words, f.why) };
            dots.insert(f.key.to_owned(), badge(if f.tone == "bad" { "red" } else { "yellow" }, said));
        }
        for (key, why) in unread {
            dots.entry(key).or_insert_with(|| badge("unknown", why));
        }
        fleetd_seats::seatdots::SeatDots { seat, state, dots }
    }).collect())
}

pub(crate) fn non_empty_len(val: Option<&Value>) -> Option<usize> {
    match val {
        Some(Value::Object(m)) if !m.is_empty() => Some(m.len()),
        Some(Value::Array(a)) if !a.is_empty() => Some(a.len()),
        _ => None,
    }
}

fn eval_settings(config_home: Option<&str>, max_bytes: usize) -> SettingsRead {
    let Some(home) = config_home else { return SettingsRead::NoHome };
    let dir = PathBuf::from(home);
    match read_json_object(&dir.join("settings.json"), max_bytes) {
        Ok(Some(map)) => SettingsRead::Ready(dir, map),
        Ok(None) => SettingsRead::Missing(dir),
        Err(why) => SettingsRead::Broken(why),
    }
}

/// The badges for one seat (`{"hooks": {"color", "detail"}, ...}`). `stem` is the record's file stem, the carry key
/// when the seat name is not a safe file name.
pub fn traits(seat: &str, stem: &str, rec: &Map<String, Value>, state_root: &Path, global_dir: &Path, faces: &Faces, live: &crate::seat_culture::Live) -> Value {
    traits_cached((seat, stem, rec), (state_root, global_dir), faces, live, None, None, None, &HostIsolation::read(global_dir))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn traits_cached(
    who: (&str, &str, &Map<String, Value>),
    roots: (&Path, &Path),
    faces: &Faces,
    live: &crate::seat_culture::Live,
    hub_snap: Option<&crate::seat_culture::HubSnapshot>,
    carry_snap: Option<&CarrySnapshot>,
    state: Option<&str>,
    host_isolation: &HostIsolation,
) -> Value {
    let ((seat, _stem, rec), (state_root, global_dir)) = (who, roots);
    let (waiter, culture, max_bytes) = (&live.waiter, &live.culture, live.max_bytes);
    let pi_cfg = if str_opt(rec, "config_home").is_none() { fleetd_seats::recipe::pi_config_dir(rec) } else { None };
    let config_home = str_opt(rec, "config_home").or(pi_cfg.as_deref());
    let opencode = crate::seat_culture::OpenCodeHome::of(rec, config_home, seat, global_dir);
    // OpenCode's login and Devin's are never in their config home.
    let elsewhere = opencode.is_some() || crate::seat_culture::vendor_cli_word(rec) == Some("devin");
    let vendor_cred = if str_opt(rec, "cred_home").is_none() && (config_home.is_none() || elsewhere) {
        crate::seat_culture::vendor_cred_home(rec, culture, opencode.as_ref())
    } else { None };
    let cred_home = str_opt(rec, "cred_home").or(vendor_cred.as_deref().and_then(Path::to_str)).or(config_home);
    let login_store = opencode.as_ref().map(|_| crate::seat_culture::OpenCodeHome::LOGIN_STORE);
    let worktree = str_opt(rec, "worktree").or_else(|| str_opt(rec, "directory"));
    let project = str_opt(rec, "project");
    let settings = match culture.hooks_home(rec, config_home) {
        Some(home) => eval_settings(Some(&home.to_string_lossy()), max_bytes),
        None => eval_settings(None, max_bytes),
    };
    let local_carry = if carry_snap.is_none() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        Some(CarrySnapshot::load(state_root, global_dir, max_bytes, now))
    } else {
        None
    };
    let carry_ref = carry_snap.or(local_carry.as_ref()).expect("carry snapshot");
    let effective_state = state.or_else(|| str_opt(rec, "state")).or_else(|| str_opt(rec, "status")).unwrap_or("");
    // The badge asks the state this row states, never a mirror the record carries beside it: an empty state is no state.
    let stated_state = (!effective_state.is_empty()).then_some(effective_state);
    json!({
        "hooks": crate::seat_culture::eval_hooks(rec, config_home, &settings, max_bytes, culture, opencode.as_ref()),
        "rules": eval_rules((seat, rec), config_home, worktree, max_bytes, culture, opencode.as_ref()),
        "skills": crate::seat_culture::eval_skills(rec, config_home, culture, hub_snap),
        "mcps": crate::seat_culture::eval_mcps(rec, config_home, worktree, &settings, max_bytes, culture, opencode.as_ref()),
        "carry": eval_carry(seat, rec, effective_state, carry_ref, max_bytes),
        "project": eval_project(project, worktree),
        "face": eval_face(seat, rec, faces),
        "name": match culture.names.as_ref().and_then(|names| names.get(seat)) {
            Some(row) => eval_name(row),
            None => judge_names(global_dir, [(seat, Ok(Some(rec)))]).first().map_or_else(|| badge("yellow", "not judged"), eval_name),
        },
        "cred_home": eval_cred_home((seat, rec), cred_home, login_store, (state_root, global_dir), max_bytes),
        "waiter": crate::seat_culture::eval_waiter(waiter, rec, stated_state),
        "isolation": eval_isolation_with(
            seat,
            &host_isolation.policy,
            &host_isolation.support,
            fleetd_infra::peer::effective_uid(),
            &fleetd_infra::os_user::lookup_system_user,
        ),
    })
}

pub(crate) struct HostIsolation {
    support: fleetd_infra::os_user::HostSupport,
    policy: Result<fleetd_infra::os_user::IsolationPolicy, String>,
}

impl HostIsolation {
    pub(crate) fn read(global_dir: &Path) -> Self {
        HostIsolation {
            support: fleetd_infra::os_user::live_host_support(),
            policy: fleetd_infra::os_user::IsolationPolicy::load_from_settings_file(&global_dir.join("settings.json")),
        }
    }
}

pub fn eval_isolation_with(
    seat: &str,
    policy: &Result<fleetd_infra::os_user::IsolationPolicy, String>,
    support: &fleetd_infra::os_user::HostSupport,
    served_uid: u32,
    lookup: &dyn Fn(&str) -> io::Result<Option<fleetd_infra::account::PasswdEntry>>,
) -> Value {
    use fleetd_infra::os_user::SeatIsolationStatus;
    match fleetd_infra::os_user::seat_isolation_status(seat, policy, support, served_uid, lookup) {
        SeatIsolationStatus::NotEnrolledSupported => {
            badge("green", "shared login (not enrolled in seats.isolated_seats)")
        }
        SeatIsolationStatus::NotEnrolledUnsupportedHost(why) => {
            badge_standing(format!("unsupported host: {why}"))
        }
        SeatIsolationStatus::Unreadable(why) => {
            badge("red", format!("isolation settings unreadable: {why}"))
        }
        SeatIsolationStatus::EnrolledUnsupportedHost(why) => {
            badge("red", format!("isolation unsupported on this host: {why}"))
        }
        SeatIsolationStatus::Misconfigured(why) => {
            badge("red", format!("isolation misconfigured: {why}"))
        }
        SeatIsolationStatus::Ready { user, uid } => {
            badge("green", format!("isolated as OS user {user} (uid {uid})"))
        }
    }
}

/// The harness badge: the seat's last reading by the seat-harness pass, judged against the board's lag bound
/// (fleetd_seats::versionlag::harness_badge), from the walk's `versions` reading (crate::seat_walk::versions). A
/// bound that did not resolve reads yellow with its reason.
pub fn eval_harness(seat: &str, versions: &Value, now: f64) -> Value {
    let bound = versions.get("bound").and_then(|b| Some(fleetd_seats::versionlag::LagBound {
        releases: b.get("releases")?.as_u64()?,
        days: b.get("days")?.as_u64()?,
    }));
    let Some(bound) = bound else {
        return badge("yellow", format!("UNKNOWN: {}", versions.get("why").and_then(Value::as_str).unwrap_or("no lag bound read")));
    };
    let (color, detail) = fleetd_seats::versionlag::harness_badge(seat, versions.get("harness").and_then(|h| h.get(seat)), now, bound);
    badge(color, detail)
}

/// The rules badge: red when the seat's guide, in the file its own program reads, is missing or not the selected culture's
/// (`Culture::guide`); else green on the first rules file its program finds, naming the file the guide is in.
fn eval_rules(
    (seat, rec): (&str, &Map<String, Value>),
    config_home: Option<&str>,
    worktree: Option<&str>,
    max_bytes: usize,
    culture: &crate::seat_culture::Culture,
    opencode: Option<&crate::seat_culture::OpenCodeHome>,
) -> Value {
    if rec.get("rules") == Some(&Value::Bool(false)) {
        return badge("red", "rules disabled on seat record");
    }
    let guide = match culture.guide(seat, rec) {
        Ok(path) => path.map(|path| format!("fleet's guide in {}", path.display())),
        Err(why) => return badge("red", why),
    };
    let mut roots: Vec<(PathBuf, &[&str])> = Vec::new();
    if let Some(ch) = config_home {
        // OpenCode discovers AGENTS.md before CLAUDE.md in every rules folder (opencode 2.4.4 instruction
        // discovery: its `PiH` is ["AGENTS.md", "CLAUDE.md"]); a harness with no such evidence keeps CLAUDE.md first.
        let names: &[&str] = match crate::seat_culture::vendor_cli_word(rec) {
            Some("opencode") => &["AGENTS.md", "CLAUDE.md", "GEMINI.md"],
            _ => &["CLAUDE.md", "AGENTS.md", "GEMINI.md"],
        };
        roots.push((PathBuf::from(ch), names));
    }
    if let Some(wt) = worktree {
        roots.push((PathBuf::from(wt), &["AGENTS.md", "CLAUDE.md"]));
    }
    roots.extend(crate::seat_culture::vendor_rules_roots(rec, config_home, culture, opencode));
    if roots.is_empty() {
        return if rec.get("rules") == Some(&Value::Bool(true)) || str_opt(rec, "rules").is_some() || non_empty_len(rec.get("rules")).is_some() {
            badge("green", "rules declared on seat record")
        } else {
            badge("yellow", "unproven: no config_home or worktree set")
        };
    }
    let mut err_seen: Option<String> = None;
    for (dir, names) in roots {
        for fname in names {
            match read_regular_bounded(&dir.join(fname), max_bytes) {
                Ok(Some(bytes)) if bytes.iter().any(|b| !b.is_ascii_whitespace()) => return badge("green", match &guide {
                    Some(guide) => format!("{fname} present; {guide}"),
                    None => format!("{fname} present"),
                }),
                Ok(Some(_)) if guide.is_some() => {}
                Ok(Some(_)) => {
                    err_seen.get_or_insert_with(|| format!("{fname} is empty"));
                }
                Ok(None) => {}
                Err(why) => err_seen = Some(why),
            }
        }
    }
    match (err_seen, guide) {
        (Some(why), _) => badge("red", format!("rules file unreadable: {why}")),
        (None, Some(guide)) => badge("green", guide),
        // Red only while a start would bring one: else the advice to relaunch cures nothing.
        (None, None) if culture.writes_no_guide(seat, rec) => badge_standing("no rules file in its folders, and fleet's culture here writes no guide"),
        (None, None) => badge("red", "no rules file found in config_home/worktree"),
    }
}

fn eval_project(project: Option<&str>, worktree: Option<&str>) -> Value {
    let Some(proj) = project else { return badge("red", "no project assigned") };
    match worktree {
        // A checkout may be a symlink to its real folder, so the link is followed; a link to nothing is missing.
        Some(wt) => match (fs::metadata(wt), fs::read_link(wt)) {
            (Ok(m), Ok(to)) if m.is_dir() => badge("green", format!("{proj} (worktree present, a link to {})", to.display())),
            (Ok(m), Err(_)) if m.is_dir() => badge("green", format!("{proj} (worktree present)")),
            (_, Ok(to)) => badge("red", format!("{proj}: worktree missing ({wt}, a link to {})", to.display())),
            _ => badge("red", format!("{proj}: worktree missing ({wt})")),
        },
        None => badge("green", proj),
    }
}

fn eval_face(seat: &str, rec: &Map<String, Value>, faces: &Faces) -> Value {
    match faces {
        Faces::Broken(why) => return badge("red", format!("faces.json unreadable: {why}")),
        Faces::Ready(map) => {
            if let Some(f) = map.get(seat).map(|f| f.trim()).filter(|f| !f.is_empty()) {
                return badge("green", f);
            }
        }
        Faces::Absent => {}
    }
    match rec.get("face") {
        Some(Value::String(s)) if !s.trim().is_empty() => badge("green", s.trim()),
        Some(Value::String(_)) | Some(Value::Bool(false)) => badge("red", "face missing"),
        _ => badge("yellow", "no face claimed"),
    }
}

/// The name badge, by the one judge `fleet seat names --check` answers from (fleetd_seats::record::judge_names). A name off the
/// pattern is said, not acted on: nothing renames a seat without the owner's word.
fn eval_name(row: &NameRow) -> Value {
    if !valid_name(&row.seat) {
        return badge("red", format!("invalid seat name: {:?}", row.seat));
    }
    if matches!(row.class, CANONICAL | KEPT) { badge("green", row.said()) } else { badge_standing(row.said()) }
}

/// The cred home is a real directory (or a symlink resolving to one) holding a settings or credential file.
fn eval_cred_home(
    (seat, rec): (&str, &Map<String, Value>),
    cred_home: Option<&str>,
    login_store: Option<&str>,
    (state_root, global_dir): (&Path, &Path),
    max_bytes: usize,
) -> Value {
    let Some(home) = cred_home else { return badge("red", "no cred_home configured") };
    let dir = Path::new(home);
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return badge("red", format!("cred_home missing: {home}")),
        Err(e) => return badge("red", format!("cred_home unreadable: {e}")),
    };
    let is_dir = if meta.file_type().is_symlink() {
        match fs::metadata(dir) {
            Ok(target) => target.is_dir(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return badge("red", format!("cred_home symlink target missing: {home}")),
            Err(e) => return badge("red", format!("cred_home unreadable: {e}")),
        }
    } else { meta.is_dir() };
    if !is_dir { return badge("red", "cred_home is not a directory"); }
    if crate::seat_culture::vendor_cli_word(rec) == Some("agy") {
        return eval_agy_login(seat, rec, state_root, global_dir, max_bytes);
    }
    let mut err_seen: Option<String> = None;
    for fname in ["settings.json", ".credentials.json", "auth.json", "key.json", "oauth_creds.json", "credentials.toml"] {
        match regular_file_present(&dir.join(fname)) {
            Ok(true) => return badge("green", format!("cred_home verified ({fname})")),
            Ok(false) => {}
            Err(why) => err_seen = Some(why),
        }
    }
    let store = login_store.map(|f| (f, regular_file_present(&dir.join(f))));
    if let Some((_, Err(why))) = &store { err_seen = Some(why.clone()); }
    match (err_seen, store) {
        (Some(why), _) => badge("red", format!("cred_home file not a regular file: {why}")),
        (None, Some((f, Ok(true)))) => badge_standing(format!("login store present ({f}); a stat cannot show a login is in it")),
        (None, Some((f, _))) => badge("red", format!("login missing: no {f} in {home}")),
        (None, None) => badge("yellow", "cred_home exists, no credential/settings file yet"),
    }
}

fn eval_agy_login(seat: &str, rec: &Map<String, Value>, state_root: &Path, global_dir: &Path, max_bytes: usize) -> Value {
    if let Some(refusal) = fleetd_seats::health::active_agy_signin_refusal(state_root, global_dir, seat, rec, max_bytes) {
        return badge("red", format!("{}: {}", fleetd_seats::health::NEEDS_SIGNIN, refusal.why));
    }
    let standing = || badge_standing("no turn yet on this login");
    let Some(session) = str_opt(rec, "session") else { return standing() };
    let counters_path = fleetd_seats::gather::counters_path(global_dir, session);
    let counters = match read_json_object(&counters_path, max_bytes) {
        Ok(Some(counters)) => counters,
        Ok(None) => return standing(),
        Err(_) => return badge("yellow", "its last turn could not be read"),
    };
    let Some(ended) = counters.get("turn-ended-at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0) else {
        return standing();
    };
    let Some(started) = rec.get("started_at").and_then(Value::as_f64).filter(|t| t.is_finite()) else {
        return badge_standing("not known: when this agent was started is not on record");
    };
    if ended <= started { return standing(); }
    let switched = match read_json_object(&global_dir.join(".state/autoswitch.json"), max_bytes) {
        Ok(Some(doc)) => doc
            .get("agy")
            .and_then(|agy| agy.get(seat))
            .and_then(|entry| entry.get("at"))
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite()),
        Ok(None) => None,
        Err(_) => return badge("yellow", "its last account switch could not be read"),
    };
    if switched.is_some_and(|at| ended <= at) {
        return standing();
    }
    badge("green", format!("worked at {}", fleetd_infra::time::epoch_ts_f64(ended)))
}

fn parse_end(val: &Value) -> Option<(f64, String)> {
    match val {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|f| (f, n.to_string())),
        Value::String(s) => {
            let raw = s.trim();
            if raw.is_empty() {
                return None;
            }
            if let Ok(num) = raw.parse::<f64>() {
                return num.is_finite().then(|| (num, raw.to_owned()));
            }
            let stripped = raw.strip_suffix("+00:00").or_else(|| raw.strip_suffix("+0000")).unwrap_or(raw);
            let had_z = stripped.ends_with(['Z', 'z']);
            let body = stripped.trim_end_matches(['Z', 'z']);
            let clean = match body.split_once('.') {
                Some((head, frac)) if frac.bytes().all(|b| b.is_ascii_digit()) => head,
                _ => body,
            };
            let norm = if had_z { format!("{clean}Z") } else { clean.to_owned() };
            parse_ts_epoch(&norm).map(|ep| (ep, raw.to_owned()))
        }
        _ => None,
    }
}

/// A TEST seat's end date (owner ask (d): "a test seat is created with an end date and archives itself"): `(field, epoch, as written)`.
pub fn test_end(rec: &Map<String, Value>) -> Option<(&'static str, f64, String)> {
    let test = rec.get("test");
    let scoped = test.and_then(Value::as_object).map(|m| (m, &["end_date", "until", "expires_at"][..]));
    let top = (test == Some(&Value::Bool(true)) || scoped.is_some()).then_some((rec, &["end_date", "expires_at"][..]));
    for (map, keys) in [scoped, top].into_iter().flatten() {
        for key in keys {
            if let Some((ep, raw)) = map.get(*key).and_then(parse_end) {
                return Some((key, ep, raw));
            }
        }
    }
    None
}

/// The archive book's one lock (`fleetd_seats::record::archive_lock`), shared with `fleet seat archive` and the gc sweep.
pub(crate) fn lock_archive(global_dir: &Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    fleetd_seats::record::archive_lock(global_dir)
}

/// Archive a stopped test seat past its end date into the archive book: `Some(because)` when this call archived it. Any
/// archive record already in the book, standing or ended, is the owner's decision and stands: an unarchived seat is never
/// re-archived by its old end date, and an unreadable book archives nothing.
pub fn archive_if_ended(global_dir: &Path, seat: &str, rec: &Map<String, Value>, state: &str, now: f64) -> Option<String> {
    archive_if_ended_with(global_dir, seat, rec, state, now, || {})
}

fn archive_if_ended_with(
    global_dir: &Path,
    seat: &str,
    rec: &Map<String, Value>,
    state: &str,
    now: f64,
    before_lock: impl FnOnce(),
) -> Option<String> {
    let (field, end, raw) = test_end(rec)?;
    if end > now || !fleetd_seats::state::proven_stopped(state) || !safe_seat_name(seat) || !matches!(archive_read(global_dir, seat), Ok(None)) {
        return None;
    }
    before_lock();
    let _guard = lock_archive(global_dir).ok()?;
    if !matches!(archive_read(global_dir, seat), Ok(None)) {
        return None;
    }
    let because = format!("test seat {field} passed ({raw})");
    archive_mark(global_dir, seat, &because, AUTO_ARCHIVE_BY.0, AUTO_ARCHIVE_BY.1, now).ok().map(|_| because)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seat_culture::Culture;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("g5-seat-card-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn rec(harness: &str, cli: &str) -> Map<String, Value> {
        json!({"seat": "fleet-alpha", "harness": harness, "cli": cli}).as_object().cloned().unwrap()
    }

    /// A culture that writes no guide leaves no red that a relaunch would not cure; a guide really missing stays red.
    #[test]
    fn rules_are_red_only_where_a_start_would_write_them() {
        let dir = tmp("rules-15434");
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let culture = Culture { guides: Some(fleetd_seats::guide::Reads {
            culture: Some(dir.clone()), seats_dir: dir.join("seats"), user_home: dir.clone(),
            vendor_files: vec!["opencode={seatdir}/opencode/config/fleet-seat-guide.md".into()], ..Default::default()
        }), ..Default::default() };
        let rec = rec("vendor-cli", "opencode");
        let read = || eval_rules(("a", &rec), None, dir.join("work").to_str(), 1 << 20, &culture, None);
        let none = read();
        assert_eq!(none["standing"], json!(true), "{none}");
        put(&dir.join("seat-guides/default.md"), "Work well.\n");
        let missing = read();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(missing["color"] == "red" && missing["detail"].as_str().unwrap().starts_with("no guide at"), "{missing}");
    }

    #[test]
    fn rules_read_the_harness_file_first() {
        let dir = tmp("rules-order");
        put(&dir.join("CLAUDE.md"), "# Claude rules\n");
        put(&dir.join("AGENTS.md"), "# Agents rules\n");
        let home = dir.to_str().unwrap();

        // OpenCode 2.4.4 discovers ["AGENTS.md", "CLAUDE.md"] in each directory (its `PiH`), so a
        // config folder holding both reports AGENTS.md.
        let oc = eval_rules(("a", &rec("vendor-cli", "opencode")), Some(home), None, 1 << 20, &Culture::default(), None);
        assert_eq!(oc["detail"], json!("AGENTS.md present"), "OpenCode reads AGENTS.md first: {oc}");

        // A harness with no evidence of its own keeps the list's existing CLAUDE.md-first order.
        let claude = eval_rules(("a", &rec("claude-proxy", "claude")), Some(home), None, 1 << 20, &Culture::default(), None);
        assert_eq!(claude["detail"], json!("CLAUDE.md present"), "other harnesses keep their order: {claude}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A checkout may be a symlink to its real folder: it is present.
    #[test]
    fn a_symlinked_worktree_reads_present() {
        let dir = tmp("worktree-link");
        let (real, link, dead) = (dir.join("real"), dir.join("link"), dir.join("dead"));
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::os::unix::fs::symlink(dir.join("gone"), &dead).unwrap();
        let read = |p: &Path| eval_project(Some("p"), p.to_str());
        assert_eq!(read(&link)["color"], json!("green"), "{}", read(&link));
        assert_eq!(read(&real)["color"], json!("green"));
        assert_eq!(read(&dead)["color"], json!("red"), "{}", read(&dead));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_if_ended_waits_for_archive_lock_and_preserves_owner_record() {
        const NOW: f64 = 1_780_000_000.0;
        let root = tmp("archive-lock-race");
        let lock_path = root.join(".state/seat-archive/.archive.lock");
        fs::create_dir_all(lock_path.parent().expect("parent")).expect("mkdir");
        let guard = fleetd_infra::fs::LockGuard::try_exclusive(&lock_path).expect("acquire archive lock");
        let root_bg = root.clone();
        let rec_bg: Map<String, Value> = serde_json::from_value(json!({
            "seat": "t-raced",
            "test": true,
            "end_date": "2020-01-01T00:00:00Z"
        }))
        .expect("raced map");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            archive_if_ended_with(&root_bg, "t-raced", &rec_bg, "Gone", NOW, || {
                let _ = entered_tx.send(());
            })
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("auto-archive passed fast-path read and reached archive lock");
        archive_mark(&root, "t-raced", "owner chose this reason", "owner", "owner", NOW - 10.0)
            .expect("owner archive");
        drop(guard);
        let auto_res = handle.join().expect("thread join");
        assert!(auto_res.is_none(), "auto-archive must observe owner record after lock release: {auto_res:?}");
        let saved = archive_read(&root, "t-raced").expect("read").expect("present");
        assert_eq!(saved["by"].as_str(), Some("owner"), "owner archive record must not be overwritten: {saved:?}");
        assert_eq!(saved["because"].as_str(), Some("owner chose this reason"), "{saved:?}");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: login: without surfacing a refused agy sign-in as a red dot and "needs a sign-in" on the board, the owner never sees a signed-out seat.
    #[test]
    fn agy_refused_sign_in_reads_needs_a_sign_in_on_board_and_red_dot() {
        let root = tmp("agy-signin-refusal");
        let cred_dir = root.join("agy-homes/acct2/.gemini");
        fs::create_dir_all(&cred_dir).unwrap();
        let live = crate::seat_culture::Live { max_bytes: 262_144, ..Default::default() };
        let rec: Map<String, Value> = json!({
            "seat": "seat-agy",
            "harness": "vendor-cli",
            "family": "gemini-agy",
            "agent_cmd": "env HOME=/h/agy-homes/acct2 /opt/bin/agy --dangerously-skip-permissions",
            "config_home": cred_dir,
            "session": "sess-agy-refused",
            "started_at": 1000.0,
            "state": "Listening"
        }).as_object().cloned().unwrap();

        // 1. Fake `agy usage --json` refusal recorded in `.state/agy-usage.json` (zero login files in cred_dir).
        put(&root.join(".state/agy-usage.json"), &json!({
            "v": 1, "at": 1200.0, "bucket": "gemini-weekly", "source": "orca", "active_account_id": "id-1",
            "accounts": [
                {"name": "acct1", "account_id": "id-1", "ambient": true, "remaining": 0.5, "read_at": 1200.0, "why": null},
                {"name": "acct2", "account_id": "id-2", "ambient": false, "read_at": 1100.0, "why": "Orca last read it 2.0h ago; its registered home acct2 did not read (agy usage --json exited 1: Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.)"}
            ]
        }).to_string());

        let tr = traits("seat-agy", "seat-agy", &rec, &root, &root, &Faces::Absent, &live);
        assert_eq!(tr["cred_home"]["color"], json!("red"), "refused sign-in must make cred_home dot red: {}", tr["cred_home"]);
        assert!(
            tr["cred_home"]["detail"].as_str().unwrap_or("").starts_with("needs a sign-in: "),
            "detail must start with needs a sign-in: {}", tr["cred_home"]
        );

        // The Agents page says it in the row, whichever address of the three former tabs leads to it.
        let mut row = rec.clone();
        row.insert("traits".into(), tr);
        row.insert("dots".into(), json!({"health": {"verdict": "firing", "reading": "api since 00:20: needs a sign-in: Error: Please sign in to view account usage."}}));
        let mut facts = Map::new();
        facts.insert("records".into(), json!([Value::Object(row)]));
        let page = crate::backing::PageData::ready(
            vec![crate::backing::SourceReport::ready("seat records", &root, true, 1)],
            facts,
        );
        for tab in ["now", "all", "setup"] {
            let mut q = Map::new();
            q.insert("tab".into(), json!(tab));
            let html = crate::pages_people_trace::draw(&page, None, &q);
            assert!(html.contains(r#"<span class="wr"><span class="bad">needs to sign in</span>"#), "tab={tab}: red, in its row: {html}");
            q.insert("seat".into(), page.facts["records"][0]["seat"].clone());
            let html = crate::pages_people_trace::draw(&page, None, &q);
            assert!(html.contains("Sign its account in, under Capacity, Accounts."), "tab={tab}: and what to do: {html}");
        }

        // 2. Recorded pane refusal in `.state/agy-sign-in.json` also turns dot red when agy-usage.json is absent.
        let _ = fs::remove_file(root.join(".state/agy-usage.json"));
        fleetd_seats::health::record_agy_signin_refusal(&root, "seat-agy", 1250.0, "pane", "Authentication required. Please visit the URL to log in").unwrap();
        let tr2 = traits("seat-agy", "seat-agy", &rec, &root, &root, &Faces::Absent, &live);
        assert_eq!(tr2["cred_home"]["color"], json!("red"), "recorded pane refusal must turn dot red: {}", tr2["cred_home"]);
        assert!(tr2["cred_home"]["detail"].as_str().unwrap_or("").contains("needs a sign-in: Authentication required"), "{}", tr2["cred_home"]);

        // 3. A finished turn newer than the refusal clears the red dot and turns it green ("worked at ...").
        put(&fleetd_seats::gather::counters_path(&root, "sess-agy-refused"), &json!({"turn-ended-at": 1300.0}).to_string());
        let tr3 = traits("seat-agy", "seat-agy", &rec, &root, &root, &Faces::Absent, &live);
        assert_eq!(tr3["cred_home"]["color"], json!("green"), "newer finished turn must clear red refusal dot to green: {}", tr3["cred_home"]);

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: login: a working agy seat pages its owner yellow, or an agy seat switched since its last turn reads falsely green
    #[test]
    fn agy_cred_home_judges_by_finished_turn_on_present_login() {
        let root = tmp("agy-cred-home");
        let cred_dir = root.join("agy-homes/acct2/.config");
        fs::create_dir_all(&cred_dir).unwrap();
        let live = crate::seat_culture::Live { max_bytes: 262_144, ..Default::default() };
        let (base_ts, session) = (1_798_152_900.0, "sess-agy-1");
        let (counters, autoswitch) = (fleetd_seats::gather::counters_path(&root, session), root.join(".state/autoswitch.json"));
        let read = |started_at: f64, cfg: &Path, sess: Option<&str>| {
            let mut m = json!({"seat": "fleet-demojc", "harness": "vendor-cli", "family": "gemini-agy", "agent_cmd": "/opt/bin/agy", "config_home": cfg, "started_at": started_at});
            if let Some(s) = sess { m["session"] = json!(s); }
            traits("fleet-demojc", "fleet-demojc", m.as_object().unwrap(), &root, &root, &Faces::Absent, &live)["cred_home"].clone()
        };
        let ended = base_ts + 200.0;
        let waiting = badge_standing("no turn yet on this login");
        put(&counters, &json!({"turn-ended-at": ended}).to_string());
        put(&autoswitch, &json!({"agy": {"fleet-demojc": {"at": base_ts + 50.0}}}).to_string());
        // Finished turn newer than both started_at and autoswitch.json agy.<seat>.at -> green "worked at <time>".
        assert_eq!(read(base_ts + 100.0, &cred_dir, Some(session)), json!({"color": "green", "detail": format!("worked at {}", fleetd_infra::time::epoch_ts_f64(ended))}));
        // Account switched at or after last turn -> badge_standing (not green).
        for at in [ended, ended + 10.0] {
            put(&autoswitch, &json!({"agy": {"fleet-demojc": {"at": at}}}).to_string());
            assert_eq!(read(base_ts + 100.0, &cred_dir, Some(session)), waiting);
        }
        // Restarted since last turn or no session known -> badge_standing.
        put(&autoswitch, &json!({"agy": {"fleet-demojc": {"at": base_ts + 50.0}}}).to_string());
        assert_eq!(read(ended + 5.0, &cred_dir, Some(session)), waiting);
        assert_eq!(read(base_ts + 100.0, &cred_dir, None), waiting);
        // Missing cred_home stays red even when a turn finished.
        assert_eq!(read(base_ts + 100.0, &root.join("agy-homes/gone"), Some(session))["color"], json!("red"));
        // Non-agy harness stays unchanged.
        let claude_dir = root.join("claude-home");
        put(&claude_dir.join("settings.json"), "{}");
        let claude_rec: Map<String, Value> = json!({"seat": "fleet-demotb-claude", "harness": "claude-native", "config_home": claude_dir}).as_object().cloned().unwrap();
        assert_eq!(traits("fleet-demotb-claude", "fleet-demotb-claude", &claude_rec, &root, &root, &Faces::Absent, &live)["cred_home"], json!({"color": "green", "detail": "cred_home verified (settings.json)"}));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seat_card_reports_unsupported_host_and_isolation_status() {
        let root = tmp("iso-card");
        let settings_path = root.join("settings.json");
        put(
            &settings_path,
            &json!({
                fleetd_infra::os_user::ISOLATED_SEATS_KEY: ["seat-a", "seat-missing"],
                fleetd_infra::os_user::OS_USER_MAP_KEY: ["seat-a=stage_a"],
            })
            .to_string(),
        );
        let supported = fleetd_infra::os_user::HostSupport::Supported { launcher: "/usr/bin/sudo".into() };
        let unsupported = fleetd_infra::os_user::HostSupport::Unsupported(
            "per-OS-user seat isolation requires Linux (host platform is macos)".into(),
        );
        let lookup = |name: &str| -> io::Result<Option<fleetd_infra::account::PasswdEntry>> {
            Ok((name == "stage_a").then(|| fleetd_infra::account::PasswdEntry {
                name: "stage_a".into(),
                uid: 2001,
                gid: 2001,
                home: PathBuf::from("/tmp/stage_a"),
            }))
        };

        let policy = fleetd_infra::os_user::IsolationPolicy::load_from_settings_file(&settings_path);

        // Supported host: enrolled valid -> green, enrolled missing -> red, unenrolled -> green.
        let ok_b = eval_isolation_with("seat-a", &policy, &supported, 1000, &lookup);
        assert_eq!(ok_b["color"], json!("green"));
        assert!(ok_b["detail"].as_str().unwrap().contains("stage_a") && ok_b["detail"].as_str().unwrap().contains("2001"));

        let miss_b = eval_isolation_with("seat-missing", &policy, &supported, 1000, &lookup);
        assert_eq!(miss_b["color"], json!("red"));
        assert!(miss_b["detail"].as_str().unwrap().contains("misconfigured"));

        let plain_b = eval_isolation_with("seat-plain", &policy, &supported, 1000, &lookup);
        assert_eq!(plain_b["color"], json!("green"));

        // Unsupported host: enrolled -> red fault, unenrolled -> standing yellow status on card.
        let enr_un = eval_isolation_with("seat-a", &policy, &unsupported, 1000, &lookup);
        assert_eq!(enr_un["color"], json!("red"));
        assert!(enr_un["detail"].as_str().unwrap().contains("unsupported on this host"));

        let plain_un = eval_isolation_with("seat-plain", &policy, &unsupported, 1000, &lookup);
        assert_eq!(plain_un["color"], json!("yellow"));
        assert_eq!(plain_un["standing"], json!(true));
        assert!(plain_un["detail"].as_str().unwrap().contains("unsupported host"));

        // Rendered HTML on `/seats` surfaces BOTH the enrolled red fault and the unenrolled unsupported-host notice.
        let page = crate::backing::PageData {
            state: "ok".into(),
            sources: Vec::new(),
            facts: json!({
                "records": [
                    {"seat": "seat-a", "state": "Listening", "traits": {"isolation": enr_un}},
                    {"seat": "seat-plain", "state": "Listening", "traits": {"isolation": plain_un}}
                ]
            })
            .as_object()
            .cloned()
            .unwrap(),
        };
        let q_a = json!({"seat": "seat-a"}).as_object().cloned().unwrap();
        let html_a = crate::pages_people_trace::draw(&page, None, &q_a);
        assert!(html_a.contains("OS-user isolation unavailable"), "{html_a}");

        let q_p = json!({"seat": "seat-plain"}).as_object().cloned().unwrap();
        let html_p = crate::pages_people_trace::draw(&page, None, &q_p);
        assert!(html_p.contains("OS-user isolation"), "{html_p}");
        assert!(!html_p.contains("OS-user isolation unavailable"), "{html_p}");

        let _ = fs::remove_dir_all(&root);
    }
}
