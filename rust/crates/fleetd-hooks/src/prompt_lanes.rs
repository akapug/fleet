//! Prompt-time lanes beyond pinned and JIT: reflex, owner posture, and bones state pulse
//! (`gap-prompt-lanes-every-harness`).
//!
//! Each lane reads through `fleetd_infra::fs::read_regular` (no raw `std::fs::read`, no symlink
//! following) and caps its output to whole lines within its configured UTF-8 byte budget.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use fleetd_chat::owneraway;
use fleetd_infra::fs::read_regular;
use fleetd_infra::json;
use fleetd_infra::regex::{python as compile_python_regex, Regex};
use fleetd_infra::time::{parse_ts_epoch, Zone};
use fleetd_seats::identity;
use serde_json::Value;
use std::collections::BTreeMap;

const REFLEX_TAG: &str = "REFLEX: ";
const POSTURE_TAG: &str = "[fleet posture] ";
const STATE_TAG: &str = "[fleet state] ";

const SHORT_POSTURE: &str = "[fleet posture] passive: one headline line.";

#[derive(Default)]
struct ReflexEntry {
    id: String,
    steer: String,
    signal: String,
    pattern: String,
    arrival: String,
    status: String,
    project: String,
    route: String,
}

enum ReflexParse {
    Entry(ReflexEntry),
    Empty,
    Malformed,
}

fn parse_reflex_frontmatter(text: &str) -> ReflexParse {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return ReflexParse::Malformed;
    }
    let mut entry = ReflexEntry::default();
    let mut closed = false;
    for raw in lines {
        let trimmed = raw.trim();
        if trimmed == "---" { closed = true; break; }
        let Some((k, v)) = trimmed.split_once(':') else { continue };
        let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
        match k.trim() {
            "id" => entry.id = val,
            "steer" => entry.steer = val,
            "signal" => entry.signal = val,
            "pattern" => entry.pattern = val,
            "arrival" => entry.arrival = val,
            "status" => entry.status = val,
            "project" => entry.project = val,
            "route" => entry.route = val,
            _ => {}
        }
    }
    if !closed {
        ReflexParse::Malformed
    } else if entry.steer.is_empty() {
        ReflexParse::Empty
    } else {
        ReflexParse::Entry(entry)
    }
}

fn cap_line_bytes(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes { return line.to_string(); }
    let mut end = 0;
    for (idx, ch) in line.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes { break; }
        end = next;
    }
    line[..end].trim_end().to_string()
}

/// Join whole lines so the UTF-8 byte length is at most `budget`.
pub(crate) fn join_within_budget(lines: &[String], budget: usize) -> Option<String> {
    join_within_budget_kept(lines, budget).map(|(block, _)| block)
}

/// [`join_within_budget`], also answering each kept line's index into `lines` and the exact text it
/// contributed (trimmed, or byte-capped when the first line alone overflows), so a caller can say
/// which items were delivered without re-implementing (and drifting from) the budget fit.
pub(crate) fn join_within_budget_kept(lines: &[String], budget: usize) -> Option<(String, Vec<(usize, String)>)> {
    if budget == 0 || lines.is_empty() { return None; }
    let (mut kept, mut used): (Vec<(usize, String)>, usize) = (Vec::new(), 0usize);
    for (at, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let sep = usize::from(!kept.is_empty());
        if used + sep + trimmed.len() <= budget {
            used += sep + trimmed.len();
            kept.push((at, trimmed.to_string()));
        } else if kept.is_empty() {
            let cut = cap_line_bytes(trimmed, budget);
            if !cut.is_empty() { kept.push((at, cut)); }
            break;
        }
    }
    if kept.is_empty() { return None; }
    let block = kept.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>().join("\n");
    Some((block, kept))
}

const REFLEX_DIR_CACHE_CAP: usize = 16;

struct CachedReflex {
    id: String,
    project: String,
    arrivals: Vec<String>,
    trigger: Trigger,
    line: String,
}

/// What a carried reflex fires on: the prompt's words, the seat's refusal streak (crate::refusaltell), or the acts its
/// `route:` names (crate::door_index publishes those for the door).
enum Trigger {
    Prompt(Regex),
    Refused,
    Act(Vec<String>),
}

struct HeldReflexDir {
    dir: PathBuf,
    files: Vec<fleetd_store::store_jit::FileSig>,
    entries: std::sync::Arc<Vec<CachedReflex>>,
}

fn load_reflex_dir(dir: &Path) -> std::sync::Arc<Vec<CachedReflex>> {
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Vec<HeldReflexDir>>> = OnceLock::new();
    let Ok(read_dir) = fs::read_dir(dir) else { return Arc::new(Vec::new()) };
    let mut files: Vec<fleetd_store::store_jit::FileSig> = Vec::new();
    let mut cacheable = true;
    for item in read_dir {
        let Ok(item) = item else { cacheable = false; continue };
        let path = item.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !(name.starts_with("reflex-") && name.ends_with(".md")) { continue; }
        match fs::symlink_metadata(&path) {
            Ok(meta) => files.push(fleetd_store::store_jit::FileSig::of(path, &meta)),
            Err(_) => cacheable = false,
        }
    }
    files.sort_by(|a, b| a.path().cmp(b.path()));
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if cacheable {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|h| h.dir == dir && h.files == files) {
            let entries = Arc::clone(&held[pos].entries);
            fleetd_infra::filecache::touch(&mut held, pos);
            return entries;
        }
    }
    let mut parsed: Vec<CachedReflex> = Vec::new();
    for sig in &files {
        let path = sig.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let bytes = match read_regular(path) {
            Ok(b) => b,
            Err(_) => {
                cacheable = false;
                continue;
            }
        };
        let Ok(text) = String::from_utf8(bytes) else { cacheable = false; continue };
        let entry = match parse_reflex_frontmatter(&text) {
            ReflexParse::Entry(e) => e,
            ReflexParse::Empty => continue,
            ReflexParse::Malformed => { cacheable = false; continue; }
        };
        let status = entry.status.trim();
        let sig_str = entry.signal.trim();
        if !(status.is_empty() || status == "live") { continue; }
        let has = |kind: &str| sig_str.split(',').any(|p| p.trim() == kind);
        let trigger = if has("refused") {
            Trigger::Refused
        } else if sig_str.is_empty() || has("prompt") {
            let pat = entry.pattern.trim();
            if pat.is_empty() { continue; }
            let Ok(regex) = compile_python_regex(&format!("(?i){pat}")) else { continue };
            Trigger::Prompt(regex)
        } else if has("act") {
            let routes: Vec<String> = entry.route.split(',').map(str::trim).filter(|r| r.starts_with("act.")).map(str::to_string).collect();
            if routes.is_empty() { continue; }
            Trigger::Act(routes)
        } else {
            continue;
        };
        let arrivals: Vec<String> = entry
            .arrival
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        let steer_one = entry.steer.split_whitespace().collect::<Vec<_>>().join(" ");
        if steer_one.is_empty() { continue; }
        let id = if entry.id.is_empty() { name.to_string() } else { entry.id };
        parsed.push(CachedReflex {
            id,
            project: entry.project.trim().to_string(),
            arrivals,
            trigger,
            line: format!("{REFLEX_TAG}{steer_one}"),
        });
    }
    let entries = Arc::new(parsed);
    let wall = fleetd_infra::time::UtcTimestamp::now()
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .unwrap_or(0.0);
    let racy = fleetd_store::store_jit::RACY_S;
    if cacheable && files.iter().all(|s| wall - s.changed_s() >= racy) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        fleetd_infra::filecache::hold_newest(&mut held, REFLEX_DIR_CACHE_CAP, HeldReflexDir { dir: dir.to_path_buf(), files, entries: Arc::clone(&entries) }, |a, b| a.dir == b.dir);
    }
    entries
}

