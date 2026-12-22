
use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::regex::{python as py_regex, Regex};
use fleetd_infra::time::{parse_date, UtcTimestamp, Zone};
use fleetd_store::settings::products_write::{SetOpts, WriteResult};
use fleetd_store::settings::{catalog::Catalog, products::{self, Product}, timed, val as sval};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SHIPPED_BRACKETS: &str = include_str!("tuning_brackets.json");
const NO_READING_RC: i32 = 3;
const STRICT: &str = "strict";
const LOOSE: &str = "loose";
const DEFAULT_OVERLAY: &str = "tuning-brackets.json";
const DEFAULT_INCIDENT_FILE: &str = "{global}/incident-status.json";
const DEFAULT_MAX_AGE_S: f64 = 3600.0;
const DEFAULT_WINDOW_S: f64 = 21600.0;
const DEFAULT_OVER: i64 = 5;
const DEFAULT_RETAIN_DAYS: i64 = 29;
const DEFAULT_STEP_DWELL_S: f64 = 3600.0;
/// D6: how long an open `readback before` trial holds the one-dial gate. Only scripts/land dial_trials closes a
/// trial (after N green train gates, or a fab dial's read_back_s), so a driver that stops reading back
/// (land.queue.read_back_gates 0, a lost dials.json) would otherwise freeze every step forever.
const DEFAULT_OPEN_TRIAL_MAX_S: f64 = 86400.0;
const DEFAULT_CAP_BIND_MIN: i64 = 2;
const DEFAULT_CAP_BIND_WINDOW: usize = 3;
const DEFAULT_LAND_RUNS: &str = "~/.local/state/current-land/land_runs.jsonl";
/// The `who` the step arm's ledger rows carry; the dwell clock reads only its own writes back.
const STEP_WHO: &str = "fleet-tuning";

pub const USAGE: &str = concat!(
    "usage: fleet tuning [--json] [--dry]\n",
    "  each bracketed knob (fleetd/defaults/tuning-brackets.json plus the tuning.overlay_file overlay): its live value,\n",
    "  its strict and loose edges (PROVEN or UNPROVEN), the sensors that fire, and the next value a move would try.\n",
    "  A sensor firing on a knob whose key tuning.apply_keys lists takes ONE bracket step through the settings door,\n",
    "  at most once per key per tuning.step_dwell_s; every other knob stays a read. --dry reports the step, writes nothing.\n",
    "  --install-timer is refused by name (the door renders the unit).",
);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Num {
    Int(i64),
    Float(f64),
}

impl Num {
    fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }

    fn is_int(self) -> bool {
        matches!(self, Num::Int(_))
    }

    fn to_py(self) -> PyJson {
        match self {
            Num::Int(i) => PyJson::Int(i.to_string()),
            Num::Float(f) => PyJson::Float(f),
        }
    }

    fn display(self) -> String {
        match self {
            Num::Int(i) => i.to_string(),
            Num::Float(f) => pyjson::dumps(&PyJson::Float(f)),
        }
    }
}

#[derive(Clone, Debug)]
struct EvidenceRow {
    value: Num,
    at: Option<String>,
    evidence: String,
    superseded: bool,
}

#[derive(Clone)]
enum SensorSpec {
    Incident {
        id: String,
        detail_re: Option<(String, Regex)>,
        bind_re: Option<(String, Regex)>,
    },
    Ledger {
        source: String,
        window_s: Option<f64>,
        over: Option<i64>,
        match_pats: Vec<(String, Regex)>,
    },
}

#[derive(Clone)]
struct KnobEntry {
    key: String,
    word: Option<String>,
    product: String,
    looser_higher: bool,
    tunable: bool,
    min: Option<f64>,
    max: Option<f64>,
    too_strict: Vec<EvidenceRow>,
    too_loose: Vec<EvidenceRow>,
    strict_sensors: Vec<SensorSpec>,
    loose_sensors: Vec<SensorSpec>,
}

struct Finding {
    kind: &'static str,
    side: Option<&'static str>,
    next: Option<Num>,
    sig: String,
}

struct SettingsCfg {
    enabled: bool,
    overlay_file: String,
    incident_state_file: String,
    sensor_max_age_s: f64,
    sensor_window_s: f64,
    sensor_over: i64,
    retain_days: i64,
    apply_keys: Vec<String>,
    step_dwell_s: f64,
    /// `tuning.open_trial_max_s`: an open readback trial older than this no longer holds the one-dial gate.
    open_trial_max_s: f64,
    cap_keys: Vec<String>,
    cap_bind_min: i64,
    cap_bind_window: usize,
    /// `release.follow.land_runs`: the land driver's outcome ledger the cap gate reads.
    land_runs: String,
}

pub fn tick_main(
    args: &[String],
    fab_home: Option<PathBuf>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if args.first().map(String::as_str) != Some("run") {
        let _ = writeln!(err, "{USAGE}");
        return 2;
    }
    let mut words: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let mut state_root: Option<String> = None;
    if let Some(at) = words.iter().position(|w| *w == "--state-root") {
        state_root = words.get(at + 1).map(|v| (*v).to_string());
        let end = (at + 2).min(words.len());
        words.drain(at..end);
    }
    let bad = words.iter().find(|w| !matches!(**w, "--json" | "--dry"));
    if bad.is_some() || state_root.as_deref().is_none_or(str::is_empty) {
        let token = bad.copied().unwrap_or("--state-root");
        let _ = writeln!(err, "tuning: {token}\n{USAGE}");
        return 2;
    }
    let as_json = words.contains(&"--json");
    let dry = words.contains(&"--dry");
    let root = abs_path(Path::new(state_root.as_deref().unwrap_or("")));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let fleet_prod = Product::fleet(&root, fab_home.as_deref(), Catalog::shipped_fleet_arc());
    let fab_prod = fab_home.as_deref().map(|fh| Product::fab(fh, Some(&root), Catalog::shipped_fab()));
    let cfg = load_settings(&fleet_prod);
    if !cfg.enabled {
        let _ = writeln!(out, "fleet tuning: off (tuning.enabled=false): nothing read");
        return 0;
    }

    let overlay_path = expand_overlay(&cfg.overlay_file, &root);
    let (knobs, problems) = load_catalog(SHIPPED_BRACKETS, Some(&overlay_path));

    let products = Products {
        fleet: Some(&fleet_prod),
        fab: fab_prod.as_ref(),
    };
    let report = run_pass(
        now,
        &knobs,
        problems,
        &products,
        &root,
        &cfg,
        dry,
    );
    if as_json {
        let _ = writeln!(out, "{}", pyjson::dumps_spaced(&sort_py(&report.doc)));
    } else {
        for line in &report.lines {
            let _ = writeln!(out, "{line}");
        }
    }
    for problem in &report.problems {
        let _ = writeln!(err, "tuning: {problem}");
    }
    if report.problems.is_empty() { 0 } else { NO_READING_RC }
}

struct Products<'a> {
    fleet: Option<&'a Product>,
    fab: Option<&'a Product>,
}

impl<'a> Products<'a> {
    fn get(&self, name: &str) -> Option<&'a Product> {
        match name {
            "fleet" => self.fleet,
            "fab" => self.fab,
            _ => None,
        }
    }
}

struct PassReport {
    doc: PyJson,
    lines: Vec<String>,
    problems: Vec<String>,
}

