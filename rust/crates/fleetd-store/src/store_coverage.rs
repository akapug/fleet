//! Two directions. The CLAUSE direction (default) splits each instruction file into clauses and
//! asks the store's own JIT lane whether each fires — a PROXY, never proof. The STORE direction
//! (`--store`) asks the reverse: does each store rule reach a seat, each unreachable rule named
//! with its class and why. Reads only; never writes. Inputs that cannot be stood on REFUSE the
//! whole run by name before anything resolves.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::settings_ops::SettingsEngine;
use crate::store_cmd_argv::ParsedArgs;
use crate::store_jit;
use crate::store_model::{self, Generic, StoreEntry};
use crate::store_obs;
use crate::store_resolve::{self, Census, Lane};
use crate::store_scope::RegistryLens;
use fleetd_infra::regex::Regex;

const HIT: &str = "HIT";
const WEAK: &str = "WEAK";
const MISS: &str = "MISS";
const REACHABLE_PINNED: &str = "REACHABLE-PINNED";
const REACHABLE_JIT: &str = "REACHABLE-JIT";
const UNREACHABLE: [&str; 8] = [
    "UNREACHABLE-DORMANT",
    "UNREACHABLE-EPISODIC",
    "UNREACHABLE-EXPIRED",
    "UNREACHABLE-NOT-LIVE",
    "UNREACHABLE-CONSTRAINT",
    "UNREACHABLE-ALIAS",
    "UNREACHABLE-NO-PROBES",
    "UNREACHABLE-NO-SEAT",
];
const RESOLVE_CAP: usize = 4;

struct Re {
    heading: Regex,
    item: Regex,
    fence: Regex,
    table_rule: Regex,
    cited: Regex,
}

fn res() -> &'static Re {
    static RE: OnceLock<Re> = OnceLock::new();
    RE.get_or_init(|| Re {
        heading: Regex::new(r"(#{1,6})\s+(.*)").unwrap(),
        item: Regex::new(r"(?:[-*+]|\d{1,3}[.)])\s+\S").unwrap(),
        fence: Regex::new(r"\s{0,3}(```|~~~)").unwrap(),
        table_rule: Regex::new(r"\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*").unwrap(),
        cited: Regex::new(r"`([a-z0-9]{1,20}(?:-[a-z0-9]{1,20}){2,})`").unwrap(),
    })
}