pub(crate) fn classify_prompt_arrival(payload: &serde_json::Map<String, Value>, prompt: &str) -> &'static str {
    if crate::settle::owner_provenance::injected_prompt(payload)
        || ["isSynthetic", "isSidechain", "isCompactSummary", "agentId", "agent_id"]
            .iter()
            .any(|k| json::truthy_opt(payload.get(*k)))
    {
        return "non-typed";
    }
    if let Some(origin) = payload.get("turnOrigin").filter(|v| !v.is_null()) {
        if origin.as_str() != Some("human") {
            return match origin.as_str() {
                Some("cron") => "cron",
                _ => "non-typed",
            };
        }
    }
    let lead = prompt.trim_start();
    if lead.starts_with("<task-notification>") || lead.starts_with("[Monitor expired") {
        return "bg-result";
    }
    if lead.starts_with("<agent-message") || lead.starts_with("<cross-session-message") {
        return "agent-message";
    }
    if lead.starts_with("[fleet chat")
        || lead.starts_with("[from ")
        || lead.starts_with("[ghost tip]")
        || lead.starts_with("Rows addressed to you from ")
    {
        return "peer-wake";
    }
    if lead.starts_with("<system-reminder>")
        || lead.starts_with("This session is being continued")
        || lead.starts_with("<artifact-content-authored-by-others")
    {
        return "non-typed";
    }
    "typed"
}

/// The reflex folders a call of `project` reads: the global one, then the project's own.
fn reflex_dirs(global_dir: &Path, project: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = vec![global_dir.join("reflexes")];
    if let (Some(proj), Some(fleet_home)) = (project.filter(|p| !p.is_empty()), global_dir.parent()) {
        dirs.push(fleet_home.join(proj).join("reflexes"));
    }
    dirs
}

fn in_scope(entry: &CachedReflex, project: Option<&str>) -> bool {
    let ep = entry.project.as_str();
    ep.is_empty() || ep == "*" || ep == "fleet" || project == Some(ep)
}

/// One live `signal: act` reflex, as the door index publishes it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActReflex {
    pub id: String,
    /// The project whose seats hear it; None is every seat.
    pub project: Option<String>,
    pub routes: Vec<String>,
    pub line: String,
}

/// The live act reflexes of the global folder, by id. A project's own folder holds none (`fleet reflex add --verb` writes here).
pub(crate) fn act_reflexes(global_dir: &Path) -> Vec<ActReflex> {
    let entries = load_reflex_dir(&global_dir.join("reflexes"));
    let mut out: Vec<ActReflex> = entries
        .iter()
        .filter_map(|e| {
            let Trigger::Act(routes) = &e.trigger else { return None };
            Some(ActReflex {
                id: e.id.clone(),
                project: Some(e.project.as_str()).filter(|p| !matches!(*p, "" | "*" | "fleet")).map(str::to_string),
                routes: routes.clone(),
                line: e.line.trim_start_matches(REFLEX_TAG).to_string(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The live `signal: refused` entry this project's seats hear, as (id, line with its slots unfilled).
pub(crate) fn refused_steer(global_dir: &Path, project: Option<&str>) -> Option<(String, String)> {
    reflex_dirs(global_dir, project).iter().rev().find_map(|dir| {
        load_reflex_dir(dir)
            .iter()
            .find(|e| matches!(e.trigger, Trigger::Refused) && in_scope(e, project))
            .map(|e| (e.id.clone(), e.line.clone()))
    })
}

/// Render live reflexes matching `prompt` and `arrival` under `<global>/reflexes/reflex-*.md` (and `<fleet>/<project>/reflexes/`), returning the budget-fitted block plus the delivered `(id, line)` pairs in delivery order.
pub(crate) fn reflex_lane_items_for_arrival(
    global_dir: &Path,
    project: Option<&str>,
    prompt: &str,
    arrival: Option<&str>,
    budget: usize,
    heard: &BTreeSet<String>,
) -> Option<(String, Vec<(String, String)>)> {
    if budget == 0 || prompt.trim().is_empty() { return None; }
    let mut matched: Vec<(String, String)> = Vec::new();
    for dir in reflex_dirs(global_dir, project) {
        let entries = load_reflex_dir(&dir);
        for entry in entries.iter() {
            let arrival_ok = entry.arrivals.is_empty()
                || arrival.is_none_or(|a| entry.arrivals.iter().any(|allowed| allowed.eq_ignore_ascii_case(a)));
            let Trigger::Prompt(regex) = &entry.trigger else { continue };
            if !in_scope(entry, project) || !arrival_ok || !regex.is_match(prompt) { continue; }
            if heard.contains(&entry.id) { continue; }
            matched.push((entry.id.clone(), entry.line.clone()));
        }
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0));
    let mut seen = BTreeSet::new();
    let (ids, lines): (Vec<String>, Vec<String>) =
        matched.into_iter().filter(|(id, _)| seen.insert(id.clone())).unzip();
    // The block is exactly what `join_within_budget` delivered before the fire observer (trim, skip a line
    // that does not fit and keep trying shorter ones, cap a lone over-budget first line); only the kept
    // indices are new, so the observer never changes the injected text.
    let (block, kept) = join_within_budget_kept(&lines, budget)?;
    let items = kept.into_iter().map(|(at, text)| (ids[at].clone(), text)).collect();
    Some((block, items))
}

/// Render live reflexes matching `prompt` and `arrival` under `<global>/reflexes/reflex-*.md`
/// (and `<fleet>/<project>/reflexes/`), scope-fenced and capped to `budget` UTF-8 bytes.
#[cfg(test)]
pub(crate) fn reflex_lane_for_arrival(
    global_dir: &Path,
    project: Option<&str>,
    prompt: &str,
    arrival: Option<&str>,
    budget: usize,
) -> Option<String> {
    reflex_lane_items_for_arrival(global_dir, project, prompt, arrival, budget, &BTreeSet::new()).map(|(block, _)| block)
}

/// Render live reflexes matching `prompt` (unfiltered by arrival, for direct callers and tests).
#[cfg(test)]
pub(crate) fn reflex_lane(global_dir: &Path, project: Option<&str>, prompt: &str, budget: usize) -> Option<String> {
    reflex_lane_for_arrival(global_dir, project, prompt, None, budget)
}

fn read_posture_doc(path: &Path) -> Option<Result<serde_json::Map<String, Value>, String>> {
    match read_regular(path) {
        Ok(bytes) => match json::decode::<Value>(&bytes) {
            Ok(Value::Object(obj)) => Some(Ok(obj)),
            Ok(_) | Err(_) => Some(Err(format!("{POSTURE_TAG}unread: {} did not decode", path.display()))),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => Some(Err(format!("{POSTURE_TAG}unread: {} ({e})", path.display()))),
    }
}

/// A rendered posture notice paired with its unclipped canonical lines, so cadence digesting detects edits past the
/// byte-budget cut while the emitted prompt note remains strictly within `budget`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PostureRender {
    pub(crate) block: String,
    pub(crate) canonical: String,
    /// When the owner wrote the notice, where its record says.
    pub(crate) noticed: Option<i64>,
}

fn notice_epoch(obj: &serde_json::Map<String, Value>) -> Option<i64> {
    obj.get("ts")
        .and_then(|v| {
            v.as_str()
                .and_then(parse_ts_epoch)
                .map(|t| t.floor() as i64)
                .or_else(|| v.as_i64())
                .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64))
        })
        .filter(|&epoch| epoch > 0)
}

/// Format an `owner-notice` record as `By, MM-DD H:MM AM/PM PT, standing: TEXT` when `"by"` and/or `"ts"` are
/// present, falling back to plain `TEXT` when neither is present or parseable.
fn format_standing_notice(obj: &serde_json::Map<String, Value>, raw_text: &str) -> String {
    let text = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let by = obj
        .get("by")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut chars = s.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        });
    let when = notice_epoch(obj)
        .map(|epoch| {
            let (zone, label) = match Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles") {
                Ok(z) => (z, "PT"),
                Err(_) => (Zone::utc(), "UTC"),
            };
            let (_, m, d) = zone.date_at(epoch);
            format!("{m:02}-{d:02} {} {label}", zone.clock_12h(epoch))
        });
    match (by, when) {
        (Some(by), Some(when)) => format!("{by}, {when}, standing: {text}"),
        (Some(by), None) => format!("{by}, standing: {text}"),
        (None, Some(when)) => format!("{when}, standing: {text}"),
        (None, None) => text,
    }
}