fn load_settings(fleet: &Product) -> SettingsCfg {
    let get = |k: &str| fleet.lookup(k, None).map(|(v, _)| v);
    let str_k = |k: &str, def: &str| {
        get(k)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| def.to_string())
    };
    let num_k = |k: &str, def: f64| get(k).and_then(|v| py_to_num(&v)).map_or(def, Num::as_f64);
    let retain = num_k("friction.retain_days", DEFAULT_RETAIN_DAYS as f64) as i64;
    let apply_keys = get("tuning.apply_keys")
        .and_then(|v| sval::as_list(&v).map(|xs| {
            xs.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
        }))
        .unwrap_or_default();
    let cap_keys = get("tuning.cap_keys")
        .and_then(|v| sval::as_list(&v).map(|xs| {
            xs.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
        }))
        .unwrap_or_default();
    SettingsCfg {
        enabled: get("tuning.enabled").and_then(|v| sval::as_bool(&v)).unwrap_or(true),
        overlay_file: str_k("tuning.overlay_file", DEFAULT_OVERLAY),
        incident_state_file: str_k("tuning.incident_state_file", DEFAULT_INCIDENT_FILE),
        sensor_max_age_s: num_k("tuning.sensor_max_age_s", DEFAULT_MAX_AGE_S),
        sensor_window_s: num_k("tuning.sensor_window_s", DEFAULT_WINDOW_S),
        sensor_over: num_k("tuning.sensor_over", DEFAULT_OVER as f64) as i64,
        retain_days: if retain > 0 { retain } else { DEFAULT_RETAIN_DAYS },
        apply_keys,
        step_dwell_s: num_k("tuning.step_dwell_s", DEFAULT_STEP_DWELL_S),
        open_trial_max_s: num_k("tuning.open_trial_max_s", DEFAULT_OPEN_TRIAL_MAX_S),
        cap_keys,
        cap_bind_min: num_k("tuning.cap_bind_min", DEFAULT_CAP_BIND_MIN as f64) as i64,
        cap_bind_window: num_k("tuning.cap_bind_window", DEFAULT_CAP_BIND_WINDOW as f64) as usize,
        land_runs: str_k("release.follow.land_runs", DEFAULT_LAND_RUNS),
    }
}

fn abs_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

fn expand_path(raw: &str, global_dir: &Path) -> PathBuf {
    let text = raw.replace("{global}", &global_dir.to_string_lossy());
    if let Some(rest) = text.strip_prefix('~') {
        if rest.is_empty() || rest.starts_with('/') {
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                return PathBuf::from(format!("{}{rest}", home.to_string_lossy()));
            }
        }
    }
    PathBuf::from(text)
}

fn expand_overlay(raw: &str, global_dir: &Path) -> PathBuf {
    let p = expand_path(raw, global_dir);
    if p.is_absolute() { p } else { global_dir.join(p) }
}

fn py_to_num(v: &PyJson) -> Option<Num> {
    match v {
        PyJson::Int(s) => s.parse::<i64>().ok().map(Num::Int),
        PyJson::Float(f) if f.is_finite() => Some(Num::Float(*f)),
        _ => None,
    }
}

fn py_round_i64(x: f64) -> i64 {
    let f = x.floor();
    let diff = x - f;
    if (diff - 0.5).abs() < 1e-12 {
        let fi = f as i64;
        if fi % 2 == 0 { fi } else { fi + 1 }
    } else {
        x.round() as i64
    }
}

fn round_like(val: f64, like: Num) -> Num {
    if like.is_int() {
        Num::Int(py_round_i64(val))
    } else {
        Num::Float((val * 1000.0).round() / 1000.0)
    }
}

fn format_py_g(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let abs = v.abs();
    if (1e-4..1e6).contains(&abs) {
        let s = format!("{v:.6}");
        return s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    format!("{v:e}")
}

fn valid_knob_id(knob: &str) -> bool {
    let (base, word) = match knob.split_once('[') {
        Some((b, rest)) => match rest.strip_suffix(']') {
            Some(w) if !w.is_empty() => (b, Some(w)),
            _ => return false,
        },
        None => (knob, None),
    };
    let b = base.as_bytes();
    if b.is_empty() || !b[0].is_ascii_lowercase() {
        return false;
    }
    if !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(*c, b'_' | b'.')) {
        return false;
    }
    if let Some(w) = word {
        let wb = w.as_bytes();
        if !(wb[0].is_ascii_lowercase() || wb[0].is_ascii_digit()) {
            return false;
        }
        if !wb.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(*c, b'_' | b'.' | b'-')) {
            return false;
        }
    }
    true
}