/// `coverage.Refusal`.
pub(crate) struct Refusal(pub String);
impl Refusal {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

fn setting_val(settings: &SettingsEngine, key: &str, now: f64) -> Option<Value> {
    settings.get(key, None, now).ok().map(|r| r.value)
}

fn setting_strings(settings: &SettingsEngine, key: &str, now: f64) -> Vec<String> {
    setting_val(settings, key, now)
        .and_then(|v| v.as_array().cloned())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// `store.coverage_files`, those that are there and those that are not. `{repo}` is the checkout the caller stands in, or
/// its directory outside one.
fn default_paths(settings: &SettingsEngine, cwd: &str, now: f64) -> (Vec<String>, Vec<String>) {
    let home = store_obs::home_dir().unwrap_or_default();
    let checkout = Path::new(cwd).ancestors().find(|d| d.join(".git").exists()).unwrap_or(Path::new(cwd));
    setting_strings(settings, "store.coverage_files", now)
        .into_iter()
        .map(|p| p.replace("{home}", &home).replace("{repo}", &checkout.to_string_lossy()))
        .partition(|p| std::fs::symlink_metadata(p).is_ok())
}

fn checked_path(path: &str) -> Result<PathBuf, Refusal> {
    let abs = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    // normpath: resolve . and .. lexically
    let mut clean = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    let path = clean;
    // every component must not be a symlink
    let mut here = path.clone();
    loop {
        if std::fs::symlink_metadata(&here)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(Refusal::new(format!(
                "{}: crosses a symlink at {}; name the real file",
                path.display(),
                here.display()
            )));
        }
        match here.parent() {
            Some(p) if p != here => here = p.to_path_buf(),
            _ => break,
        }
    }
    Ok(path)
}

/// `coverage.read_text`: (absolute path, text) through the no-symlink/O_NOFOLLOW door.
fn read_text(path: &str) -> Result<(String, String), Refusal> {
    const COVERAGE_MAX_BYTES: u64 = 4 * 1024 * 1024;
    let path = checked_path(path)?;
    let disp = path.display();
    let unreadable = |e: std::io::Error| Refusal::new(format!("{disp}: unreadable ({e})"));
    let too_big = || Refusal::new(format!("{disp}: exceeds {COVERAGE_MAX_BYTES} byte cap"));
    // fleetd_infra::fs::open_no_follow is the O_NOFOLLOW door (libc lives in the base crate).
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = fleetd_infra::fs::open_no_follow(&path, &mut opts, false).map_err(unreadable)?;
    let meta = file.metadata().map_err(unreadable)?;
    if !meta.is_file() {
        return Err(Refusal::new(format!("{disp}: not a regular file")));
    }
    if meta.len() > COVERAGE_MAX_BYTES {
        return Err(too_big());
    }
    use std::io::Read;
    let mut raw = Vec::new();
    file.take(COVERAGE_MAX_BYTES + 1).read_to_end(&mut raw).map_err(unreadable)?;
    if raw.len() as u64 > COVERAGE_MAX_BYTES {
        return Err(too_big());
    }
    let text = String::from_utf8(raw).map_err(|_| Refusal::new(format!("{disp}: not UTF-8 text")))?;
    Ok((disp.to_string(), text))
}

fn compile_marks(settings: &SettingsEngine, now: f64) -> Result<Vec<Regex>, Refusal> {
    setting_strings(settings, "store.coverage_verbatim_marks", now)
        .into_iter()
        .map(|p| {
            fleetd_infra::regex::python(&p)
                .map_err(|e| Refusal::new(format!("store.coverage_verbatim_marks: {p:?} does not compile ({e})")))
        })
        .collect()
}

fn marked(text: &str, pats: &[Regex]) -> bool {
    pats.iter().any(|p| p.is_match(text))
}

#[derive(Clone)]
struct Clause {
    line: usize,
    heading: Vec<String>,
    text: String,
    verbatim: bool,
}

/// `coverage.clauses` — the deterministic line-based splitter.
// The flush!/begin! macros assign cur_start/cur_kind unconditionally; the "never read"
// warnings are an artifact of every flush being followed by a begin — allow locally.
#[allow(unused_assignments)]
fn clauses(text: &str, pats: &[Regex]) -> Vec<Clause> {
    let re = res();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    let mut heads: Vec<(usize, String, bool)> = Vec::new();
    let mut cur_lines: Vec<String> = Vec::new();
    let mut cur_start = 0usize;
    let mut cur_kind = "";
    let mut fence: Option<String> = None;
    let mut gap = false;

    macro_rules! flush {
        () => {{
            let body = cur_lines.join("\n").trim().to_string();
            if !body.is_empty() {
                out.push(Clause {
                    line: cur_start,
                    heading: heads.iter().map(|h| h.1.clone()).collect(),
                    text: body.clone(),
                    verbatim: marked(&body, pats) || heads.iter().any(|h| h.2),
                });
            }
            cur_lines.clear();
            cur_start = 0;
            cur_kind = "";
        }};
    }
    macro_rules! begin {
        ($n:expr, $line:expr, $kind:expr) => {{
            flush!();
            cur_lines.push($line.to_string());
            cur_start = $n;
            cur_kind = $kind;
        }};
    }

    for (i, line) in lines.iter().enumerate() {
        let n = i + 1;
        if let Some(f) = &fence {
            cur_lines.push((*line).to_string());
            if line.trim_start().starts_with(f.as_str()) {
                fence = None;
                flush!();
            }
            continue;
        }
        if let Some(c) = re.fence.captures(line).filter(|c| c.get(0).is_some_and(|m| m.start() == 0)) {
            let f = c.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            begin!(n, line, "fence");
            fence = Some(f);
            continue;
        }
        if let Some(c) = re.heading.captures(line).filter(|c| c.get(0).is_some_and(|m| m.start() == 0)) {
            flush!();
            let level = c.get(1).map(|m| m.as_str().len()).unwrap_or(0);
            let title = c.get(2).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
            while heads.last().is_some_and(|h| h.0 >= level) {
                heads.pop();
            }
            heads.push((level, title.clone(), marked(&title, pats)));
            gap = false;
            continue;
        }
        if line.trim().is_empty() {
            if cur_kind != "item" {
                flush!();
            }
            gap = true;
            continue;
        }
        if line.trim_start().starts_with('|') {
            let is_table_rule = |s: &str| {
                let t = s.trim();
                re.table_rule.find(t).is_some_and(|m| m.as_str() == t)
            };
            let nxt = lines.get(i + 1).copied().unwrap_or("");
            if is_table_rule(line) || is_table_rule(nxt) {
                flush!();
            } else {
                begin!(n, line, "row");
                flush!();
            }
            gap = false;
            continue;
        }
        let indented = line.chars().next().is_some_and(char::is_whitespace);
        if re.item.find(line).is_some_and(|m| m.start() == 0) {
            begin!(n, line, "item");
        } else if (indented && (cur_kind == "item" || cur_kind == "para"))
            || (cur_kind == "para" && !gap)
        {
            cur_lines.push((*line).to_string());
        } else {
            begin!(n, line, "para");
        }
        gap = false;
    }
    flush!();
    out
}

fn clip(text: &str, width: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= width {
        return one;
    }
    let keep = width.saturating_sub(1).max(1);
    let cut: String = one.chars().take(keep).collect();
    format!("{cut}…")
}

fn slug_raw(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c.to_ascii_lowercase());
            prev_dash = c == '-';
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn py_slug(raw: &str) -> String {
    // pk.slug(s) cap 60 — same as store_noise's; duplicated here to keep modules independent.
    let cut: String = slug_raw(raw).chars().take(60).collect();
    if cut.is_empty() { "default".into() } else { cut }
}

fn typed_id(e: &StoreEntry) -> String {
    let mut key = py_slug(&e.id);
    if key.ends_with('-') {
        // pk.slug(raw, cap=len(raw)) then run to next non-dash
        let fb: Vec<char> = slug_raw(&e.id).chars().collect();
        let mut n = key.chars().count() + 1;
        while n < fb.len() && fb[n - 1] == '-' {
            n += 1;
        }
        key = fb[..n].iter().collect();
    }
    format!("{}:{}", e.entry_type, key)
}

// ---------------------------------------------------------------------------
// clause direction
// ---------------------------------------------------------------------------

struct LaneView {
    lane: std::sync::Arc<Lane>,
    census: Census,
    rank_multi: bool,
    pinned: Vec<StoreEntry>,
    ids: HashMap<String, String>,
    generic: Generic,
}

fn lens_of(path: &str, project: Option<&str>, registry: &RegistryLens) -> Option<String> {
    if let Some(p) = project {
        return Some(p.to_string());
    }
    let dir = Path::new(path).parent().unwrap_or(Path::new("/"));
    registry
        .project_for_cwd(&dir.display().to_string())
        .ok()
        .flatten()
}

fn build_lane(state_root: &Path, lens: Option<&str>, now: f64) -> LaneView {
    let lane = store_jit::lane(state_root, lens, now);
    let census = Census::load(state_root);
    let rank_multi = store_resolve::rank_multi(state_root);
    // live = load_all(project=lens, scope_fence=bool(lens)): injectable + unexpired + dormant kept
    let live: Vec<StoreEntry> = store_model::load_all_rows(state_root, lens, now)
        .into_iter()
        .filter(|e| {
            matches!(e.status.as_str(), "live" | "provisional")
                && !store_model::expired(e, now)
                && e.injects_into(lens, lens.is_some())
        })
        .collect();
    let mut pinned: Vec<StoreEntry> = live.iter().filter(|e| e.load_class == "always").cloned().collect();
    let entry_recency = |e: &StoreEntry| {
        store_model::recency(if e.last_updated.is_empty() { &e.stated_ts } else { &e.last_updated })
    };
    pinned.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then(entry_recency(a).total_cmp(&entry_recency(b)))
            .then(a.id.cmp(&b.id))
    });
    let ids = live.iter().map(|e| (py_slug(&e.id), typed_id(e))).collect();
    LaneView {
        lane,
        census,
        rank_multi,
        pinned,
        ids,
        generic: Generic::new(&store_model::host_generic_words(state_root)),
    }
}