/// Render what stands about the owner beside the prompt, from `<chat_dir>/owner-notice` and the away flag's read status,
/// capped to `budget` UTF-8 bytes, alongside the unclipped canonical lines for cadence digesting.
pub(crate) fn posture_lane_with_canonical(global_dir: &Path, chat_dir: Option<&Path>, budget: usize) -> Option<PostureRender> {
    if budget == 0 { return None; }
    let dir = chat_dir.map(Path::to_path_buf).unwrap_or_else(|| global_dir.join("chat"));
    let mut lines: Vec<String> = Vec::new();
    if let owneraway::Flag::Unknown(why) = owneraway::read(&dir) {
        lines.push(format!("{POSTURE_TAG}unread: {why}"));
    }
    let notice_path = dir.join("owner-notice");
    let mut noticed = None;
    if let Some(res) = read_posture_doc(&notice_path) {
        noticed = res.as_ref().ok().and_then(notice_epoch);
        match res {
            Ok(obj) => match obj.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                Some(text) => lines.push(format!("{POSTURE_TAG}{}", format_standing_notice(&obj, text))),
                None => lines.push(format!("{POSTURE_TAG}unread: {} holds no notice text", notice_path.display())),
            },
            Err(line) => lines.push(line),
        }
    }
    let block = join_within_budget(&lines, budget)?;
    let canonical = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Some(PostureRender { block, canonical, noticed })
}

/// Render what stands about the owner beside the prompt, from `<chat_dir>/owner-notice` and the away flag's read status, capped to `budget` UTF-8 bytes.
#[cfg(test)]
pub(crate) fn posture_lane(global_dir: &Path, chat_dir: Option<&Path>, budget: usize) -> Option<String> {
    posture_lane_with_canonical(global_dir, chat_dir, budget).map(|r| r.block)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// A proven owner prompt: this turn is PRESENT and ends normally.
    Present,
    /// Words that could be his whose record is not written yet: the Stop settles it.
    Pending,
    /// Every other turn: it owes the passive ending.
    Passive,
}

/// The posture line this turn says, and the memo pair (`[arm, rule fingerprint]`) its context records once the answer
/// has left. `memo` None leaves the seen file's pair as it was.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Ending {
    pub(crate) block: Option<String>,
    pub(crate) memo: Option<Value>,
    pub(crate) over_budget: Option<usize>,
    /// A quiet seat's ending in short, when this context has heard the whole: said again only behind the owner's
    /// standing notice, whose words ask every seat for a headline.
    pub(crate) short: Option<String>,
}