fn valid_seat_id(seat: &str) -> bool {
    let b = seat.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn parse_evidence(v: Option<&PyJson>) -> Result<Vec<EvidenceRow>, String> {
    let Some(v) = v else { return Ok(Vec::new()) };
    let PyJson::Array(rows) = v else {
        return Err("an evidence side is not a list".into());
    };
    let mut out = Vec::with_capacity(rows.len());
    let bad = || "an evidence row lacks a numeric value or its evidence".to_string();
    for row in rows {
        if !matches!(row, PyJson::Object(_)) {
            return Err(bad());
        }
        let value = row.get("value").and_then(py_to_num).ok_or_else(bad)?;
        let evidence = row.get("evidence").and_then(PyJson::as_str).ok_or_else(bad)?;
        let at = row.get("at").and_then(PyJson::as_str).map(str::to_string);
        let superseded = match row.get("superseded") {
            None | Some(PyJson::Null) | Some(PyJson::Bool(false)) => false,
            Some(PyJson::Str(s)) => !s.is_empty(),
            _ => true,
        };
        out.push(EvidenceRow {
            value,
            at,
            evidence: evidence.to_string(),
            superseded,
        });
    }
    Ok(out)
}

fn compile_regex(v: &PyJson) -> Result<(String, Regex), String> {
    let Some(p) = v.as_str() else {
        return Err(format!("the pattern {} does not compile (expected string)", pyjson::dumps(v)));
    };
    let re = py_regex(p).map_err(|e| format!("the pattern {p:?} does not compile ({e})"))?;
    Ok((p.to_string(), re))
}

fn compile_opt_regex(v: Option<&PyJson>) -> Result<Option<(String, Regex)>, String> {
    match v {
        None | Some(PyJson::Null) => Ok(None),
        Some(other) => compile_regex(other).map(Some),
    }
}

fn parse_sensors(knob: &str, side: &str, v: Option<&PyJson>) -> Result<Vec<SensorSpec>, String> {
    let Some(v) = v.filter(|x| !matches!(x, PyJson::Null)) else {
        return Ok(Vec::new());
    };
    let PyJson::Array(items) = v else {
        return Err(format!("{knob} sensors.{side} is not a list"));
    };
    let err = |msg: &str| format!("{knob} sensors.{side}: {msg}");
    let mut out = Vec::with_capacity(items.len());
    for spec in items {
        if !matches!(spec, PyJson::Object(_)) {
            return Err(err("a sensor is not an object"));
        }
        match spec.get("kind").and_then(PyJson::as_str) {
            Some("incident") => {
                let id = spec
                    .get("id")
                    .and_then(PyJson::as_str)
                    .ok_or_else(|| err("an incident sensor names no id"))?;
                let detail_re = compile_opt_regex(spec.get("detail_re")).map_err(|e| err(&e))?;
                let bind_re = compile_opt_regex(spec.get("bind_re")).map_err(|e| err(&e))?;
                out.push(SensorSpec::Incident {
                    id: id.to_string(),
                    detail_re,
                    bind_re,
                });
            }
            Some("ledger") => {
                if spec.get("source").and_then(PyJson::as_str) != Some("friction") {
                    return Err(err("a ledger sensor's source is not friction"));
                }
                let raw_match = match spec.get("match") {
                    Some(PyJson::Object(m)) if !m.is_empty() => m,
                    _ => return Err(err("a ledger sensor names no match")),
                };
                let mut pairs: Vec<(String, Regex)> = Vec::with_capacity(raw_match.len());
                for (field, pat_val) in raw_match {
                    let (_, re) = compile_regex(pat_val).map_err(|e| err(&e))?;
                    pairs.push((field.clone(), re));
                }
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                let opt_nz = |k: &str| spec.get(k).and_then(py_to_num).map(Num::as_f64).filter(|v| *v != 0.0);
                out.push(SensorSpec::Ledger {
                    source: "friction".into(),
                    window_s: opt_nz("window_s"),
                    over: opt_nz("over").map(|o| o as i64).filter(|o| *o != 0),
                    match_pats: pairs,
                });
            }
            _ => return Err(err("a sensor's kind is none of incident, ledger")),
        }
    }
    Ok(out)
}

fn parse_entry(knob: &str, entry: &PyJson) -> Result<KnobEntry, String> {
    if !valid_knob_id(knob) {
        return Err(format!("{knob:?} is no knob id (<settings key>[<word>])"));
    }
    if !matches!(entry, PyJson::Object(_)) {
        return Err(format!("{knob} is not an object"));
    }
    let Some(key) = entry.get("key").and_then(PyJson::as_str) else {
        return Err(format!("{knob} names no settings key"));
    };
    let product = match entry.get("product").and_then(PyJson::as_str) {
        Some(p @ ("fleet" | "fab")) => p.to_string(),
        _ => return Err(format!("{knob}: product is none of fleet, fab")),
    };
    let looser_higher = match entry.get("looser").and_then(PyJson::as_str) {
        Some("higher") => true,
        Some("lower") => false,
        _ => return Err(format!("{knob}: looser is neither higher nor lower")),
    };
    let tunable = match entry.get("tunable") {
        None => true,
        Some(PyJson::Bool(b)) => *b,
        _ => return Err(format!("{knob}: tunable is not a bool")),
    };
    match entry.get("owner_seat") {
        None | Some(PyJson::Null) => {}
        Some(PyJson::Str(s)) if valid_seat_id(s) => {}
        _ => return Err(format!("{knob}: owner_seat is not a seat id")),
    }
    let too_strict = parse_evidence(entry.get("too_strict"))
        .map_err(|e| format!("{knob} too_strict: {e}"))?;
    let too_loose = parse_evidence(entry.get("too_loose"))
        .map_err(|e| format!("{knob} too_loose: {e}"))?;
    let sensors = match entry.get("sensors") {
        None | Some(PyJson::Null) => None,
        Some(s @ PyJson::Object(_)) => Some(s),
        Some(_) => return Err(format!("{knob}: sensors is not an object")),
    };
    let strict_sensors = parse_sensors(knob, STRICT, sensors.and_then(|s| s.get(STRICT)))?;
    let loose_sensors = parse_sensors(knob, LOOSE, sensors.and_then(|s| s.get(LOOSE)))?;
    Ok(KnobEntry {
        key: key.to_string(),
        word: entry.get("word").and_then(PyJson::as_str).map(str::to_string),
        product,
        looser_higher,
        tunable,
        min: entry.get("min").and_then(py_to_num).map(Num::as_f64),
        max: entry.get("max").and_then(py_to_num).map(Num::as_f64),
        too_strict,
        too_loose,
        strict_sensors,
        loose_sensors,
    })
}

fn load_catalog(shipped_json: &str, overlay: Option<&Path>) -> (BTreeMap<String, KnobEntry>, Vec<String>) {
    let mut problems = Vec::new();
    let mut raw: BTreeMap<String, PyJson> = BTreeMap::new();
    if let Some(doc) = pyjson::loads(shipped_json) {
        if let Some(PyJson::Object(pairs)) = doc.get("knobs") {
            for (k, v) in pairs {
                raw.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(path) = overlay {
        let read_overlay = || -> Result<Option<Vec<(String, PyJson)>>, String> {
            let bytes = match read_regular(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
                Ok(b) => b,
            };
            let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
            let doc = pyjson::loads(text).ok_or_else(|| "invalid JSON".to_string())?;
            match doc.get("knobs") {
                Some(PyJson::Object(pairs)) => Ok(Some(pairs.clone())),
                _ => Err("no knobs object".to_string()),
            }
        };
        match read_overlay() {
            Ok(Some(extra)) => {
                for (k, v) in extra {
                    if matches!(v, PyJson::Null) {
                        raw.remove(&k);
                    } else {
                        raw.insert(k, v);
                    }
                }
            }
            Err(why) => problems.push(format!(
                "the overlay {} did not read ({why}); the shipped brackets stand",
                path.display()
            )),
            Ok(None) => {}
        }
    }
    let mut good = BTreeMap::new();
    for (knob, entry) in raw {
        match parse_entry(&knob, &entry) {
            Ok(parsed) => {
                good.insert(knob, parsed);
            }
            Err(why) => problems.push(format!("{why}; not judged")),
        }
    }
    (good, problems)
}

impl KnobEntry {
    fn loose_axis(&self, v: f64) -> f64 {
        if self.looser_higher { v } else { -v }
    }

    fn pick_edge(&self, rows: &[EvidenceRow], pick_max: bool) -> (Option<EvidenceRow>, usize) {
        let mut live: Vec<EvidenceRow> = rows.iter().filter(|r| !r.superseded).cloned().collect();
        let superseded = rows.len() - live.len();
        live.sort_by(|a, b| b.at.as_deref().unwrap_or("").cmp(a.at.as_deref().unwrap_or("")));
        let edge = live.into_iter().reduce(|best, cand| {
            let (cv, bv) = (self.loose_axis(cand.value.as_f64()), self.loose_axis(best.value.as_f64()));
            let better = if pick_max { cv > bv } else { cv < bv };
            if better { cand } else { best }
        });
        (edge, superseded)
    }

    fn edges(&self) -> (Option<EvidenceRow>, Option<EvidenceRow>, usize) {
        let (strict, s_sup) = self.pick_edge(&self.too_strict, true);
        let (loose, l_sup) = self.pick_edge(&self.too_loose, false);
        (strict, loose, s_sup + l_sup)
    }

    fn on_edge(&self, value: f64, edge: Option<&EvidenceRow>, is_strict: bool) -> bool {
        let Some(e) = edge else { return false };
        if is_strict {
            self.loose_axis(value) <= self.loose_axis(e.value.as_f64())
        } else {
            self.loose_axis(value) >= self.loose_axis(e.value.as_f64())
        }
    }

    fn next_value(&self, frm: Num, toward_loose: bool, schema_min: Option<f64>, schema_max: Option<f64>) -> Option<Num> {
        let (strict, loose, _) = self.edges();
        let edge = if toward_loose { loose } else { strict };
        if let Some(e) = edge {
            let mid = round_like((frm.as_f64() + e.value.as_f64()) / 2.0, frm);
            return if mid.as_f64() == frm.as_f64() || mid.as_f64() == e.value.as_f64() {
                None
            } else {
                Some(mid)
            };
        }
        let go_up = toward_loose == self.looser_higher;
        let f = frm.as_f64();
        let step = if go_up {
            if f > 0.0 { f * 2.0 } else { f + 1.0 }
        } else if f > 0.0 {
            f / 2.0
        } else {
            f - 1.0
        };
        let mut rounded = round_like(step, frm).as_f64();
        if let Some(lo) = self.min.or(schema_min) {
            rounded = rounded.max(lo);
        }
        if let Some(hi) = self.max.or(schema_max) {
            rounded = rounded.min(hi);
        }
        let nxt = if frm.is_int() {
            Num::Int(rounded as i64)
        } else {
            Num::Float(rounded)
        };
        (nxt.as_f64() != frm.as_f64()).then_some(nxt)
    }
}

fn judge_knob(
    entry: &KnobEntry,
    val: Num,
    strict_fired: bool,
    loose_fired: bool,
    schema_min: Option<f64>,
    schema_max: Option<f64>,
) -> Option<Finding> {
    let mk = |kind: &'static str, side: Option<&'static str>, next: Option<Num>, sig: String| {
        Some(Finding { kind, side, next, sig })
    };
    let (strict_edge, loose_edge, _) = entry.edges();
    if let (Some(s), Some(l)) = (strict_edge.as_ref(), loose_edge.as_ref()) {
        if entry.loose_axis(s.value.as_f64()) >= entry.loose_axis(l.value.as_f64()) {
            return mk("inverted", None, None, format!("inverted:{}:{}", s.value.display(), l.value.display()));
        }
    }
    for (edge, is_strict, side) in [(strict_edge.as_ref(), true, STRICT), (loose_edge.as_ref(), false, LOOSE)] {
        if entry.on_edge(val.as_f64(), edge, is_strict) {
            let e = edge?;
            return mk(
                "outside",
                Some(side),
                entry.next_value(e.value, is_strict, schema_min, schema_max),
                format!("outside:{side}:{}", val.display()),
            );
        }
    }
    if strict_fired && loose_fired {
        return mk("conflict", Some("both"), None, format!("conflict:{}", val.display()));
    }
    for (fired, is_strict, side) in [(strict_fired, true, STRICT), (loose_fired, false, LOOSE)] {
        if fired {
            return mk(
                "sensor",
                Some(side),
                entry.next_value(val, is_strict, schema_min, schema_max),
                format!("sensor:{side}:{}", val.display()),
            );
        }
    }
    None
}

// ------------------------------------------------------------------ capwords (subagent_cap.by_family)

struct CapRec {
    cap: Option<i64>,
    state: &'static str,
}

fn owner_zone(prod: &Product) -> Zone {
    let name = prod
        .lookup("clock.zone", None)
        .and_then(|(v, _)| v.as_str().map(str::to_string));
    match name.as_deref() {
        Some(n) if !n.is_empty() => Zone::load(Path::new("/usr/share/zoneinfo"), n).unwrap_or_else(|_| Zone::utc()),
        _ => Zone::utc(),
    }
}

fn capword_premise_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn read_cap_word(value: &str, now: f64, zone: &Zone) -> CapRec {
    let first = value.split(':').next().unwrap_or("");
    let digits = first.strip_prefix('-').unwrap_or(first);
    let n_digits = digits.bytes().take_while(u8::is_ascii_digit).count();
    let head = (n_digits > 0).then(|| &first[..first.len() - digits.len() + n_digits]);
    let cap = head.and_then(|h| h.parse::<i64>().ok());
    let mut malformed = head != Some(first) || cap.is_none();
    let mut expires_at: Option<f64> = None;
    let mut seen: Vec<&str> = Vec::new();
    for clause in value.split(':').skip(1) {
        let Some((raw_k, val)) = clause.split_once('=') else {
            malformed = true;
            continue;
        };
        let key = if raw_k == "until" { "valid_until" } else { raw_k };
        if seen.contains(&key) {
            malformed = true;
            continue;
        }
        seen.push(key);
        match key {
            "premise" => {
                if !capword_premise_ok(val) {
                    malformed = true;
                }
            }
            "valid_until" => match parse_date(val).and_then(|(y, m, d)| zone.day_end(y, m, d)) {
                Some(end) => expires_at = Some(end as f64),
                None => malformed = true,
            },
            _ => malformed = true,
        }
    }
    let state = if !malformed && expires_at.is_some_and(|e| now >= e) {
        "expired"
    } else if malformed {
        "malformed"
    } else {
        "active"
    };
    CapRec { cap, state }
}

fn lookup_word(raw: &PyJson, word: &str, now: f64, zone: &Zone) -> Option<CapRec> {
    let PyJson::Array(items) = raw else { return None };
    for item in items {
        let text = match item {
            PyJson::Str(s) => s.as_str(),
            _ => continue,
        };
        if let Some((head, val)) = text.split_once('=') {
            if head == word {
                return Some(read_cap_word(val, now, zone));
            }
        }
    }
    None
}

// ------------------------------------------------------------------ timestamps, incidents, friction

/// `tuning._ts` (`pk.strict_ts_epoch`): numeric epoch or exact `YYYY-MM-DDTHH:MM:SSZ`.
fn parse_ts(v: Option<&PyJson>) -> Option<f64> {
    let v = v?;
    if let Some(n) = py_to_num(v) {
        return Some(n.as_f64());
    }
    fleetd_infra::time::strict_ts_epoch(v.as_str()?)
}

fn utc_day_str(epoch: i64) -> String {
    UtcTimestamp::from_unix_parts(epoch, 0)
        .map(UtcTimestamp::format_utc_date)
        .unwrap_or_else(|| "1970-01-01".into())
}

fn day_epoch(epoch: i64) -> i64 {
    epoch.div_euclid(86_400) * 86_400
}

fn read_incident_state_result(
    path: &Path,
    want: &BTreeSet<String>,
    max_age_s: f64,
    now: f64,
) -> Result<BTreeMap<String, (Option<String>, String)>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = open_no_follow(path, &mut opts, true).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let mtime = meta
        .modified()
        .map_err(|e| e.to_string())?
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs_f64();
    if now - mtime > max_age_s {
        return Err("stale mtime".into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| e.to_string())?;
    let doc = pyjson::loads(&text).ok_or_else(|| "invalid JSON".to_string())?;
    if !matches!(doc, PyJson::Object(_)) {
        return Err("not an object".into());
    }
    let at = parse_ts(doc.get("at"))
        .or_else(|| parse_ts(doc.get("updated_at")))
        .ok_or_else(|| "missing at or updated_at".to_string())?;
    if now - at > max_age_s {
        return Err("stale at".into());
    }
    let mut out = BTreeMap::new();
    if let Some(incidents @ PyJson::Object(_)) = doc.get("incidents") {
        for id in want {
            if let Some(row @ PyJson::Object(_)) = incidents.get(id) {
                out.insert(id.clone(), incident_row_fields(row));
            }
        }
    } else if let Some(PyJson::Array(rows)) = doc.get("rows") {
        // Resident shape: {"rows": [{"id": ..., "status": ..., "detail": ...}, ...]}
        for id in want {
            if let Some(row) = rows
                .iter()
                .find(|row| row.get("id").and_then(PyJson::as_str) == Some(id.as_str()))
            {
                out.insert(id.clone(), incident_row_fields(row));
            }
        }
    }
    Ok(out)
}

fn incident_row_fields(row: &PyJson) -> (Option<String>, String) {
    let status = row.get("status").and_then(PyJson::as_str).map(str::to_string);
    let detail = row.get("detail").and_then(PyJson::as_str).unwrap_or("").to_string();
    (status, detail)
}

fn friction_generations(global_dir: &Path, since: f64, now: f64, retain_days: i64) -> Vec<PathBuf> {
    let base = global_dir.join(".state").join("friction.jsonl");
    let base_str = base.to_string_lossy().into_owned();
    let today = day_epoch(now.floor() as i64);
    let oldest = today - retain_days * 86_400;
    let wanted = day_epoch(since.floor() as i64);
    let start = wanted.max(oldest);
    let mut out = Vec::new();
    let legacy = PathBuf::from(format!("{base_str}.1"));
    if let Ok(meta) = std::fs::metadata(&legacy) {
        if let Ok(mt) = meta.modified().and_then(|t| t.duration_since(UNIX_EPOCH).map_err(|_| io::Error::other("time"))) {
            if utc_day_str(mt.as_secs() as i64) >= utc_day_str(start) {
                out.push(legacy);
            }
        }
    }
    let start_gen = PathBuf::from(format!("{base_str}.{}", utc_day_str(start)));
    if !start_gen.exists() {
        let mut back = start - 86_400;
        while back >= oldest {
            let cand = PathBuf::from(format!("{base_str}.{}", utc_day_str(back)));
            if cand.exists() {
                out.push(cand);
                break;
            }
            back -= 86_400;
        }
    }
    let mut at = start;
    while at <= today {
        let cand = PathBuf::from(format!("{base_str}.{}", utc_day_str(at)));
        if cand.exists() {
            out.push(cand);
        }
        at += 86_400;
    }
    out.push(base);
    out
}

fn row_field_str(row: &PyJson, field: &str) -> String {
    let mut cur = row;
    for part in field.split('.') {
        let Some(next) = cur.get(part) else {
            return String::new();
        };
        cur = next;
    }
    match cur {
        PyJson::Null | PyJson::Bool(false) => String::new(),
        PyJson::Bool(true) => "True".into(),
        PyJson::Int(s) if s == "0" => String::new(),
        PyJson::Int(s) => s.clone(),
        PyJson::Float(f) if *f == 0.0 => String::new(),
        PyJson::Float(f) => pyjson::dumps(&PyJson::Float(*f)),
        PyJson::Str(s) => s.clone(),
        PyJson::Array(items) if items.is_empty() => String::new(),
        PyJson::Object(items) if items.is_empty() => String::new(),
        other => pyjson::dumps_spaced(other),
    }
}

struct LedgerScan<'a> {
    window_s: f64,
    pats: &'a [(String, Regex)],
    count: i64,
}

fn scan_friction(
    global_dir: &Path,
    default_window_s: f64,
    now: f64,
    retain_days: i64,
    sensors: &mut [LedgerScan<'_>],
) -> Result<(), String> {
    if sensors.is_empty() {
        return Ok(());
    }
    let since = now - default_window_s;
    let max_win = sensors.iter().map(|s| s.window_s).fold(default_window_s, f64::max);
    let cutoff_min = now - max_win;
    let mut line_buf = Vec::new();
    for path in friction_generations(global_dir, since, now, retain_days) {
        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = match open_no_follow(&path, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err("unreadable: OSError".into()),
        };
        let meta = match file.metadata() {
            Ok(m) if m.is_file() => m,
            _ => return Err("unreadable: OSError".into()),
        };
        let end = meta.len();
        let mut reader = BufReader::new(file);
        let mut pos = 0u64;
        while pos < end {
            line_buf.clear();
            let n = match reader.read_until(b'\n', &mut line_buf) {
                Ok(n) => n,
                Err(_) => return Err("unreadable: OSError".into()),
            };
            if n == 0 {
                break;
            }
            let remaining = (end - pos) as usize;
            if line_buf.len() > remaining {
                line_buf.truncate(remaining);
            }
            if !line_buf.ends_with(b"\n") {
                break;
            }
            pos += line_buf.len() as u64;
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            let Some(row @ PyJson::Object(_)) = pyjson::loads(text) else {
                continue;
            };
            let Some(ts) = parse_ts(row.get("ts")) else {
                continue;
            };
            if ts < cutoff_min {
                continue;
            }
            for sensor in sensors.iter_mut() {
                if ts < now - sensor.window_s {
                    continue;
                }
                if sensor.pats.iter().all(|(f, re)| re.is_match(&row_field_str(&row, f))) {
                    sensor.count += 1;
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ full pass & rendering

fn resolve_value(products: &Products<'_>, entry: &KnobEntry, now: f64) -> (Option<Num>, String) {
    let Some(prod) = products.get(&entry.product) else {
        return (None, format!("the {} settings product is not bound here", entry.product));
    };
    let Some((raw, mut source)) = prod.lookup(&entry.key, None) else {
        return (None, format!("{} ships no schema for {} here", entry.product, entry.key));
    };
    if let Some(word) = &entry.word {
        let zone = owner_zone(prod);
        let Some(rec) = lookup_word(&raw, word, now, &zone) else {
            return (None, format!("{} reads no number for its {word} word", entry.key));
        };
        if rec.state != "active" {
            source = format!("{source}, word {}", rec.state.to_ascii_uppercase());
        }
        return match rec.cap {
            Some(c) => (Some(Num::Int(c)), source),
            None => (None, format!("{} reads no number for its {word} word", entry.key)),
        };
    }
    match py_to_num(&raw) {
        Some(n) => (Some(n), source),
        None => (None, format!("{} reads no number", entry.key)),
    }
}

fn schema_bounds(products: &Products<'_>, entry: &KnobEntry) -> (Option<f64>, Option<f64>) {
    let Some(prod) = products.get(&entry.product) else {
        return (None, None);
    };
    let Some(schema) = prod.cat.entry(&entry.key) else {
        return (None, None);
    };
    (
        schema.get("min").and_then(py_to_num).map(Num::as_f64),
        schema.get("max").and_then(py_to_num).map(Num::as_f64),
    )
}

fn edge_py(edge: Option<&EvidenceRow>) -> PyJson {
    match edge {
        None => PyJson::obj([("proven", PyJson::Bool(false)), ("value", PyJson::Null)]),
        Some(e) => PyJson::obj([
            ("at", PyJson::opt(e.at.as_deref())),
            ("evidence", PyJson::str(&e.evidence)),
            ("proven", PyJson::Bool(true)),
            ("value", e.value.to_py()),
        ]),
    }
}

fn edge_text(edge: Option<&EvidenceRow>) -> String {
    match edge {
        None => "UNPROVEN".into(),
        Some(e) => format!("{} PROVEN", e.value.display()),
    }
}

fn fires_text(fires: Option<bool>) -> &'static str {
    match fires {
        None => "UNKNOWN",
        Some(true) => "fires",
        Some(false) => "quiet",
    }
}

fn sort_py(v: &PyJson) -> PyJson {
    match v {
        PyJson::Array(items) => PyJson::Array(items.iter().map(sort_py).collect()),
        PyJson::Object(pairs) => {
            let mut sorted: Vec<(String, PyJson)> =
                pairs.iter().map(|(k, val)| (k.clone(), sort_py(val))).collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            PyJson::Object(sorted)
        }
        other => other.clone(),
    }
}


fn step_value(n: Num) -> sval::Value {
    match n {
        Num::Int(i) => sval::Value::Int(i.to_string()),
        Num::Float(f) => sval::Value::Float(f),
    }
}

/// Step-gate state read from the product's settings ledger(s): per-key dwell, cross-key dwell
/// for `STEP_WHO` writes, and any dial with an open `op == "readback", phase == "before"` trial
/// awaiting credit.
struct StepLedgerState {
    key_last_step: Option<f64>,
    other_last_step: Option<(String, f64)>,
    /// The dial whose latest readback row is an open `before` younger than `tuning.open_trial_max_s`, and its age.
    open_readback: Option<(String, f64)>,
}

fn open_regular_opt(
    path: &Path,
    not_reg: &'static str,
    cant_open: &'static str,
) -> Result<Option<std::fs::File>, &'static str> {
    match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(file) if file.metadata().is_ok_and(|m| m.is_file()) => Ok(Some(file)),
        Ok(_) => Err(not_reg),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(cant_open),
    }
}

fn read_sibling_readbacks(path: &Path, readbacks: &mut Vec<(f64, String, String)>) -> Result<(), &'static str> {
    let Some(file) = open_regular_opt(
        path,
        "sibling settings ledger is not a regular file",
        "cannot open sibling settings ledger",
    )? else {
        return Ok(());
    };
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let line = line.map_err(|_| "cannot read sibling settings ledger")?;
        let t = line.trim();
        if t.is_empty() || !t.contains("readback") {
            continue;
        }
        let obj = sval::loads_strict(t).map_err(|_| "invalid sibling settings ledger row")?;
        let op = obj
            .get("op")
            .or_else(|| obj.get("action"))
            .and_then(sval::Value::as_str);
        if op != Some("readback") {
            continue;
        }
        let (Some(rkey), Some(phase)) = (
            obj.get("key").and_then(sval::Value::as_str),
            obj.get("phase").and_then(sval::Value::as_str),
        ) else {
            continue;
        };
        // An unreadable ts sorts first and reads as old: it can never hold the gate.
        let ts = parse_ts(obj.get("ts")).unwrap_or(f64::NEG_INFINITY);
        readbacks.push((ts, rkey.to_string(), phase.to_string()));
    }
    Ok(())
}

/// Scan the settings ledger(s) for dwell and in-flight readback state (one streaming pass over
/// `prod.changes_path()`, plus `readback` rows from `prod.other_changes_path()` when present).
fn scan_step_ledger(prod: &Product, key: &str, now: f64, open_max_s: f64) -> Result<StepLedgerState, &'static str> {
    let mut key_last_step: Option<f64> = None;
    let mut other_last_step: Option<(String, f64)> = None;
    let mut readbacks: Vec<(f64, String, String)> = Vec::new();
    if let Some(file) = open_regular_opt(
        &prod.changes_path(),
        "settings ledger is not a regular file",
        "cannot open settings ledger",
    )? {
        for line in fleetd_infra::lines::Lines::new(file, 0).text() {
            let line = line.map_err(|_| "cannot read settings ledger")?;
            let t = line.trim();
            if t.is_empty() || (!t.contains(key) && !t.contains(STEP_WHO) && !t.contains("readback")) {
                continue;
            }
            let obj = sval::loads_strict(t).map_err(|_| "invalid settings ledger row")?;
            let rkey = obj.get("key").and_then(sval::Value::as_str);
            let op = obj
                .get("op")
                .or_else(|| obj.get("action"))
                .and_then(sval::Value::as_str)
                .unwrap_or("set");
            if op == "readback" {
                if let (Some(rkey), Some(phase)) = (rkey, obj.get("phase").and_then(sval::Value::as_str)) {
                    let ts = parse_ts(obj.get("ts")).unwrap_or(f64::NEG_INFINITY);
                    readbacks.push((ts, rkey.to_string(), phase.to_string()));
                }
                continue;
            }
            let who = obj.get("who").or_else(|| obj.get("by")).and_then(sval::Value::as_str);
            if who != Some(STEP_WHO) || op != "set" {
                continue;
            }
            let ts = parse_ts(obj.get("ts")).ok_or("invalid tuning timestamp")?;
            if rkey == Some(key) {
                key_last_step = Some(key_last_step.map_or(ts, |n| n.max(ts)));
            } else if let Some(other) = rkey {
                let newer = other_last_step.as_ref().is_none_or(|(_, prev)| ts > *prev);
                if newer {
                    other_last_step = Some((other.to_string(), ts));
                }
            }
        }
    }
    if let Some(other_path) = prod.other_changes_path() {
        read_sibling_readbacks(&other_path, &mut readbacks)?;
    }
    readbacks.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut latest_phase: BTreeMap<String, (String, f64)> = BTreeMap::new();
    for (ts, rkey, phase) in readbacks {
        latest_phase.insert(rkey, (phase, ts));
    }
    let open_readback = latest_phase
        .into_iter()
        .find_map(|(k, (p, ts))| (p == "before" && now - ts < open_max_s).then_some((k, now - ts)));
    Ok(StepLedgerState {
        key_last_step,
        other_last_step,
        open_readback,
    })
}

/// First tunable bracketed knob that currently holds a live `--until` trial in its host override.
fn live_timed_knob(
    knobs: &BTreeMap<String, KnobEntry>,
    products: &Products<'_>,
    now: f64,
) -> Option<String> {
    let fleet_doc = products.fleet.and_then(|p| products::read_file(&p.own_path).0);
    let fab_doc = products.fab.and_then(|p| products::read_file(&p.own_path).0);
    for entry in knobs.values().filter(|e| e.tunable) {
        let doc = match entry.product.as_str() {
            "fleet" => fleet_doc.as_ref(),
            "fab" => fab_doc.as_ref(),
            _ => None,
        };
        if let Some(doc) = doc {
            if timed::live_restore(doc, &entry.key, now).is_some() {
                return Some(entry.key.clone());
            }
        }
    }
    None
}

/// What the step arm did (or would do under `--dry`) for one fired sensor finding.
struct StepOutcome {
    applied: bool,
    would_step: bool,
    line: String,
}

fn cap_binding(cfg: &SettingsCfg, global_dir: &Path) -> (usize, usize) {
    let path = expand_path(&cfg.land_runs, global_dir);
    let Ok(bytes) = read_regular(&path) else { return (0, 0) };
    let Ok(text) = std::str::from_utf8(&bytes) else { return (0, 0) };
    let mut seen = std::collections::BTreeSet::new();
    let mut ready: Vec<bool> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(row) = sval::loads_strict(line) else { continue };
        if row.get("outcome").and_then(sval::Value::as_str) != Some("pushed") {
            continue;
        }
        let Some(sha) = row
            .get("pushed")
            .and_then(|p| p.get("sha"))
            .and_then(sval::Value::as_str)
        else {
            continue;
        };
        if !seen.insert(sha.to_string()) {
            continue;
        }
        let bound = row
            .get("capped_ready")
            .and_then(sval::as_f64)
            .unwrap_or(0.0)
            >= 1.0;
        ready.push(bound);
    }
    let window = cfg.cap_bind_window.max(1);
    let last: Vec<bool> = ready.iter().rev().take(window).copied().collect();
    let binding = last.iter().filter(|b| **b).count();
    (last.len(), binding)
}

#[allow(clippy::too_many_arguments)] // the finding, the product, the settings and the clock each need their own
fn attempt_step(
    entry: &KnobEntry,
    val: Num,
    (finding, reading): (&Finding, &str),
    prod: Option<&Product>,
    cfg: &SettingsCfg,
    global_dir: &Path,
    in_flight_this_pass: Option<&str>,
    live_timed: Option<&str>,
    now: f64,
    dry: bool,
) -> StepOutcome {
    let refused = |line: String| StepOutcome { applied: false, would_step: false, line };
    if finding.kind != "sensor" {
        return refused(format!("step: none — a {} finding never writes", finding.kind));
    }
    let Some(nxt) = finding.next else {
        return refused("step: none — the bracket names no next value".into());
    };
    if !cfg.apply_keys.iter().any(|k| k == &entry.key) {
        return refused(format!("step: none — {} is not in tuning.apply_keys", entry.key));
    }
    if finding.side == Some(STRICT) && cfg.cap_keys.iter().any(|k| k == &entry.key) {
        let (trains, binding) = cap_binding(cfg, global_dir);
        if (binding as i64) < cfg.cap_bind_min {
            return refused(format!(
                "step: refused — {} cap not binding: capped_ready {binding} in last {trains} trains",
                entry.key
            ));
        }
    }
    let Some(prod) = prod else {
        return refused(format!("step: none — the {} settings product is not bound here", entry.product));
    };
    // A timer and a manual run can overlap. Bind the dwell read to the version
    // the settings door checks under its writer lock.
    let version = match prod.version() {
        Ok(version) => version,
        Err(why) => return refused(format!("step: refused — settings version unknown: {why}")),
    };
    let ledger = match scan_step_ledger(prod, &entry.key, now, cfg.open_trial_max_s) {
        Ok(state) => state,
        Err(why) => return refused(format!("step: refused — dwell unknown: {why}")),
    };
    if let Some(last) = ledger.key_last_step {
        let ago = now - last;
        if ago < cfg.step_dwell_s {
            return refused(format!(
                "step: refused — {} stepped {:.0}s ago, inside the {}s dwell",
                entry.key,
                ago,
                cfg.step_dwell_s
            ));
        }
    }
    // D6 one-dial-in-flight gate: refuse concurrent or overlapping dial moves so readbacks are
    // credited instead of superseded or overlapped.
    if let Some(other) = in_flight_this_pass {
        return refused(format!(
            "step: refused — one dial in flight: {other} already stepped in this pass"
        ));
    }
    if let Some((open_key, age)) = ledger.open_readback {
        return refused(format!(
            "step: refused — one dial in flight: {open_key} has an open readback trial awaiting credit ({age:.0}s old, holds up to tuning.open_trial_max_s {}s)",
            cfg.open_trial_max_s
        ));
    }
    if let Some((other_key, other_ts)) = ledger.other_last_step {
        let ago = now - other_ts;
        if ago < cfg.step_dwell_s {
            return refused(format!(
                "step: refused — one dial in flight: {other_key} stepped {ago:.0}s ago, inside the {}s dwell",
                cfg.step_dwell_s
            ));
        }
    }
    if let Some(timed_key) = live_timed {
        return refused(format!(
            "step: refused — one dial in flight: {timed_key} holds a live --until trial"
        ));
    }
    let because = format!(
        "fleet tuning bracket step {} -> {} on {} ({}; {reading})",
        val.display(),
        nxt.display(),
        entry.key,
        finding.sig
    );
    if dry {
        return StepOutcome {
            applied: false,
            would_step: true,
            line: format!("step: dry — would set {} = {}", entry.key, nxt.display()),
        };
    }
    let opts = SetOpts { because: &because, expected_version: Some(version), ..SetOpts::default() };
    match prod.set_key(&entry.key, step_value(nxt), STEP_WHO, &opts, &|_| Ok(())) {
        WriteResult::Wrote { new_value, .. } => StepOutcome {
            applied: true,
            would_step: true,
            line: format!("step: wrote {} = {} ({})", entry.key, sval::repr_py(&new_value), because),
        },
        WriteResult::Unchanged(line) => StepOutcome {
            applied: false,
            would_step: false,
            line: format!("step: unchanged — {line}"),
        },
        WriteResult::Refused(why) => refused(format!("step: refused — {why}")),
        WriteResult::VersionConflict => refused("step: refused — settings version conflict".into()),
        WriteResult::AdmitDenied(why) => refused(format!("step: refused — admit: {why}")),
        WriteResult::UnknownKey(k) => refused(format!("step: refused — {k} is not a settings key")),
    }
}

fn run_pass(
    now: f64,
    knobs: &BTreeMap<String, KnobEntry>,
    mut problems: Vec<String>,
    products: &Products<'_>,
    global_dir: &Path,
    cfg: &SettingsCfg,
    dry: bool,
) -> PassReport {
    let incident_path = expand_path(&cfg.incident_state_file, global_dir);
    let mut want = BTreeSet::new();
    for entry in knobs.values().filter(|e| e.tunable) {
        for spec in entry.strict_sensors.iter().chain(&entry.loose_sensors) {
            if let SensorSpec::Incident { id, .. } = spec {
                want.insert(id.clone());
            }
        }
    }
    let incidents = if want.is_empty() {
        None
    } else {
        read_incident_state_result(&incident_path, &want, cfg.sensor_max_age_s, now).ok()
    };

    let mut scans: Vec<LedgerScan<'_>> = Vec::new();
    let mut scan_idx: BTreeMap<(&str, bool, usize), usize> = BTreeMap::new();
    for (knob, entry) in knobs {
        for (is_strict, specs) in [(true, &entry.strict_sensors), (false, &entry.loose_sensors)] {
            for (i, spec) in specs.iter().enumerate() {
                if let SensorSpec::Ledger { window_s, match_pats, .. } = spec {
                    let slot = scans.len();
                    scans.push(LedgerScan {
                        window_s: window_s.unwrap_or(cfg.sensor_window_s),
                        pats: match_pats,
                        count: 0,
                    });
                    scan_idx.insert((knob.as_str(), is_strict, i), slot);
                }
            }
        }
    }
    let friction_err = scan_friction(global_dir, cfg.sensor_window_s, now, cfg.retain_days, &mut scans).err();

    let mut flagged = Vec::new();
    let mut knobs_py = Vec::new();
    let mut text_rows = Vec::new();
    let mut unreadable = 0usize;
    let mut steps_applied = 0usize;
    let mut in_flight_this_pass: Option<String> = None;
    let live_timed = live_timed_knob(knobs, products, now);

    for (knob, entry) in knobs {
        let (val_opt, source) = resolve_value(products, entry, now);
        let eval_side = |is_strict: bool, specs: &[SensorSpec]| -> Vec<(&'static str, Option<bool>, String)> {
            specs
                .iter()
                .enumerate()
                .map(|(i, spec)| match spec {
                    SensorSpec::Incident { id, detail_re, bind_re } => {
                        let Some(map) = &incidents else {
                            return ("incident", None, format!("incident {id} UNKNOWN (watch state stale or unread)"));
                        };
                        let Some((status, detail)) = map.get(id) else {
                            return ("incident", None, format!("incident {id} UNKNOWN (not in the watch state)"));
                        };
                        match status.as_deref() {
                            Some("GREEN") => ("incident", Some(false), format!("incident {id} GREEN")),
                            Some("RED") => {
                                if let Some((pat, re)) = detail_re {
                                    if !re.is_match(detail) {
                                        return ("incident", Some(false), format!("incident {id} RED, not /{pat}/"));
                                    }
                                }
                                if let Some((bind, re)) = bind_re {
                                    if !re.is_match(detail) {
                                        return (
                                            "incident",
                                            Some(false),
                                            format!("incident {id} RED, not this knob's evidence: no /{bind}/"),
                                        );
                                    }
                                }
                                let suffix = detail_re
                                    .as_ref()
                                    .map(|(p, _)| format!(" /{p}/"))
                                    .unwrap_or_default();
                                // The land probe emits only aggregate measurements. Keep unrelated
                                // incident details out of the report and the settings ledger.
                                let clause = if id == "land-flow-speed" {
                                    format!("incident {id} RED: {detail}")
                                } else {
                                    format!("incident {id} RED{suffix}")
                                };
                                ("incident", Some(true), clause)
                            }
                            other => ("incident", None, format!("incident {id} {}", other.unwrap_or("None"))),
                        }
                    }
                    SensorSpec::Ledger { source, window_s, over, .. } => {
                        if let Some(why) = &friction_err {
                            return ("ledger", None, format!("{source} ledger UNKNOWN ({why})"));
                        }
                        let w = window_s.unwrap_or(cfg.sensor_window_s);
                        let ov = over.unwrap_or(cfg.sensor_over);
                        let n = scan_idx
                            .get(&(knob.as_str(), is_strict, i))
                            .and_then(|&slot| scans.get(slot))
                            .map(|s| s.count)
                            .unwrap_or(0);
                        ("ledger", Some(n >= ov), format!("{source} {n} of {ov} in {}h", format_py_g(w / 3600.0)))
                    }
                })
                .collect()
        };

        let strict_r = eval_side(true, &entry.strict_sensors);
        let loose_r = eval_side(false, &entry.loose_sensors);
        let (strict_edge, loose_edge, superseded) = entry.edges();
        let sensor_list = |rs: &[(&str, Option<bool>, String)]| {
            PyJson::Array(
                rs.iter()
                    .map(|(k, f, c)| {
                        PyJson::obj([
                            ("clause", PyJson::str(c)),
                            ("fires", f.map_or(PyJson::Null, PyJson::Bool)),
                            ("kind", PyJson::str(k)),
                        ])
                    })
                    .collect(),
            )
        };
        let mut row_fields = vec![
            (
                "bracket".to_string(),
                PyJson::obj([
                    (LOOSE, edge_py(loose_edge.as_ref())),
                    (STRICT, edge_py(strict_edge.as_ref())),
                ]),
            ),
            (
                "sensors".to_string(),
                PyJson::obj([(LOOSE, sensor_list(&loose_r)), (STRICT, sensor_list(&strict_r))]),
            ),
            ("source".to_string(), PyJson::str(&source)),
            ("superseded".to_string(), PyJson::int(superseded as i64)),
            ("value".to_string(), val_opt.map_or(PyJson::Null, Num::to_py)),
        ];

        let Some(val) = val_opt else {
            unreadable += 1;
            problems.push(source.clone());
            row_fields.push(("why".into(), PyJson::str(&source)));
            knobs_py.push((knob.clone(), PyJson::Object(row_fields)));
            text_rows.push(format!("  {knob:<34} -  {source}"));
            continue;
        };

        let push_knob_text = |out: &mut Vec<String>, status: &str| {
            out.push(format!(
                "  {knob:<34} {} ({source})  strict {}  loose {}  {status}",
                val.display(),
                edge_text(strict_edge.as_ref()),
                edge_text(loose_edge.as_ref())
            ));
            for (side, list) in [(STRICT, &strict_r), (LOOSE, &loose_r)] {
                for (_, fires, clause) in list {
                    out.push(format!("      {side:<6} {:<8} {clause}", fires_text(*fires)));
                }
            }
        };

        if !entry.tunable {
            let skipped = "never tuned (tunable: false)";
            row_fields.push(("skipped".into(), PyJson::str(skipped)));
            knobs_py.push((knob.clone(), PyJson::Object(row_fields)));
            push_knob_text(&mut text_rows, skipped);
            continue;
        }

        let (schema_min, schema_max) = schema_bounds(products, entry);
        let sf = strict_r.iter().any(|(_, f, _)| *f == Some(true));
        let lf = loose_r.iter().any(|(_, f, _)| *f == Some(true));
        let finding = judge_knob(entry, val, sf, lf, schema_min, schema_max);
        let step = finding
            .as_ref()
            .filter(|f| f.kind == "sensor")
            .and_then(|f| {
                // judge_knob excludes conflicts, so all firing clauses support this direction.
                let (_, _, reading) = strict_r.iter().chain(&loose_r).find(|(_, fires, _)| *fires == Some(true))?;
                Some(attempt_step(
                    entry,
                    val,
                    (f, reading),
                    products.get(&entry.product),
                    cfg,
                    global_dir,
                    in_flight_this_pass.as_deref(),
                    live_timed.as_deref(),
                    now,
                    dry,
                ))
            });
        if step.as_ref().is_some_and(|s| s.applied) {
            steps_applied += 1;
            in_flight_this_pass = Some(entry.key.clone());
        } else if dry && step.as_ref().is_some_and(|s| s.would_step) && in_flight_this_pass.is_none() {
            in_flight_this_pass = Some(entry.key.clone());
        }
        let finding_py = match &finding {
            None => PyJson::Null,
            Some(f) => {
                flagged.push(knob.clone());
                PyJson::obj([
                    ("kind", PyJson::str(f.kind)),
                    ("next", f.next.map_or(PyJson::Null, Num::to_py)),
                    ("side", PyJson::opt(f.side)),
                    ("sig", PyJson::str(&f.sig)),
                ])
            }
        };
        row_fields.push(("finding".into(), finding_py));
        if let Some(s) = &step {
            row_fields.push((
                "step".into(),
                PyJson::obj([
                    ("applied", PyJson::Bool(s.applied)),
                    ("line", PyJson::str(&s.line)),
                ]),
            ));
        }
        knobs_py.push((knob.clone(), PyJson::Object(row_fields)));

        let status = finding.as_ref().map(|f| f.sig.as_str()).unwrap_or("in bracket");
        push_knob_text(&mut text_rows, status);
        if let Some(f) = &finding {
            if let Some(nxt) = f.next {
                let toward = if f.side == Some(STRICT) { LOOSE } else { STRICT };
                text_rows.push(format!("      next toward {toward}: {}", nxt.display()));
            }
        }
        if let Some(s) = &step {
            text_rows.push(format!("      {}", s.line));
        }
    }

    let ts = UtcTimestamp::from_unix_parts(now as i64, 0)
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
    let mut lines = Vec::with_capacity(text_rows.len() + 1);
    lines.push(format!(
        "fleet tuning: {} knob(s) at {ts}; {unreadable} unreadable, {} flagged, {steps_applied} stepped",
        knobs.len(),
        flagged.len()
    ));
    lines.extend(text_rows);
    let doc = PyJson::obj([
        ("at", PyJson::Float(now)),
        ("flagged", PyJson::Array(flagged.iter().map(|s| PyJson::str(s)).collect())),
        ("knobs", PyJson::Object(knobs_py)),
        ("problems", PyJson::Array(problems.iter().map(|s| PyJson::str(s)).collect())),
    ]);
    PassReport { doc, lines, problems }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(strict: &[i64], loose: &[i64], looser_higher: bool, tunable: bool) -> KnobEntry {
        let mk = |vals: &[i64], tag: &str| {
            vals.iter()
                .enumerate()
                .map(|(i, &v)| EvidenceRow {
                    value: Num::Int(v),
                    at: Some(format!("2026-10-2{i}T00:00:00Z")),
                    evidence: format!("proven {tag}"),
                    superseded: false,
                })
                .collect()
        };
        KnobEntry {
            key: "test.knob".into(),
            word: None,
            product: "fab".into(),
            looser_higher,
            tunable,
            min: None,
            max: None,
            too_strict: mk(strict, "strict"),
            too_loose: mk(loose, "loose"),
            strict_sensors: Vec::new(),
            loose_sensors: Vec::new(),
        }
    }

    #[test]
    fn shipped_brackets_parse_cleanly() {
        let (knobs, problems) = load_catalog(SHIPPED_BRACKETS, None);
        assert!(problems.is_empty(), "{problems:?}");
        let names: Vec<&str> = knobs.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            vec![
                "box_weight.cpu_quota_pct",
                "land.pregate_max_concurrent",
                "land.queue.train_max",
                "subagent_cap.by_family[anthropic]",
                "subagent_cap.default",
            ]
        );
    }

    #[test]
    fn judge_arms_cover_in_bracket_outside_sensor_conflict_inverted_and_galloping() {
        let e = mk_entry(&[1, 4], &[12], true, true);
        assert!(judge_knob(&e, Num::Int(8), false, false, Some(0.0), Some(100.0)).is_none());

        let f_out = judge_knob(&e, Num::Int(1), true, false, Some(0.0), Some(100.0)).unwrap();
        assert_eq!((f_out.kind, f_out.side, f_out.next), ("outside", Some(STRICT), Some(Num::Int(8))));

        let f_loose = judge_knob(&e, Num::Int(20), false, true, Some(0.0), Some(100.0)).unwrap();
        assert_eq!((f_loose.kind, f_loose.side, f_loose.next), ("outside", Some(LOOSE), Some(Num::Int(8))));

        let f_sens = judge_knob(&e, Num::Int(8), true, false, Some(0.0), Some(100.0)).unwrap();
        assert_eq!((f_sens.kind, f_sens.side, f_sens.next), ("sensor", Some(STRICT), Some(Num::Int(10))));

        let f_conf = judge_knob(&e, Num::Int(8), true, true, Some(0.0), Some(100.0)).unwrap();
        assert_eq!((f_conf.kind, f_conf.side, f_conf.next), ("conflict", Some("both"), None));

        let inv = mk_entry(&[12], &[4], true, true);
        let f_inv = judge_knob(&inv, Num::Int(8), false, false, Some(0.0), Some(100.0)).unwrap();
        assert_eq!((f_inv.kind, f_inv.side, f_inv.next), ("inverted", None, None));

        // Unproven loose edge gallops by doubling, clipped to schema max.
        let unp = mk_entry(&[2], &[], true, true);
        let f_gal = judge_knob(&unp, Num::Int(4), true, false, Some(0.0), Some(6.0)).unwrap();
        assert_eq!(f_gal.next, Some(Num::Int(6)));
    }

    #[test]
    fn capword_expiry_and_malformed_states() {
        let zone = Zone::utc();
        let active = read_cap_word("2:valid_until=2026-12-10", 1_796_500_000.0, &zone);
        assert_eq!((active.cap, active.state), (Some(2), "active"));
        let expired = read_cap_word("2:valid_until=2026-01-01", 1_796_500_000.0, &zone);
        assert_eq!((expired.cap, expired.state), (Some(2), "expired"));
        let bad = read_cap_word("2:bogus=1", 1_796_500_000.0, &zone);
        assert_eq!((bad.cap, bad.state), (Some(2), "malformed"));
    }

    #[test]
    fn broken_catalog_entry_is_named_problem_not_crash() {
        let bad = r#"{"knobs":{"bad":{"key":"x","product":"nope","looser":"higher"}}}"#;
        let (knobs, problems) = load_catalog(bad, None);
        assert!(knobs.is_empty());
        assert!(problems.iter().any(|p| p.contains("product is none of")), "{problems:?}");
    }

    #[test]
    fn strict_timestamp_rejects_fractions_and_offsets() {
        assert_eq!(parse_ts(Some(&PyJson::str("2026-12-01T10:00:00Z"))), Some(1_796_119_200.0));
        assert_eq!(parse_ts(Some(&PyJson::str("2026-12-01T10:00:00.5Z"))), None);
        assert_eq!(parse_ts(Some(&PyJson::str("2026-12-01T10:00:00+00:00"))), None);
        assert_eq!(parse_ts(Some(&PyJson::str("2026-12-01 10:00:00Z"))), None);
    }
}