impl LaneView {
    /// `_Lane.measure`: (class, top, fired, pins, cited).
    fn measure(&self, text: &str, hit: f64, headings: &[String]) -> (String, f64, Vec<Value>, Vec<String>, Vec<Value>) {
        let fired: Vec<Value> = self
            .lane
            .resolve(text, &self.census, self.rank_multi, RESOLVE_CAP)
            .iter()
            .map(|(e, s)| json!({"id": typed_id(e), "score": store_obs::py_round(*s, 3)}))
            .collect();
        let top = fired.first().and_then(|f| f.get("score").and_then(Value::as_f64)).unwrap_or(0.0);
        let low = text.to_lowercase();
        let pins: Vec<String> = self
            .pinned
            .iter()
            .filter(|e| Lane::hits_specifically(e, &self.generic, &low))
            .map(typed_id)
            .collect();
        let klass = if !pins.is_empty() || (!fired.is_empty() && top >= hit) {
            HIT
        } else if fired.is_empty() {
            MISS
        } else {
            WEAK
        }
        .to_string();
        let named: HashSet<&str> = fired
            .iter()
            .filter_map(|f| f.get("id").and_then(Value::as_str))
            .chain(pins.iter().map(String::as_str))
            .collect();
        let mut hay = headings.join("\n");
        if !hay.is_empty() {
            hay.push('\n');
        }
        hay.push_str(text);
        let mut cited = Vec::new();
        let mut seen = BTreeSet::new();
        for cap in res().cited.captures_iter(&hay) {
            let token = cap.get(1).map_or("", |m| m.as_str());
            if !seen.insert(token) {
                continue;
            }
            let tid = self.ids.get(&py_slug(token));
            cited.push(json!({
                "id": tid.map_or(token, String::as_str),
                "in_store": tid.is_some(),
                "fired": tid.is_some_and(|t| named.contains(t.as_str())),
            }));
        }
        (klass, top, fired, pins, cited)
    }
}