/// `arrival` is checked in active modes even without a face: only proven owner prompts get PRESENT.
/// `quiet` ([`crate::away_ending::owner_quiet`]) is asked of every turn not proven his: the marker mode is then its passive ending.
/// `heard` is checked only when a passive directive exists and returns the pair the context last recorded
/// (`settle::prompt::heard_ending`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn ending_lane(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: Option<&str>,
    session: Option<&str>,
    arrival: impl FnOnce() -> Arrival,
    heard: impl FnOnce() -> Result<Option<Value>, String>,
    quiet: impl FnOnce() -> bool,
    budget: usize,
    helper: bool,
) -> Ending {
    if budget == 0 || session.is_none_or(str::is_empty) { return Ending::default(); }
    let mode_owned = crate::away_ending::ending_mode(settings);
    let mode = mode_owned.as_str();
    if mode == "off" { return Ending::default(); }
    let entry = if helper { "" } else { environ.get("CLAUDE_CODE_ENTRYPOINT").map(|s| s.trim()).unwrap_or("") };
    if crate::away_ending::is_headless_entrypoint(entry) { return Ending::default(); }
    let render = |line: String, memo| {
        Ending { block: join_within_budget(&[line], budget), memo: Some(memo), ..Ending::default() }
    };
    let arrival = arrival();
    if arrival == Arrival::Present {
        return Ending {
            block: join_within_budget(
                &[format!("{POSTURE_TAG}PRESENT: the owner just wrote in this pane; answer them directly, and this turn ends normally.")],
                budget,
            ),
            memo: None,
            ..Ending::default()
        };
    }
    // On Pending too, whose line first says to answer him if the words are his: "otherwise a headline" was read as the
    // rule of every later turn.
    let quieted;
    let is_quiet = quiet();
    let (settings, mode) = if is_quiet {
        quieted = crate::away_ending::as_marker(settings);
        (&quieted, "marker")
    } else {
        (settings, mode)
    };
    let face = seat.and_then(|name| {
        let path = identity::path_for(&identity::state_dir_of(global_dir));
        identity::worn_for_display(identity::faces_read(&path), name)
    });
    let directive = if crate::away_ending::has_explicit_directive_config(settings, mode) {
        crate::away_ending::ending_directive(settings, face.as_deref())
    } else {
        match (mode, face.as_deref()) {
            ("headline", Some(f)) => format!("End a passive turn with one line: ACL<0-100> // what changed | your project's parts as name N↑→↓ | your face {f}; no text between tools"),
            ("headline", None) => "End a passive turn with one line: ACL<0-100> // what changed | your project's parts as name N↑→↓ | your face; no text between tools".to_string(),
            (_, Some(f)) => format!("A passive turn's ending line ends with your face {f}."),
            _ => return Ending::default(),
        }
    };
    if arrival == Arrival::Pending {
        let known = crate::away_ending::has_explicit_directive_config(settings, mode) && matches!(heard(), Ok(Some(_)));
        let directive = if known { crate::away_ending::ending_short(settings, face.as_deref()) } else { directive };
        return Ending {
            block: join_within_budget(
                &[format!("{POSTURE_TAG}pending: this prompt's source is recorded after this hook. If the owner wrote it, answer them and end normally; otherwise the passive ending: {directive}")],
                budget,
            ),
            memo: None,
            ..Ending::default()
        };
    }
    let line = format!("{POSTURE_TAG}passive ending: {directive}");
    // What is remembered is what was said: a line cut to its room is one saying, and more room is another (fleet/299: a cut
    // line left no memo, so it was said again on every notice).
    let cut = if line.len() > budget { format!("\0cut:{budget}") } else { String::new() };
    let fp = fleetd_infra::crypto::sha256_hex(format!("{mode}\0{directive}{cut}").as_bytes())[..16].to_string();
    let memo = serde_json::json!(["passive", fp]);
    if matches!(heard(), Ok(Some(ref prior)) if *prior == memo) {
        let short = if mode == "headline" {
            SHORT_POSTURE.to_string()
        } else {
            format!("{POSTURE_TAG}passive: {}", crate::away_ending::ending_short(settings, face.as_deref()))
        };
        let short = join_within_budget(&[short], budget);
        return Ending { block: short.clone(), memo: Some(memo), short, ..Ending::default() };
    }
    let past = crate::hooktext::over(&line, crate::hooktext::posture_line_chars(settings));
    let mut out = render(line, memo);
    if past > 0 {
        out.over_budget = Some(past);
    }
    out
}

fn tokens_word(n: i64) -> String {
    if n >= 1_000_000 {
        let s = format!("{:.1}M", n as f64 / 1e6);
        s.replace(".0M", "M")
    } else {
        format!("{}k", ((n as f64) / 1000.0).round() as i64)
    }
}

pub(crate) fn fill_clause(
    global_dir: &Path,
    _settings: &BTreeMap<String, Value>,
    seat: Option<&str>,
    transcript_path: Option<&str>,
) -> Option<String> {
    let share = 0.4_f64;
    let seat = seat.filter(|s| !s.is_empty())?;
    let transcript = transcript_path.filter(|s| !s.is_empty())?;
    let fill_path = global_dir.join(".state").join("autofold-fill.json");
    let bytes = match read_regular(&fill_path) {
        Ok(b) => b,
        Err(_) => return None,
    };
    let Value::Object(doc) = serde_json::from_slice::<Value>(&bytes).ok()? else {
        return None;
    };
    let row = doc.get(seat).and_then(Value::as_object)?;
    let window = row.get("window").and_then(Value::as_i64)?;
    let trigger = row.get("trigger").and_then(Value::as_i64)?;
    if window <= 0 {
        return None;
    }
    let tokens = fleetd_seats::foldresume::context_tokens(transcript, 262_144)?;
    if tokens <= 0 || (tokens as f64) < share * (window as f64) {
        return None;
    }
    Some(format!(
        "context {} of {}, fold at {}",
        tokens_word(tokens),
        tokens_word(window),
        tokens_word(trigger)
    ))
}