fn get_f64(settings: &SettingsEngine, key: &str, now: f64, default: f64) -> f64 {
    setting_val(settings, key, now).and_then(|v| v.as_f64()).unwrap_or(default)
}

fn get_usize(settings: &SettingsEngine, key: &str, now: f64, default: usize) -> usize {
    setting_val(settings, key, now).and_then(|v| v.as_u64()).map_or(default, |n| n as usize)
}

struct FileReport {
    path: String,
    project: Option<String>,
    clauses: Vec<Value>,
}

struct ClauseReport {
    hit_score: f64,
    clip_chars: usize,
    files: Vec<FileReport>,
    /// The files of `store.coverage_files` that are not there.
    absent: Vec<String>,
    totals: BTreeMap<String, i64>,
}

fn coverage(
    state_root: &Path,
    settings: &SettingsEngine,
    registry: &RegistryLens,
    paths: &[String],
    project: Option<&str>,
    cwd: &str,
    now: f64,
) -> Result<ClauseReport, Refusal> {
    let (paths, absent) = if paths.is_empty() {
        default_paths(settings, cwd, now)
    } else {
        (paths.iter().map(|p| Path::new(cwd).join(p).to_string_lossy().into_owned()).collect(), Vec::new())
    };
    let width = get_usize(settings, "store.coverage_clip_chars", now, 60);
    let hit = get_f64(settings, "store.coverage_hit_score", now, 1.0);
    let pats = compile_marks(settings, now)?;
    let files: Vec<(String, String)> = paths.iter().map(|p| read_text(p)).collect::<Result<_, _>>()?;
    let mut report_files = Vec::new();
    let mut totals: BTreeMap<String, i64> = [HIT, WEAK, MISS, "clauses", "verbatim",
        "migrate_HIT", "migrate_WEAK", "migrate_MISS", "cited_absent", "cited_silent"]
        .iter().map(|k| (k.to_string(), 0)).collect();
    let mut lanes: HashMap<Option<String>, LaneView> = HashMap::new();
    for (path, text) in &files {
        let lens = lens_of(path, project, registry);
        let lane = lanes
            .entry(lens.clone())
            .or_insert_with(|| build_lane(state_root, lens.as_deref(), now));
        let mut rows = Vec::new();
        for c in clauses(text, &pats) {
            let (klass, top, fired, pins, cited) = lane.measure(&c.text, hit, &c.heading);
            for x in &cited {
                if x.get("in_store") == Some(&Value::Bool(false)) {
                    *totals.get_mut("cited_absent").unwrap() += 1;
                }
                if vbool(x, "in_store") && x.get("fired") == Some(&Value::Bool(false)) {
                    *totals.get_mut("cited_silent").unwrap() += 1;
                }
            }
            rows.push(json!({
                "line": c.line,
                "heading": c.heading.iter().map(|h| clip(h, width)).collect::<Vec<_>>(),
                "text": clip(&c.text, width),
                "class": klass,
                "score": top,
                "verbatim": c.verbatim,
                "fired": fired,
                "pinned": pins,
                "cited": cited,
            }));
            *totals.get_mut("clauses").unwrap() += 1;
            *totals.entry(klass.clone()).or_insert(0) += 1;
            if c.verbatim {
                *totals.get_mut("verbatim").unwrap() += 1;
            } else {
                *totals.entry(format!("migrate_{klass}")).or_insert(0) += 1;
            }
        }
        report_files.push(FileReport { path: path.clone(), project: lens, clauses: rows });
    }
    Ok(ClauseReport { hit_score: hit, clip_chars: width, files: report_files, absent, totals })
}

fn vstr<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn vi64(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(0)
}

fn vbool(v: &Value, k: &str) -> bool {
    v.get(k) == Some(&Value::Bool(true))
}

fn render(report: &ClauseReport) -> String {
    let mut out = vec![format!(
        "fleet store coverage: HIT = best firing entry scores >= {} (store.coverage_hit_score), WEAK = fires below it, MISS = nothing fires. A PROXY: an entry that fires shares vocabulary with the clause; it is not proof it states the same rule; confirm each id with `fleet store get <id>`.",
        store_obs::py_g(report.hit_score)
    )];
    for path in &report.absent {
        out.push(String::new());
        out.push(format!("{path}  is not there (store.coverage_files). Name another: `fleet store coverage PATH`"));
    }
    for f in &report.files {
        out.push(String::new());
        out.push(format!("{}  [lens: {}, {} clauses]", f.path, f.project.as_deref().unwrap_or("global"), f.clauses.len()));
        for r in &f.clauses {
            let heading = r.get("heading").and_then(Value::as_array).and_then(|a| a.last()).and_then(Value::as_str).unwrap_or("-");
            let ids = match r.get("fired").and_then(Value::as_array).filter(|a| !a.is_empty()) {
                None => "-".to_string(),
                Some(a) => a
                    .iter()
                    .map(|x| format!("{} {:.2}", vstr(x, "id"), x.get("score").and_then(Value::as_f64).unwrap_or(0.0)))
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let pins_txt = r
                .get("pinned")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| format!(" | pinned: {}", a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")))
                .unwrap_or_default();
            let mut cites = String::new();
            for x in r.get("cited").and_then(Value::as_array).into_iter().flatten() {
                let word = if vbool(x, "fired") { "fires" } else if vbool(x, "in_store") { "in store, silent" } else { "no store entry" };
                let _ = write!(cites, " | cites {} ({word})", vstr(x, "id"));
            }
            out.push(format!(
                "  L{:<4} {:<4} {:>5.2} {} [{}] {} -> {}{}{}",
                r.get("line").and_then(Value::as_u64).unwrap_or(0),
                vstr(r, "class"),
                r.get("score").and_then(Value::as_f64).unwrap_or(0.0),
                if vbool(r, "verbatim") { "OWNER-TEXT" } else { "          " },
                heading, vstr(r, "text"), ids, pins_txt, cites
            ));
        }
    }
    let t = &report.totals;
    let g = |k: &str| *t.get(k).unwrap_or(&0);
    out.push(String::new());
    out.push(format!(
        "TOTAL {} clauses: HIT {}, WEAK {}, MISS {}; OWNER-TEXT {} (stays by ruling). To prove before any file shrinks (OWNER-TEXT excluded): HIT {}, WEAK {}, MISS {}.",
        g("clauses"), g(HIT), g(WEAK), g(MISS), g("verbatim"),
        g("migrate_HIT"), g("migrate_WEAK"), g("migrate_MISS")
    ));
    out.push(format!(
        "Backticked ids: {} name no store entry (a missing proof, or a repo or path name spelled like an id: check each), {} are in the store but do not fire on their clause.",
        g("cited_absent"), g("cited_silent")
    ));
    out.join("\n")
}

// ---------------------------------------------------------------------------
// store direction: does each STORE rule reach a seat?
// ---------------------------------------------------------------------------

/// `registryread.read_projects`'s `why` arm, as coverage._project_lenses words it.
fn unreadable_registry(why: &str) -> Refusal {
    Refusal::new(format!(
        "the project registry could not be read ({why}), so the project lenses are unknown and the global lens alone must not be read as the whole store"
    ))
}

/// `_project_lenses`: the registered project keys, or a Refusal.
fn project_lenses(state_root: &Path) -> Result<Vec<String>, Refusal> {
    let named = state_root.join("registry.json");
    let reg = fleetd_infra::fs::shared_target(&named).map_err(|e| unreadable_registry(&e.to_string()))?;
    let dangling = reg != named && std::fs::symlink_metadata(&reg).is_err();
    let meta = if dangling { std::fs::symlink_metadata(&named) } else { std::fs::symlink_metadata(&reg) };
    let Ok(meta) = meta else {
        let orphans = project_stores_on_disk(state_root)?;
        if orphans.is_empty() {
            return Ok(Vec::new());
        }
        return Err(Refusal::new(format!(
            "the project registry is absent but {} project store(s) remain on disk ({}): their lenses are unnamed, so the global lens alone must not be read as the whole store",
            orphans.len(),
            orphans.join(", ")
        )));
    };
    if dangling || meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Refusal::new(
            "the project registry path exists but cannot be opened (a dangling symlink): it is present and unreadable, so the project lenses are unknown and the global lens alone must not be read as the whole store",
        ));
    }
    let raw = fleetd_infra::fs::read_regular(&reg)
        .map_err(|e| unreadable_registry(&e.to_string()))?;
    let doc: Value = serde_json::from_slice(&raw)
        .map_err(|e| unreadable_registry(&e.to_string()))?;
    let malformed = |why: String| {
        Refusal::new(format!(
            "the project registry is malformed ({why}), so the project lenses cannot be named and the global lens alone must not be read as the whole store"
        ))
    };
    let projects = doc
        .get("projects")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed("projects is not an object".to_string()))?;
    let mut keys = Vec::new();
    for (k, v) in projects {
        if !v.is_object() {
            return Err(malformed(format!(
                "project {} is not an object",
                store_obs::py_repr_str(k)
            )));
        }
        keys.push(k.clone());
    }
    keys.sort();
    Ok(keys)
}