/// Keep the directives among `notes` within `budget` bytes, whole notes only, in their order: the owner's posture and the state lane (the capacity board's start line).
pub(crate) fn keep_directives_within(notes: &mut Vec<String>, budget: usize) -> usize {
    let mut ordered = std::mem::take(notes);
    ordered.retain(|n| n.starts_with(POSTURE_TAG) || n.starts_with(STATE_TAG));
    let mut used = 0usize;
    let mut held = 0usize;
    for note in ordered {
        let cost = note.len() + usize::from(used > 0);
        if used + cost <= budget {
            used += cost;
            notes.push(note);
        } else {
            held += 1;
        }
    }
    held
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StateLane {
    /// The rendered `[fleet state] ...` line; None when the lane has nothing to say.
    pub(crate) line: Option<String>,
    /// The `you owe ...` clause `line` carries, verbatim: the seen file records it as heard only when the
    /// delivered line still contains it, so a budget cut that drops it is said again next prompt.
    pub(crate) clause: Option<String>,
    /// The per-owner pulse says this seat owes nothing: clears a digest an earlier prompt recorded, so a
    /// later identical owe is said again (the seat saw the zero in between).
    pub(crate) clear_owes: bool,
}

/// Render the bones pulse state lane (`[fleet state]...`), never collapsing an unreadable pulse.
#[cfg(test)]
pub(crate) fn state_lane(
    global_dir: &Path,
    budget: usize,
    active: bool,
    owed: crate::facts::owed_by::OwedCounts,
    seat: Option<&str>,
    heard: Option<&str>,
) -> StateLane {
    state_lane_with_fill(global_dir, budget, active, owed, None, seat, heard)
}

/// State lane with an optional context-fill clause (`inject.fill_share`).
pub(crate) fn state_lane_with_fill(
    global_dir: &Path,
    budget: usize,
    active: bool,
    owed: crate::facts::owed_by::OwedCounts,
    fill: Option<&str>,
    seat: Option<&str>,
    heard: Option<&str>,
) -> StateLane {
    if budget == 0 {
        return StateLane::default();
    }
    let pulse_path = global_dir.join(".state").join("pulse.json");
    let mut out = StateLane::default();
    // The owed fold applies to the fleet count; the per-owner `you owe` clause already counts `owed` itself.
    let mut fold = true;
    let base = match read_regular(&pulse_path) {
        Ok(bytes) => match json::decode::<Value>(&bytes) {
            Ok(Value::Object(obj)) => match obj.get("line").or_else(|| obj.get("pulse")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                Some(text) => {
                    let mut body = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if let (Some(owners), Some(seat)) = (
                        obj.get("owners").and_then(Value::as_object),
                        seat.filter(|s| !s.is_empty()),
                    ) {
                        fold = false;
                        let row = owners.get(seat).and_then(Value::as_object);
                        let kernel = row
                            .and_then(|r| r.get("count"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize;
                        if kernel + owed.total() == 0 {
                            body = swap_owes_clause(&body, None);
                            out.clear_owes = true;
                        } else {
                            let clause = owe_clause(
                                kernel,
                                row.and_then(|r| r.get("oldest")).and_then(Value::as_str),
                                row.and_then(|r| r.get("since")).and_then(Value::as_f64),
                                owed,
                            );
                            let digest = fleetd_infra::crypto::sha256_hex(clause.as_bytes())[..16].to_string();
                            if heard == Some(digest.as_str()) {
                                body = swap_owes_clause(&body, None);
                            } else {
                                body = swap_owes_clause(&body, Some(&clause));
                                out.clause = Some(clause);
                            }
                        }
                    }
                    Some(format!("{STATE_TAG}{body}"))
                }
                None => Some(format!("{STATE_TAG}unread: pulse file has no line")),
            },
            Ok(Value::String(s)) if !s.trim().is_empty() => Some(format!("{STATE_TAG}{}", s.trim())),
            Ok(_) | Err(_) => Some(format!("{STATE_TAG}unread: pulse file did not decode")),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if active {
                Some(format!("{STATE_TAG}unread: bones pulse not published"))
            } else {
                None
            }
        }
        Err(e) => Some(format!("{STATE_TAG}unread: pulse read failed ({e})")),
    };
    let combined = match (base, fill.filter(|s| !s.is_empty())) {
        (Some(line), Some(f)) => format!("{} \u{00b7} {f}", if fold { fold_owed(&line, owed) } else { line }),
        (Some(line), None) => if fold { fold_owed(&line, owed) } else { line },
        (None, Some(f)) => format!("{STATE_TAG}{f}"),
        (None, None) => return StateLane::default(),
    };
    out.line = join_within_budget(&[combined], budget);
    out
}

/// How a mood obligation ends, in a few words, by its id (fleetd-seats moodsub's discharge rules); None for any other.
fn mood_way(id: &str) -> Option<String> {
    let (kind, rest) = id.split_once('/')?;
    let name = rest.split('/').next()?;
    Some(match kind {
        "mood-blocker" => format!(
            "ends with a task --ref mood:{name} (or --ref friction-cause:pain|<slug> for the pain it names), \
             or its next check-in without a blocker"
        ),
        "mood-low" => format!("ends when {name} rates itself better and no cure task is open"),
        "mood-pain" => format!("ends with a task --ref mood:{name}"),
        "mood-ask" => format!("ends when {name} checks in"),
        _ => return None,
    })
}

fn owed_commands(owed: crate::facts::owed_by::OwedCounts) -> String {
    match (owed.chat_pending, owed.melds) {
        (0, 0) => String::new(),
        (_, 0) => "fleet chat pending".to_string(),
        (0, _) => "fleet chat meld status".to_string(),
        (c, m) => format!("{c} fleet chat pending, {m} fleet chat meld status"),
    }
}

/// The parenthetical breakdown beside a kernel or fleet obligations count.
fn owed_paren(owed: crate::facts::owed_by::OwedCounts) -> String {
    match (owed.chat_pending, owed.melds) {
        (0, 0) => String::new(),
        (c, 0) => format!("{c} yours: fleet chat pending"),
        (0, m) => format!("{m} yours: fleet chat meld status"),
        (c, m) => format!("{c} fleet chat pending, {m} fleet chat meld status"),
    }
}

fn owe_clause(
    kernel: usize,
    oldest: Option<&str>,
    since: Option<f64>,
    owed: crate::facts::owed_by::OwedCounts,
) -> String {
    let total = owed.total();
    let yours = if total > 0 {
        format!(" ({})", owed_paren(owed))
    } else {
        String::new()
    };
    if kernel > 0 {
        let mut detail = match (oldest, since) {
            (Some(id), Some(s)) => format!("{id} (since {})", fleetd_bones::health_passes::clock_hm(s)),
            (Some(id), None) => id.to_string(),
            (None, _) => String::new(),
        };
        if let Some(way) = oldest.and_then(mood_way) {
            detail = format!("{detail}; {way}");
        }
        if detail.is_empty() {
            format!("you owe {}{yours}", kernel + total)
        } else {
            format!("you owe {}: {detail}{yours}", kernel + total)
        }
    } else {
        format!("you owe {total}: {}", owed_commands(owed))
    }
}

fn swap_owes_clause(line: &str, clause: Option<&str>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut swapped = false;
    for seg in line.split(" \u{00b7} ") {
        if swapped || !seg.starts_with("obligations: ") {
            parts.push(seg);
            continue;
        }
        swapped = true;
        if let Some(c) = clause {
            parts.push(c);
        }
    }
    if !swapped {
        if let Some(c) = clause {
            parts.push(c);
        }
    }
    parts.join(" \u{00b7} ")
}

/// `obligations: N open` becomes `obligations: N+owed open (...)`; a line with no obligations clause gets one.
fn fold_owed(line: &str, owed: crate::facts::owed_by::OwedCounts) -> String {
    let total = owed.total();
    if total == 0 {
        return line.to_string();
    }
    let yours = owed_paren(owed);
    const HEAD: &str = "obligations: ";
    if let Some(at) = line.find(HEAD) {
        let rest = &line[at + HEAD.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let (Ok(n), Some(tail)) = (digits.parse::<usize>(), rest[digits.len()..].strip_prefix(" open")) {
            return format!("{}{HEAD}{} open ({yours}){tail}", &line[..at], n + total);
        }
    }
    let body = line.strip_prefix(STATE_TAG).unwrap_or(line);
    format!("{STATE_TAG}{HEAD}{total} open ({yours}) \u{00b7} {body}")
}

#[cfg(test)]
mod tests {
    use super::{
        ending_lane, join_within_budget, posture_lane, reflex_lane_items_for_arrival, state_lane, Arrival, Ending,
        SHORT_POSTURE,
    };
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    #[test]
    fn posture_ending_can_be_heard_after_a_clipped_notice() {
        let settings = BTreeMap::from([("away.ending_mode".into(), serde_json::json!("headline"))]);
        let render = |budget, prior| ending_lane(
            Path::new("."), &settings, &BTreeMap::new(), None, Some("test-session"),
            || Arrival::Passive, || Ok(prior), || false, budget, false,
        );
        let clipped = render(16, None);
        assert_eq!(clipped.block.as_deref(), Some("[fleet posture]"));
        let short = render(16, clipped.memo.clone());
        assert_eq!(
            short.block.as_deref(),
            Some("[fleet posture]"),
            "the same cut line is not said again, but the one short line is, within its room"
        );
        assert!(short.short.is_some(), "the short line rides behind the owner notice too");
        let heard = render(640, clipped.memo);
        assert!(heard.block.as_deref().is_some_and(|s| s.contains("passive ending: End a passive turn")));
        assert!(heard.memo.is_some(), "a complete directive must be remembered");
        let held = render(640, heard.memo);
        assert_eq!(held.block.as_deref(), Some(SHORT_POSTURE), "the full ending is said once, then the one short line");
        assert_eq!(held.short.as_deref(), Some(SHORT_POSTURE));
    }

    #[test]
    fn posture_ending_says_present_without_a_face() {
        for mode in ["journal", "custom"] {
            let settings = BTreeMap::from([("away.ending_mode".into(), serde_json::json!(mode))]);
            let render = |arrival| ending_lane(
                Path::new("."), &settings, &BTreeMap::new(), None, Some("test-session"),
                || arrival, || panic!("this arm has no passive directive to compare"), || false, 640, false,
            );
            let present = render(Arrival::Present);
            assert!(present.block.as_deref().is_some_and(|s| s.starts_with("[fleet posture] PRESENT:")), "{mode}");
            assert_eq!(present.memo, None, "{mode}: the pair stands, so the rule already held is not overwritten");
            assert_eq!(render(Arrival::Passive), Ending::default(), "{mode} without a face adds no directive");
        }
    }

    fn scratch(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("posture-lane-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reflex_lane_items_deliver_the_join_within_budget_block() {
        let dir = scratch("reflex-items");
        let write = |id: &str, steer: &str| {
            let body = format!("---\nid: {id}\nstatus: live\nsignal: prompt\nproject: \"*\"\npattern: needle\nsteer: {steer}\n---\n");
            fs::create_dir_all(dir.join("reflexes")).unwrap();
            fs::write(dir.join(format!("reflexes/reflex-{id}.md")), body).unwrap();
        };
        write("a-short", "Short one.");
        write("b-long", &format!("Long {}", "x".repeat(200)));
        write("c-short", "Short two.");
        let (block, items) = reflex_lane_items_for_arrival(&dir, None, "please check needle", None, 80, &BTreeSet::new())
            .expect("two short reflexes fit");
        let lines: Vec<String> = block.lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 2, "a shorter reflex after one that does not fit is still delivered: {block:?}");
        assert!(block.contains("Short one.") && block.contains("Short two.") && !block.contains("Long"), "{block:?}");
        let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["a-short", "c-short"]);
        assert!(items.iter().all(|(_, text)| lines.contains(text)), "each item is a delivered line: {items:?}");

        // A lone reflex over the budget is delivered capped, as join_within_budget always did.
        let (cut, cut_items) = reflex_lane_items_for_arrival(&dir, None, "please check needle", None, 12, &BTreeSet::new())
            .expect("the first line is capped, never dropped");
        let whole = items[0].1.clone();
        assert_eq!(Some(cut.clone()), join_within_budget(&[whole], 12));
        assert!(!cut.is_empty() && cut.len() <= 12, "{cut:?}");
        assert_eq!(cut_items, [("a-short".to_owned(), cut.clone())]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_live_away_flag_says_nothing_per_turn() {
        let dir = scratch("flag");
        let flag = dir.join("owner-away");
        fs::write(&flag, b"declared by bob (owner-prompt:demo-front)\n").unwrap();
        fs::set_permissions(&flag, fs::Permissions::from_mode(0o600)).unwrap();
        let lane = posture_lane(&dir, Some(&dir), 640);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(lane, None);
    }

    /// The notice surface stays: a standing owner notice still renders.
    #[test]
    fn the_owner_notice_still_renders() {
        let dir = scratch("notice");
        fs::write(dir.join("owner-notice"), br#"{"text": "back at  noon"}"#).unwrap();
        let lane = posture_lane(&dir, Some(&dir), 640);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(lane.as_deref(), Some("[fleet posture] back at noon"));
    }

    /// Standing notice includes `"by"` and `"ts"` in PT (`By, MM-DD H:MM AM/PM PT, standing: TEXT`),
    /// with graceful fallbacks when either field is missing or unparseable.
    #[test]
    fn the_owner_notice_renders_by_and_pt_stamp_when_present() {
        let dir = scratch("notice-stamp");
        let check = |body: &str, expected: &str| {
            fs::write(dir.join("owner-notice"), body).unwrap();
            assert_eq!(posture_lane(&dir, Some(&dir), 640).as_deref(), Some(expected), "body={body}");
        };
        check(
            r#"{"v": 1, "text": "keep polishing  fab, get the next version live .", "by": "alice", "door": "owner-prompt:demo-front", "ts": "2026-12-25T19:36:42Z"}"#,
            "[fleet posture] Alice, 12-25 11:36 AM PT, standing: keep polishing fab, get the next version live .",
        );
        // Numeric epoch ts (as console chat writes via now_s()) and DST (PDT, UTC-7).
        check(
            r#"{"v": 1, "text": "back at 3pm", "by": "Alice", "door": "web", "ts": 1783188300}"#,
            "[fleet posture] Alice, 07-04 11:05 AM PT, standing: back at 3pm",
        );
        // Only "by" present or unparseable "ts".
        check(
            r#"{"text": "check in later", "by": "alice", "ts": "not-a-ts"}"#,
            "[fleet posture] Alice, standing: check in later",
        );
        // Only "ts" present ("by" missing/empty).
        check(
            r#"{"text": "check in later", "by": " ", "ts": "2026-12-25T19:36:42Z"}"#,
            "[fleet posture] 12-25 11:36 AM PT, standing: check in later",
        );
        // Epoch 0 / fallback timestamp is treated as absent.
        check(
            r#"{"text": "check in later", "by": "alice", "ts": 0}"#,
            "[fleet posture] Alice, standing: check in later",
        );
        // Legacy text-only record still falls back to plain "[fleet posture] TEXT".
        check(
            r#"{"text": "back at  noon"}"#,
            "[fleet posture] back at noon",
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn hook_home_with_reflexes(label: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = scratch(label);
        fs::create_dir_all(dir.join("reflexes")).unwrap();
        for (name, body) in files {
            fs::write(dir.join("reflexes").join(name), body).unwrap();
        }
        fs::create_dir_all(dir.join("rules")).unwrap();
        fs::write(
            dir.join("rules/ups_quiet.ts"),
            "export const descriptor = { id: \"ups-quiet\", phase: \"judge\", events: [\"UserPromptSubmit\"], cost: \"cheap\", facts: [], effects: [] };\nexport function judge(_facts: any) { return { kind: \"abstain\" }; }\n",
        )
        .unwrap();
        dir
    }

    fn run_ups(global: &std::path::Path, payload: serde_json::Value) -> String {
        use fleetd_infra::duty::{Call as DutyCall, Duty, Roster};
        use std::time::{Duration, Instant};

        struct EmptyRoster;
        impl Roster for EmptyRoster {
            fn known(&self, _name: &str) -> Option<bool> {
                None
            }
        }

        let duty = crate::rulewall::open(global).expect("open hooks duty");
        let mut env = serde_json::Map::new();
        env.insert("HOME".into(), serde_json::json!(global.to_string_lossy()));
        let req = serde_json::json!({
            "event": "UserPromptSubmit",
            "payload": payload,
            "env": env,
        });
        let ans = duty
            .call(&DutyCall {
                op: "hook.policy",
                request: req.as_object().unwrap(),
                caller: None,
                roster: &EmptyRoster,
                deadline: Instant::now() + Duration::from_secs(30),
            })
            .expect("hook.policy succeeds");
        ans.to_string()
    }

    #[test]
    fn live_regex_patterns_match_owner_corrections() {
        let dir = hook_home_with_reflexes(
            "regex-live",
            &[
                (
                    "reflex-correction-language.md",
                    "---\nmetadata:\n  id: correction-language\n  steer: Correction detected: capture it durably.\n  signal: prompt\n  pattern: \\b(no,? actually|that'?s (wrong|not what)|i told you|(like|as) i said|i (thought i )?said (to|not to|do|don'?t|go|use|stop|no)|stop doing)\\b\n  arrival: typed\n  status: live\n---\n",
                ),
                (
                    "reflex-repeat-correction-means-late-trigger.md",
                    "---\nmetadata:\n  id: repeat-correction-means-late-trigger\n  steer: The owner is repeating himself: rebind earlier.\n  signal: prompt\n  pattern: (over and over|again and again|for months|[0-9]+\\+? times|keep (saying|telling|asking)|(i've|i have|ive) (said|told|asked|defined)|same things? (over|again)|repeating myself)\n  arrival: typed\n  status: live\n---\n",
                ),
            ],
        );

        let corr = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-corr",
                "prompt": "No, actually that's wrong — please stop doing that.",
            }),
        );
        let repeat = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-repeat",
                "prompt": "I feel like I'm repeating myself — I keep saying to check first.",
            }),
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(
            corr.contains("Correction detected: capture it durably."),
            "expected correction-language reflex to fire on typed correction, got: {corr}"
        );
        assert!(
            repeat.contains("The owner is repeating himself: rebind earlier."),
            "expected repeat-correction reflex to fire on typed repeat, got: {repeat}"
        );
    }

    #[test]
    fn arrival_typed_suppresses_non_typed_arrivals_and_fires_on_typed() {
        let dir = hook_home_with_reflexes(
            "arrival-typed",
            &[(
                "reflex-typed-only.md",
                "---\nid: typed-only\nsteer: Typed-only correction reflex.\nsignal: prompt\npattern: \\b(stop doing|that'?s wrong)\\b\narrival: typed\nstatus: live\n---\n",
            )],
        );

        let typed = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-arr-1",
                "prompt": "Please stop doing that.",
            }),
        );
        let peer_wake = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-arr-2",
                "prompt": "[fleet chat #dev → seat @2026-12-09T17:00:00Z] peer: stop doing that",
            }),
        );
        let bg_notice = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-arr-3",
                "prompt": "<task-notification><status>completed</status>that's wrong</task-notification>",
            }),
        );
        let cron_turn = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-arr-4",
                "turnOrigin": "cron",
                "prompt": "stop doing that",
            }),
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(
            typed.contains("Typed-only correction reflex."),
            "expected typed arrival to fire arrival:typed reflex, got: {typed}"
        );
        assert!(
            !peer_wake.contains("Typed-only correction reflex."),
            "expected peer-wake arrival to suppress arrival:typed reflex, got: {peer_wake}"
        );
        assert!(
            !bg_notice.contains("Typed-only correction reflex."),
            "expected bg-result arrival to suppress arrival:typed reflex, got: {bg_notice}"
        );
        assert!(
            !cron_turn.contains("Typed-only correction reflex."),
            "expected cron arrival to suppress arrival:typed reflex, got: {cron_turn}"
        );
    }

    #[test]
    fn invalid_regex_degrades_safely_without_panic() {
        let dir = hook_home_with_reflexes(
            "invalid-regex",
            &[
                (
                    "reflex-bad.md",
                    "---\nid: bad-regex\nsteer: Should never fire.\nsignal: prompt\npattern: [unclosed(group\nstatus: live\n---\n",
                ),
                (
                    "reflex-good.md",
                    "---\nid: good-regex\nsteer: Valid sibling still fires.\nsignal: prompt\npattern: \\bhello\\b\nstatus: live\n---\n",
                ),
            ],
        );

        let ans = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-invalid",
                "prompt": "hello [unclosed(group world",
            }),
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(
            !ans.contains("Should never fire."),
            "invalid regex must be skipped safely, got: {ans}"
        );
        assert!(
            ans.contains("Valid sibling still fires."),
            "valid sibling reflex must still fire, got: {ans}"
        );
    }

    /// Published `.state/pulse.json` from bones renders `[fleet state] <line>` instead of `unread`.
    #[test]
    fn state_lane_reads_published_bones_pulse_json() {
        let dir = scratch("state-published");
        let state_dir = dir.join(".state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            state_dir.join("pulse.json"),
            br#"{"line":"obligations: 0 open \u00b7 BNW RED: 1 (oldest 65m: task/1)","updated_at":1700000000.0}"#,
        )
        .unwrap();
        let zero = crate::facts::owed_by::OwedCounts::default();
        let lane = state_lane(&dir, 640, true, zero, None, None);
        let owed = state_lane(&dir, 640, true, crate::facts::owed_by::OwedCounts { chat_pending: 2, melds: 1 }, None, None);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            lane.line.as_deref(),
            Some("[fleet state] obligations: 0 open \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
        assert_eq!(
            owed.line.as_deref(),
            Some("[fleet state] obligations: 3 open (2 fleet chat pending, 1 fleet chat meld status) \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
    }

    #[test]
    fn state_lane_scopes_obligations_to_the_prompting_seat() {
        let dir = scratch("state-owners");
        let state_dir = dir.join(".state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            state_dir.join("pulse.json"),
            br#"{"line":"obligations: 5 open \u00b7 BNW RED: 1 (oldest 65m: task/1)","updated_at":1700000000.0,"owners":{"seat-a":{"count":2,"oldest":"task/7","since":1700000000.0},"seat-b":{"count":3,"oldest":"task/3","since":1699990000.0}}}"#,
        )
        .unwrap();
        let zero = crate::facts::owed_by::OwedCounts::default();
        let a = state_lane(&dir, 640, true, zero, Some("seat-a"), None);
        assert_eq!(
            a.line.as_deref(),
            Some("[fleet state] you owe 2: task/7 (since 22:13Z) \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
        let clause = "you owe 2: task/7 (since 22:13Z)";
        assert_eq!(a.clause.as_deref(), Some(clause));
        assert!(!a.clear_owes);
        // What the seat owes by chat/meld folds into the same clause, naming only the non-zero command.
        let a_owed = state_lane(&dir, 640, true, crate::facts::owed_by::OwedCounts { chat_pending: 1, melds: 0 }, Some("seat-a"), None);
        assert_eq!(
            a_owed.line.as_deref(),
            Some("[fleet state] you owe 3: task/7 (since 22:13Z) (1 yours: fleet chat pending) \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
        // seat-b reads its own oldest.
        let b = state_lane(&dir, 640, true, zero, Some("seat-b"), None);
        assert!(
            b.line.as_deref().is_some_and(|l| l.contains("you owe 3: task/3 (since ")),
            "seat-b line: {:?}",
            b.line
        );
        // A seat the owners map does not name owes only its chat/meld debts; owes nothing at all -> the
        // clause is dropped and the lane clears the heard digest.
        let idle = state_lane(&dir, 640, true, zero, Some("seat-c"), None);
        assert_eq!(
            idle.line.as_deref(),
            Some("[fleet state] BNW RED: 1 (oldest 65m: task/1)")
        );
        assert!(idle.clause.is_none());
        assert!(idle.clear_owes);
        let chat_only = state_lane(&dir, 640, true, crate::facts::owed_by::OwedCounts { chat_pending: 2, melds: 0 }, Some("seat-c"), None);
        assert_eq!(
            chat_only.line.as_deref(),
            Some("[fleet state] you owe 2: fleet chat pending \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
        let meld_only = state_lane(&dir, 640, true, crate::facts::owed_by::OwedCounts { chat_pending: 0, melds: 1 }, Some("seat-c"), None);
        assert_eq!(
            meld_only.line.as_deref(),
            Some("[fleet state] you owe 1: fleet chat meld status \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
        let both = state_lane(&dir, 640, true, crate::facts::owed_by::OwedCounts { chat_pending: 1, melds: 1 }, Some("seat-c"), None);
        assert_eq!(
            both.line.as_deref(),
            Some("[fleet state] you owe 2: 1 fleet chat pending, 1 fleet chat meld status \u{00b7} BNW RED: 1 (oldest 65m: task/1)")
        );
        assert_eq!(
            super::owe_clause(1, Some("mood-blocker/otter-1"), None, zero),
            "you owe 1: mood-blocker/otter-1; ends with a task --ref mood:otter-1 (or --ref friction-cause:pain|<slug> for the pain it names), or its next check-in without a blocker"
        );
        assert_eq!(
            super::owe_clause(1, Some("mood-pain/hang"), None, zero),
            "you owe 1: mood-pain/hang; ends with a task --ref mood:hang"
        );
        // The clause this context already heard is not said again; a changed one is.
        let digest = fleetd_infra::crypto::sha256_hex(clause.as_bytes())[..16].to_string();
        let heard = state_lane(&dir, 640, true, zero, Some("seat-a"), Some(digest.as_str()));
        assert_eq!(
            heard.line.as_deref(),
            Some("[fleet state] BNW RED: 1 (oldest 65m: task/1)")
        );
        assert!(heard.clause.is_none());
        assert!(!heard.clear_owes);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Absent `.state/pulse.json` stays fail-closed when active and silent when inactive.
    #[test]
    fn state_lane_reports_unread_when_pulse_not_published() {
        let dir = scratch("state-missing");
        let zero = crate::facts::owed_by::OwedCounts::default();
        assert_eq!(
            state_lane(&dir, 640, true, zero, None, None).line.as_deref(),
            Some("[fleet state] unread: bones pulse not published")
        );
        assert!(state_lane(&dir, 640, false, zero, None, None).line.is_none());
        assert_eq!(
            state_lane(&dir, 640, true, crate::facts::owed_by::OwedCounts { chat_pending: 2, melds: 0 }, None, None).line.as_deref(),
            Some("[fleet state] obligations: 2 open (2 yours: fleet chat pending) \u{00b7} unread: bones pulse not published")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn null_or_empty_agent_id_classifies_typed_and_fires_arrival_typed_reflex() {
        let prompt = "Please stop doing that.";
        for payload in [
            serde_json::json!({ "agent_id": null, "prompt": prompt }),
            serde_json::json!({ "agent_id": "", "prompt": prompt }),
            serde_json::json!({ "agentId": null, "prompt": prompt }),
            serde_json::json!({ "agentId": "", "prompt": prompt }),
        ] {
            let map = payload.as_object().unwrap();
            assert_eq!(
                super::classify_prompt_arrival(map, prompt),
                "typed",
                "falsy agent_id/agentId must classify as typed: {payload}"
            );
        }
        for payload in [
            serde_json::json!({ "agent_id": "sub-1", "prompt": prompt }),
            serde_json::json!({ "agentId": "sub-2", "prompt": prompt }),
        ] {
            let map = payload.as_object().unwrap();
            assert_eq!(
                super::classify_prompt_arrival(map, prompt),
                "non-typed",
                "non-empty agent_id/agentId must classify as non-typed: {payload}"
            );
        }

        let dir = hook_home_with_reflexes(
            "arrival-null-agent-id",
            &[(
                "reflex-typed-only.md",
                "---\nid: typed-only\nsteer: Typed-only correction reflex.\nsignal: prompt\npattern: \\b(stop doing)\\b\narrival: typed\nstatus: live\n---\n",
            )],
        );
        let null_id = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-null-aid",
                "agent_id": null,
                "prompt": prompt,
            }),
        );
        let empty_id = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-empty-aid",
                "agent_id": "",
                "prompt": prompt,
            }),
        );
        let sub_id = run_ups(
            &dir,
            serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "sess-sub-aid",
                "agent_id": "sub-1",
                "prompt": prompt,
            }),
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(
            null_id.contains("Typed-only correction reflex."),
            "expected agent_id:null to fire arrival:typed reflex, got: {null_id}"
        );
        assert!(
            empty_id.contains("Typed-only correction reflex."),
            "expected agent_id:\"\" to fire arrival:typed reflex, got: {empty_id}"
        );
        assert!(
            !sub_id.contains("Typed-only correction reflex."),
            "expected non-empty agent_id to suppress arrival:typed reflex, got: {sub_id}"
        );
    }
}