/// `_project_stores_on_disk`: project dirs under the fleet home still holding a store subdir.
fn project_stores_on_disk(state_root: &Path) -> Result<Vec<String>, Refusal> {
    let base = store_obs::fleet_home(state_root);
    let glob = state_root.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    let entries = match std::fs::read_dir(&base) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(Refusal::new(format!(
                "the fleet home could not be listed ({e}), so whether any project store is on disk is unknown"
            )))
        }
    };
    let subs = store_model::SCAN_SUBDIRS;
    let mut found = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == glob || name.starts_with('.') {
            continue;
        }
        for sub in subs {
            if e.path().join(sub).is_dir() || (sub == "premises" && e.path().join("adopted").is_dir()) {
                found.push(name);
                break;
            }
        }
    }
    found.sort();
    Ok(found)
}

/// `_population`: every entry across every lens, deduped by path.
fn population(state_root: &Path, now: f64) -> Result<Vec<StoreEntry>, Refusal> {
    let lenses = project_lenses(state_root)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for lens in std::iter::once(None).chain(lenses.into_iter().map(Some)) {
        let rows = store_model::load_all_rows(state_root, lens.as_deref(), now);
        for e in rows {
            let key = if !e.path.as_os_str().is_empty() {
                e.path.display().to_string()
            } else {
                format!("{}:{}", e.entry_type, py_slug(&e.id))
            };
            if seen.insert(key) {
                out.push(e);
            }
        }
    }
    Ok(out)
}

fn entry_class(e: &StoreEntry, now: f64) -> (&'static str, String) {
    let status = e.status.as_str();
    let kind = e.entry_type.as_str();
    if !matches!(status, "live" | "provisional") {
        return ("UNREACHABLE-NOT-LIVE", format!("status is {}, which the inject lane admission (INJECTABLE_STATUSES) excludes", store_obs::py_repr_str(status)));
    }
    if kind == "constraint" {
        return ("UNREACHABLE-CONSTRAINT", "enforced by a checker through doctor, never injected (load_class is forced dormant)".to_string());
    }
    if !store_resolve::JIT_TYPES.contains(&kind) {
        return ("UNREACHABLE-EPISODIC", format!("type {} is not a JIT lane type", store_obs::py_repr_str(kind)));
    }
    if store_model::expired(e, now) {
        return ("UNREACHABLE-EXPIRED", format!("valid_until {} has passed", store_obs::py_repr_str(&e.valid_until)));
    }
    // seat reach: counts is always None here -> fail-open True (no UNREACHABLE-NO-SEAT)
    if e.load_class == "always" {
        return (REACHABLE_PINNED, "load_class=always: carries to its scope's seats every turn".to_string());
    }
    if e.load_class == "dormant" {
        return ("UNREACHABLE-DORMANT", "load_class=dormant: the JIT lane's candidate filter excludes it".to_string());
    }
    if kind == "lexicon" && !e.canonical.trim().is_empty() {
        return ("UNREACHABLE-ALIAS", "a lexicon synonym stub: its probes fold into the canonical entry, so it never competes as its own candidate".to_string());
    }
    // _probes(e) non-empty: only a capability can carry none (keywords + gate probes both empty)
    if kind == "capability"
        && store_model::cells(&e.keywords).is_empty()
        && store_model::cells(&e.gate_probes).is_empty()
    {
        return ("UNREACHABLE-NO-PROBES", "no id or keyword probe the lane can match a turn against".to_string());
    }
    (REACHABLE_JIT, "a JIT candidate: reaches its scope's seats on a turn whose words hit it".to_string())
}

/// The act-bound rules nothing says at their act (door_rules.rs), as rows.
fn door_silent(rows: &[StoreEntry], state_root: &Path, settings: &SettingsEngine, now: f64) -> Value {
    let listed: BTreeSet<String> = setting_strings(settings, "door.rules", now)
        .into_iter()
        .chain(crate::door_rules::local_rules(state_root))
        .collect();
    let meld_first = setting_strings(settings, "judge.rungs", now).iter().any(|r| r == "meld-first");
    crate::door_rules::silent(rows, &listed, meld_first, now)
        .iter()
        .map(|s| json!({"id": typed_id(s.entry), "project": s.entry.project_owner(), "routes": s.routes, "unmatchable": s.unmatchable}))
        .collect()
}

/// One line that counts the silent bindings, and with `named` each of them.
fn render_silent(silent: &Value, named: bool) -> Vec<String> {
    let rows = silent.as_array().map(Vec::as_slice).unwrap_or_default();
    let dead = rows.iter().filter(|r| vbool(r, "unmatchable")).count();
    let more = if named || rows.is_empty() { "." } else { "; `fleet store coverage --store` names them." };
    let mut out = vec![format!(
        "SILENT AT ITS ACT {}: rules bound to an act (route:act.*) that nothing says there, {dead} of them bound to an act no call can match. They still come up by their words. List one in door.rules, or take the binding off with `fleet store keywords ID --remove CELL`{more}",
        rows.len()
    )];
    for r in rows.iter().filter(|_| named) {
        let routes: Vec<&str> = r.get("routes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let note = if vbool(r, "unmatchable") { " (no call matches)" } else { "" };
        out.push(format!("  {} [scope {}] {}{note}", vstr(r, "id"), vstr(r, "project"), routes.join(" ")));
    }
    out
}

fn store_coverage(state_root: &Path, settings: &SettingsEngine, now: f64) -> Result<Value, Refusal> {
    let mut sorted = population(state_root, now)?;
    sorted.sort_by(|a, b| a.entry_type.cmp(&b.entry_type).then(typed_id(a).cmp(&typed_id(b))));
    let mut rows = Vec::with_capacity(sorted.len());
    let mut totals: BTreeMap<&str, i64> = [REACHABLE_PINNED, REACHABLE_JIT]
        .iter()
        .chain(UNREACHABLE.iter())
        .map(|k| (*k, 0))
        .collect();
    for e in &sorted {
        let (klass, why) = entry_class(e, now);
        *totals.get_mut(klass).unwrap() += 1;
        rows.push(json!({
            "id": typed_id(e), "type": e.entry_type, "status": e.status, "load_class": e.load_class,
            "project": e.project_owner(), "rule": store_resolve::JIT_TYPES.contains(&e.entry_type.as_str()),
            "class": klass, "why": why,
        }));
    }
    let total = rows.len() as i64;
    let accounted: i64 = totals.values().sum();
    if accounted != total {
        return Err(Refusal::new(format!("coverage accounts for {accounted} of {total} entries: a reach class is missing, so a rule is unreported")));
    }
    let rules = rows.iter().filter(|r| vbool(r, "rule")).count();
    Ok(json!({
        "entries": total, "rules": rules, "non_rules": total - rules as i64, "seats_known": false, "seats": {},
        "reachable": totals[REACHABLE_PINNED] + totals[REACHABLE_JIT],
        "unreachable": UNREACHABLE.iter().map(|k| totals[k]).sum::<i64>(),
        "totals": totals.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<_, _>>(),
        "rows": rows,
        "door_silent": door_silent(&sorted, state_root, settings, now),
    }))
}

fn render_store(report: &Value) -> String {
    let mut out = vec![
        "fleet store coverage: does each STORE rule reach a seat? REACHABLE-PINNED = carried every turn; REACHABLE-JIT = carried when a turn's words hit it; UNREACHABLE-* = reaches no seat, each named below with why.".to_string(),
        "Seat roster UNKNOWN in this process (no register bound): each rule's reach CLASS is reported, but no rule is called UNREACHABLE-NO-SEAT on an unread roster.".to_string(),
        String::new(),
    ];
    let totals = report.get("totals").and_then(Value::as_object);
    let g = |k: &str| totals.and_then(|t| t.get(k)).and_then(Value::as_i64).unwrap_or(0);
    out.push(format!(
        "TOTAL {} store entries ({} rules, {} non-rule entries): REACHABLE {} (pinned {}, jit {}), UNREACHABLE {}.",
        vi64(report, "entries"), vi64(report, "rules"), vi64(report, "non_rules"),
        vi64(report, "reachable"), g(REACHABLE_PINNED), g(REACHABLE_JIT), vi64(report, "unreachable"),
    ));
    for klass in UNREACHABLE {
        let n = g(klass);
        if n > 0 {
            out.push(format!("  {klass} {n}"));
        }
    }
    let unreached: Vec<&Value> = report
        .get("rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| vbool(r, "rule") && UNREACHABLE.contains(&vstr(r, "class")))
        .collect();
    if unreached.is_empty() {
        out.push("Every store RULE reaches a seat.".to_string());
    } else {
        out.push(String::new());
        out.push(format!("UNREACHABLE rules, by name ({}) — each reaches no seat:", unreached.len()));
        for r in unreached {
            out.push(format!("  {:<28} {} [scope {}] — {}", vstr(r, "class"), vstr(r, "id"), vstr(r, "project"), vstr(r, "why")));
        }
    }
    out.push(String::new());
    out.extend(render_silent(&report["door_silent"], true));
    out.join("\n")
}

/// `commands.py` coverage arm -> (stdout, stderr, rc).
pub fn cmd_coverage(
    state_root: &Path,
    settings: &SettingsEngine,
    registry: &RegistryLens,
    ns: &ParsedArgs,
    project: Option<&str>,
    cwd: &str,
    now: f64,
) -> (String, String, u8) {
    let as_json = ns.has("--json");
    let result = if ns.has("--store") {
        store_coverage(state_root, settings, now).map(|report| {
            if as_json {
                fleetd_infra::pyjson::dumps_value(&report, Some(1), false)
            } else {
                render_store(&report)
            }
        })
    } else {
        coverage(state_root, settings, registry, &ns.pos, project, cwd, now)
            .and_then(|report| Ok((report, door_silent(&population(state_root, now)?, state_root, settings, now))))
            .map(|(report, silent)| {
            if as_json {
                let value = json!({
                    "hit_score": report.hit_score,
                    "clip_chars": report.clip_chars,
                    "files": report.files.iter().map(|f| json!({
                        "path": f.path,
                        "project": f.project,
                        "clauses": f.clauses,
                    })).collect::<Vec<_>>(),
                    "totals": report.totals.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<Map<_,_>>(),
                    "absent": report.absent,
                    "door_silent": silent,
                    "proxy": "an entry that fires shares vocabulary with the clause; it is not proof it states the same rule",
                });
                fleetd_infra::pyjson::dumps_value(&value, Some(1), false)
            } else {
                format!("{}\n{}", render(&report), render_silent(&silent, false).join("\n"))
            }
        })
    };
    match result {
        Ok(out) => (format!("{out}\n"), String::new(), 0),
        Err(r) => (
            String::new(),
            format!("fleet store coverage: refused: {}\n", r.0),
            2,
        ),
    }
}
