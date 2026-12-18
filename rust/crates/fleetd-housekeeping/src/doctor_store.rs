
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::CommandOutput;

const STEM_COMMON_FLOOR: usize = 4;
const SALAD_MIN_WORDS: usize = 4;
const STEM_MIN_WORDS: usize = 3;
const STEM_PROMPT_COMMON: f64 = 0.40;
const PROMPT_MIN_TURNS: i64 = 400;
const AUTHORED_PROBES_MAX: usize = 6;
const STEM_STOPWORDS: &[&str] = &[
    "the", "a", "is", "of", "to", "for", "and", "or", "not", "my", "it",
];
const KEYWORD_TYPES: &[&str] = &["prior", "heuristic", "reference", "lexicon"];
const ID_TYPES: &[&str] = &["prior", "heuristic", "reference"];

#[derive(Debug, Clone, Default)]
pub struct StoreEntry {
    pub id: String,
    pub entry_type: String,
    pub status: String,
    pub load_class: String,
    pub keywords: String,
    pub statement: String,
    pub valid_until: String,
    pub scope: String,
    pub attest_record: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CorpusProfile {
    pub n: usize,
    pub cut: usize,
    pub common: Vec<String>,
    pub attested: usize,
    pub unsealed: usize,
    pub floor_measured: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoreDoctorReport {
    pub total_entries: usize,
    pub live_entries: usize,
    pub corpus_profile: CorpusProfile,
    pub prompt_turns: i64,
    pub prompt_measured: bool,
    pub prompt_common: Vec<String>,
    /// Why the prompt census could not be read (absent is not an error; an unreadable file is), omitted when it read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_census_unread: Option<String>,
    pub space_ids: Vec<String>,
    pub space_csv: Vec<String>,
    pub zero_keys: Vec<String>,
    pub stem_drift: Vec<(String, Vec<String>)>,
    pub stem_unfit: Vec<(String, Vec<String>)>,
    pub wide_keys: Vec<(String, usize)>,
    pub legacy_routes: Vec<(String, Vec<String>)>,
    pub dup_statements: Vec<(String, String)>,
    pub old_sentinel: Vec<String>,
    pub total_defects: usize,
    /// The store directories walked.
    #[serde(default)]
    pub roots_checked: usize,
    /// Entry files under those directories; `files_scanned + unscanned`.
    #[serde(default)]
    pub files_total: usize,
    #[serde(default)]
    pub files_scanned: usize,
    /// Entry files left unread when `store.doctor_deadline_ms` ran out: no verdict covers them.
    #[serde(default)]
    pub unscanned: usize,
    /// A file (or directory) that is there and would not read.
    #[serde(default)]
    pub unreadable_files: Vec<String>,
    /// A file that read but holds no entry frontmatter.
    #[serde(default)]
    pub unparseable_files: Vec<String>,
    /// Live entries the near-duplicate check covered, of `live_entries`.
    #[serde(default)]
    pub dup_checked: usize,
    /// Statement pairs the near-duplicate check compared word by word (the rest share no prefix word).
    #[serde(default)]
    pub dup_compared: usize,
    /// The deadline the audit ran under (`store.doctor_deadline_ms`); 0 when it ran unbounded.
    #[serde(default)]
    pub deadline_ms: u64,
    /// The deadline cut the audit: some files or live entries carry no verdict.
    #[serde(default)]
    pub partial: bool,
    /// A whole audit with no file fault and no defect.
    #[serde(default)]
    pub ok: bool,
}

/// The directories the fleet-global store lens reads (duty 11's own `scoped_roots` walk: culture, adopted, the `premises`/`heuristics`/... type dirs under `fleet_global`).
pub fn store_dirs(fleet_global: &Path) -> Vec<PathBuf> {
    fleetd_store::store_model::scoped_roots(fleet_global, &BTreeMap::new(), None)
        .iter()
        .flat_map(fleetd_store::store_model::StoreRoot::dirs)
        .collect()
}

/// Load store markdown entries recursively under each of `store_dirs`, whole (no deadline).
pub fn load_store_entries(store_dirs: &[PathBuf]) -> Vec<StoreEntry> {
    scan_store(store_dirs, None).entries
}

/// One read of the store's entry files: the entries parsed, sorted by (id, path), and what the read could not cover.
struct Scan {
    entries: Vec<StoreEntry>,
    files_total: usize,
    files_scanned: usize,
    unreadable_files: Vec<String>,
    unparseable_files: Vec<String>,
}

/// List every `.md` file under each of `store_dirs` (recursively, sorted by path), then read them in that order until
/// `deadline` passes. A directory or file that is absent is skipped; one that is there and will not read is named.
fn scan_store(store_dirs: &[PathBuf], deadline: Option<Instant>) -> Scan {
    let mut files = Vec::new();
    let mut unreadable_files = Vec::new();
    for dir in store_dirs {
        list_md_files(dir, &mut files, &mut unreadable_files);
    }
    files.sort();
    let mut entries = Vec::new();
    let mut unparseable_files = Vec::new();
    let mut files_scanned = 0usize;
    for path in &files {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        files_scanned += 1;
        match fleetd_infra::fs::read_regular(path).map(String::from_utf8) {
            Ok(Ok(text)) => match parse_store_entry(path, &text) {
                Some(parsed) => entries.push(parsed),
                None => unparseable_files.push(path.display().to_string()),
            },
            Ok(Err(_)) => unreadable_files.push(format!("{} (not UTF-8)", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => unreadable_files.push(format!("{} ({e})", path.display())),
        }
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.path.cmp(&b.path)));
    Scan { entries, files_total: files.len(), files_scanned, unreadable_files, unparseable_files }
}

fn list_md_files(dir: &Path, files: &mut Vec<PathBuf>, unreadable: &mut Vec<String>) {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            unreadable.push(format!("{} ({e})", dir.display()));
            return;
        }
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            list_md_files(&path, files, unreadable);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            files.push(path);
        }
    }
}

fn near_duplicate(x: &[u32], y: &[u32]) -> bool {
    let (mut i, mut j, mut inter) = (0, 0, 0usize);
    while i < x.len() && j < y.len() {
        match x[i].cmp(&y[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = x.len() + y.len() - inter;
    union > 0 && (inter as f64 / union as f64) >= 0.80
}

/// How many of a set's words (rarest first) must hold a word of any set at Jaccard >= 4/5 with it: |x| - ceil(4|x|/5) + 1.
fn dup_prefix_len(n: usize) -> usize {
    if n == 0 {
        0
    } else {
        n - (4 * n).div_ceil(5) + 1
    }
}

fn near_duplicates(words: &[BTreeSet<String>], deadline: Option<Instant>) -> (Vec<(usize, usize)>, usize, usize) {
    let mut df: HashMap<&str, usize> = HashMap::new();
    for ws in words {
        for w in ws {
            *df.entry(w.as_str()).or_insert(0) += 1;
        }
    }
    let mut order: Vec<&str> = df.keys().copied().collect();
    order.sort_by(|a, b| df[a].cmp(&df[b]).then_with(|| a.cmp(b)));
    let rank: HashMap<&str, u32> = order.iter().enumerate().map(|(i, w)| (*w, i as u32)).collect();
    let ranked: Vec<Vec<u32>> = words
        .iter()
        .map(|ws| {
            let mut v: Vec<u32> = ws.iter().map(|w| rank[w.as_str()]).collect();
            v.sort_unstable();
            v
        })
        .collect();
    let mut index: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut seen = vec![usize::MAX; ranked.len()];
    let mut pairs = Vec::new();
    let mut compared = 0usize;
    for (i, x) in ranked.iter().enumerate() {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return (pairs, i, compared);
        }
        let prefix = &x[..dup_prefix_len(x.len())];
        let mut first: Option<usize> = None;
        for t in prefix {
            for &j in index.get(t).map_or(&[][..], Vec::as_slice) {
                if seen[j] == i || first.is_some_and(|f| j >= f) {
                    continue;
                }
                seen[j] = i;
                compared += 1;
                if near_duplicate(x, &ranked[j]) {
                    first = Some(j);
                }
            }
        }
        if let Some(j) = first {
            pairs.push((i, j));
        }
        for t in prefix {
            index.entry(*t).or_default().push(i);
        }
    }
    (pairs, ranked.len(), compared)
}

fn parse_store_entry(path: &Path, text: &str) -> Option<StoreEntry> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut body_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_lowercase();
                let val = v.trim().trim_matches('"').to_string();
                fields.insert(key, val);
            }
        } else {
            body_lines.push(line);
        }
    }
    if !closed {
        return None;
    }
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let id = fields
        .get("id")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(stem);
    let statement = fields
        .get("statement")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| body_lines.join("\n").trim().to_string());
    Some(StoreEntry {
        id,
        entry_type: fields
            .get("type")
            .cloned()
            .unwrap_or_else(|| "prior".to_string())
            .to_lowercase(),
        status: fields
            .get("status")
            .cloned()
            .unwrap_or_else(|| "live".to_string())
            .to_lowercase(),
        load_class: fields
            .get("load_class")
            .cloned()
            .unwrap_or_else(|| "jit".to_string())
            .to_lowercase(),
        keywords: fields.get("keywords").cloned().unwrap_or_default(),
        statement,
        valid_until: fields.get("valid_until").cloned().unwrap_or_default(),
        scope: fields.get("scope").cloned().unwrap_or_default(),
        attest_record: fields.get("attest_record").cloned().unwrap_or_default(),
        path: path.to_path_buf(),
    })
}

fn statement_words(statement: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let low = statement.to_lowercase();
    let mut word = String::new();
    let mut started = false;
    for c in low.chars() {
        let alnum = c.is_ascii_alphanumeric();
        if alnum || (started && (c == '-' || c == '\'')) {
            word.push(c);
            if alnum {
                started = true;
            }
        } else if !word.is_empty() {
            out.insert(std::mem::take(&mut word));
            started = false;
        }
    }
    if !word.is_empty() {
        out.insert(word);
    }
    out
}

fn kw_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in raw.split(',') {
        let collapsed: String = part.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() && seen.insert(collapsed.to_lowercase()) {
            out.push(collapsed);
        }
    }
    out
}

fn weak_shape(w: &str) -> bool {
    w.chars().count() <= 2 || !w.chars().any(|c| c.is_ascii_alphabetic())
}

fn load_prompt_census(fleet_global: &Path) -> (i64, BTreeSet<String>, Option<String>) {
    let path = fleet_global.join(".state").join("prompt-census.json");
    let raw = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (0, BTreeSet::new(), None),
        Err(e) => return (0, BTreeSet::new(), Some(format!("{}: {e}", path.display()))),
    };
    let text = String::from_utf8_lossy(&raw);
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&text) else {
        return (0, BTreeSet::new(), None);
    };
    let Some(turns) = doc.get("turns").and_then(Value::as_i64).filter(|&t| t >= 0) else {
        return (0, BTreeSet::new(), None);
    };
    if turns < PROMPT_MIN_TURNS {
        return (turns, BTreeSet::new(), None);
    }
    let Some(df) = doc.get("df").and_then(Value::as_object) else {
        return (0, BTreeSet::new(), None);
    };
    let cut = STEM_PROMPT_COMMON * turns as f64;
    let common = df
        .iter()
        .filter_map(|(w, v)| {
            v.as_i64()
                .filter(|&c| c as f64 >= cut)
                .map(|_| w.clone())
        })
        .collect();
    (turns, common, None)
}

/// Audit the store files `scan` read + `<fleet_global>/.state/prompt-census.json` (read-only), until `deadline`.
fn audit_scan(store_dirs: &[PathBuf], scan: &Scan, fleet_global: &Path, deadline: Option<Instant>, deadline_ms: u64) -> StoreDoctorReport {
    let all = &scan.entries;
    let live: Vec<&StoreEntry> = all
        .iter()
        .filter(|e| matches!(e.status.as_str(), "live" | "provisional"))
        .collect();

    let mut attested_words: Vec<BTreeSet<String>> = Vec::new();
    let mut unsealed = 0usize;
    for e in &live {
        if !e.attest_record.is_empty() {
            attested_words.push(statement_words(&e.statement));
        } else {
            unsealed += 1;
        }
    }
    let n = attested_words.len();
    let cut = STEM_COMMON_FLOOR.max(n / 100);
    let mut df: BTreeMap<String, usize> = BTreeMap::new();
    for ws in &attested_words {
        for w in ws {
            *df.entry(w.clone()).or_insert(0) += 1;
        }
    }
    let common_set: BTreeSet<String> = if n == 0 {
        BTreeSet::new()
    } else {
        df.iter()
            .filter(|(_, &c)| c >= cut)
            .map(|(w, _)| w.clone())
            .collect()
    };

    let (prompt_turns, prompt_common_set, prompt_census_unread) = load_prompt_census(fleet_global);
    let mut report = StoreDoctorReport {
        total_entries: all.len(),
        live_entries: live.len(),
        corpus_profile: CorpusProfile {
            n,
            cut,
            common: common_set.iter().cloned().collect(),
            attested: n,
            unsealed,
            floor_measured: n > 0,
        },
        prompt_turns,
        prompt_measured: prompt_turns >= PROMPT_MIN_TURNS,
        prompt_common: prompt_common_set.iter().cloned().collect(),
        prompt_census_unread,
        roots_checked: store_dirs.len(),
        files_total: scan.files_total,
        files_scanned: scan.files_scanned,
        unscanned: scan.files_total - scan.files_scanned,
        unreadable_files: scan.unreadable_files.clone(),
        unparseable_files: scan.unparseable_files.clone(),
        deadline_ms,
        ..Default::default()
    };

    let live_words: Vec<BTreeSet<String>> =
        live.iter().map(|e| statement_words(&e.statement)).collect();
    let (pairs, dup_checked, dup_compared) = near_duplicates(&live_words, deadline);
    report.dup_checked = dup_checked;
    report.dup_compared = dup_compared;
    report.dup_statements = pairs.into_iter().map(|(i, j)| (live[i].id.clone(), live[j].id.clone())).collect();

    for e in &live {
        if ID_TYPES.contains(&e.entry_type.as_str()) && e.id.chars().any(char::is_whitespace) {
            report.space_ids.push(e.id.clone());
        }
        if e.scope.eq_ignore_ascii_case("fleet") && e.scope != "FLEET" {
            report.old_sentinel.push(e.id.clone());
        }
        if !KEYWORD_TYPES.contains(&e.entry_type.as_str()) {
            continue;
        }
        let cells = kw_list(&e.keywords);
        if cells.is_empty() && e.load_class != "always" && e.load_class != "dormant" {
            report.zero_keys.push(e.id.clone());
        }
        if !e.keywords.contains(',') && e.keywords.split_whitespace().count() >= SALAD_MIN_WORDS {
            report.space_csv.push(e.id.clone());
        }
        let legacy: Vec<String> = cells
            .iter()
            .filter(|c| c.to_lowercase().starts_with("notice:"))
            .cloned()
            .collect();
        if !legacy.is_empty() {
            report.legacy_routes.push((e.id.clone(), legacy));
        }
        let authored_count = cells
            .iter()
            .filter(|c| {
                let lc = c.to_lowercase();
                !lc.starts_with("route:") && !lc.starts_with("notice:")
            })
            .count();
        if authored_count > AUTHORED_PROBES_MAX {
            report.wide_keys.push((e.id.clone(), authored_count));
        }
        let has_long = cells
            .iter()
            .any(|c| c.split_whitespace().count() >= STEM_MIN_WORDS);
        if has_long {
            let drifted: Vec<String> = cells
                .iter()
                .filter(|c| {
                    let lc = c.to_lowercase();
                    !lc.contains(' ')
                        && common_set.contains(&lc)
                        && !STEM_STOPWORDS.contains(&lc.as_str())
                })
                .cloned()
                .collect();
            if !drifted.is_empty() {
                report.stem_drift.push((e.id.clone(), drifted));
            }
            let unfit: Vec<String> = cells
                .iter()
                .filter(|c| {
                    let lc = c.to_lowercase();
                    !lc.contains(' ') && (weak_shape(&lc) || prompt_common_set.contains(&lc))
                })
                .cloned()
                .collect();
            if !unfit.is_empty() {
                report.stem_unfit.push((e.id.clone(), unfit));
            }
        }
    }

    report.total_defects = report.space_ids.len()
        + report.space_csv.len()
        + report.zero_keys.len()
        + report.stem_drift.len()
        + report.stem_unfit.len()
        + report.wide_keys.len()
        + report.legacy_routes.len()
        + report.dup_statements.len()
        + report.old_sentinel.len();
    report.partial = report.unscanned > 0 || report.dup_checked < report.live_entries;
    report.ok = !report.partial
        && report.unreadable_files.is_empty()
        && report.unparseable_files.is_empty()
        && report.total_defects == 0;
    report
}

const HEAD: usize = 15;

fn parse_doctor(args: &[&str]) -> Result<bool, String> {
    let mut fix = false;
    let mut words = args.iter();
    while let Some(tok) = words.next() {
        if *tok == "--project" {
            words.next();
            continue;
        }
        let (name, attached) = tok.split_once('=').map_or((*tok, None), |(n, a)| (n, Some(a)));
        if name == "--fix" {
            if fix {
                return Err("--fix may appear only once".into());
            }
            match attached {
                Some("") => return Err("--fix= needs a value after the equals".into()),
                Some(_) => return Err("--fix takes no value".into()),
                None => fix = true,
            }
        } else if tok.starts_with("--") {
            return Err(format!("unknown flag {tok}"));
        }
    }
    Ok(fix)
}

pub fn serve_store_doctor(args: &[&str], store_dirs: &[PathBuf], fleet_global: &Path) -> CommandOutput {
    let fix = match parse_doctor(args) {
        Ok(fix) => fix,
        Err(why) => {
            return CommandOutput::err(2, format!("fleet store doctor: {why}. It takes: --fix"), json!({ "error": why }));
        }
    };
    if fix {
        return CommandOutput::err(
            1,
            "fleet store doctor: --fix wrote NOTHING — automatic store repair writers are not in fleet 0.1 yet, so no repair can be staged",
            json!({ "error": "fix_unavailable" }),
        );
    }
    let deadline_ms = fleetd_store::store_verbs::doctor_deadline_ms(fleet_global);
    let deadline = Instant::now() + Duration::from_millis(deadline_ms);
    let scan = scan_store(store_dirs, Some(deadline));
    let report = audit_scan(store_dirs, &scan, fleet_global, Some(deadline), deadline_ms);
    let payload = serde_json::to_value(&report).unwrap_or(Value::Null);
    let types: BTreeMap<String, String> = scan.entries.into_iter().map(|e| (e.id, e.entry_type)).collect();
    let kind = |id: &str| format!("[{}]", types.get(id).map_or("", String::as_str));
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let floor = (!report.corpus_profile.floor_measured).then(|| {
        let unsealed = report.corpus_profile.unsealed;
        format!(
            "stem floor unmeasured: {} attested carriers — no stem is demoted to common until a sealed row verifies ({} unsealed statement{} cast no vote)",
            report.corpus_profile.attested,
            unsealed,
            if unsealed == 1 { "" } else { "s" }
        )
    });
    let census = match (&report.prompt_census_unread, report.prompt_measured) {
        (Some(why), _) => Some(format!("prompt census UNKNOWN: {why} — generated stems are checked for shape only")),
        (None, false) => Some(format!(
            "prompt census unmeasured: {} of {PROMPT_MIN_TURNS} turns recorded — generated stems are checked for shape only until it has seen {PROMPT_MIN_TURNS}",
            report.prompt_turns
        )),
        (None, true) => None,
    };
    let mut lines: Vec<String> = Vec::new();
    if report.partial {
        lines.push(format!(
            "fleet store doctor: PARTIAL — stopped at store.doctor_deadline_ms {} ms: read {} of {} entry files in {} store dirs; the near-duplicate check covered {} of {} live entries",
            report.deadline_ms,
            report.files_scanned,
            report.files_total,
            report.roots_checked,
            report.dup_checked,
            report.live_entries
        ));
        if report.unscanned > 0 {
            lines.push(format!(
                "UNKNOWN: {} of {} entry files left unscanned; no verdict covers them",
                report.unscanned, report.files_total
            ));
        }
        if report.dup_checked < report.live_entries {
            lines.push(format!(
                "UNKNOWN: {} live entries left out of the near-duplicate check",
                report.live_entries - report.dup_checked
            ));
        }
    }
    let file_faults = report.unreadable_files.len() + report.unparseable_files.len();
    if report.total_defects == 0 && file_faults == 0 && !report.partial {
        lines.push("fleet store doctor: no retrieval-field defects found".into());
    }
    lines.extend(floor.into_iter().chain(census));
    // Exit 3 is UNKNOWN (a cut audit), as `fleet chat verify` answers it; 1 is a store file that would not read.
    let rc = if report.partial { 3 } else if file_faults > 0 { 1 } else { 0 };
    let more = |lines: &mut Vec<String>, n: usize| {
        if n > HEAD {
            lines.push(format!("  ... and {} more", n - HEAD));
        }
    };
    for (title, why, paths) in [
        ("UNREADABLE STORE FILES", "there, but would not read", &report.unreadable_files),
        ("UNPARSEABLE STORE FILES", "no closed frontmatter, so no entry was read from them", &report.unparseable_files),
    ] {
        if !paths.is_empty() {
            lines.push(format!("{title} ({}) — {why}:", paths.len()));
            lines.extend(paths.iter().take(HEAD).map(|p| format!("  {p}")));
            more(&mut lines, paths.len());
        }
    }
    if report.total_defects == 0 {
        return CommandOutput { rc, stdout: lines.join("\n"), stderr: String::new(), payload };
    }
    if !report.space_ids.is_empty() {
        lines.push(format!(
            "IDS WITH WHITESPACE ({}) — an id is one kebab token; 0 re-keys to the id shown, leaving a tombstone at the old id that points to it:  (--fix re-keys)",
            report.space_ids.len()
        ));
        for id in &report.space_ids {
            lines.push(format!("  {:<11} {}  HELD: no re-key is staged here (automatic store repair writers are not in fleet 0.1 yet)", kind(id), cut(id, 60)));
        }
    }
    if !report.space_csv.is_empty() {
        lines.push(format!(
            "SPACE-SEPARATED KEYWORD CSVs ({}) — one fused probe, can never match:  (--fix comma-izes)",
            report.space_csv.len()
        ));
        for id in &report.space_csv {
            lines.push(format!("  {:<9} {}", kind(id), cut(id, 70)));
        }
    }
    if !report.zero_keys.is_empty() {
        lines.push(format!(
            "ZERO-KEYWORD LIVE ENTRIES ({}) — resolve indexes only id + keywords, so these never fire; key them:",
            report.zero_keys.len()
        ));
        for id in &report.zero_keys {
            let t = types.get(id).map_or("", String::as_str);
            lines.push(format!("  fleet store keywords \"{}\" --type {t} --add <symptom,csv>", cut(id, 70)));
        }
    }
    if !report.stem_drift.is_empty() {
        lines.push(format!(
            "CORPUS-DRIFTED STEMS ({}) — auto-stems the CURRENT corpus would now refuse (the stop-list moved under them); report only, drop what no longer discriminates:",
            report.stem_drift.len()
        ));
        for (id, cells) in report.stem_drift.iter().take(HEAD) {
            let t = types.get(id).map_or("", String::as_str);
            lines.push(format!("  fleet store keywords \"{}\" --type {t} --remove \"{}\"", cut(id, 70), cells.join(",")));
        }
        more(&mut lines, report.stem_drift.len());
    }
    if !report.stem_unfit.is_empty() {
        lines.push(format!(
            "GENERATED STEMS THE MINT GATE WOULD NOT MINT ({}) — numeric, <= 2 characters, or prompt-common; authored cells are never touched:  (--fix removes)",
            report.stem_unfit.len()
        ));
        for (id, cells) in report.stem_unfit.iter().take(HEAD) {
            lines.push(format!("  {:<9} {:<50} {}", kind(id), cut(id, 50), cut(&cells.join(","), 70)));
        }
        more(&mut lines, report.stem_unfit.len());
    }
    if !report.wide_keys.is_empty() {
        let mut rows = report.wide_keys.clone();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));
        lines.push(format!(
            "WIDE KEYS ({}) — more than {AUTHORED_PROBES_MAX} authored probes: the entry is two entries or a route; keep 3-6 short, rare symptom probes (report only):",
            rows.len()
        ));
        for (id, n) in rows.iter().take(HEAD) {
            lines.push(format!("  {:<11} {:<60} {n} probes", kind(id), cut(id, 60)));
        }
        more(&mut lines, rows.len());
    }
    if !report.legacy_routes.is_empty() {
        lines.push(format!(
            "LEGACY ROUTE CELLS ({}) — `notice:<kind>` reads as `route:arrival.<kind>`; re-key each to the route spelling:",
            report.legacy_routes.len()
        ));
        for (id, cells) in report.legacy_routes.iter().take(HEAD) {
            let t = types.get(id).map_or("", String::as_str);
            for c in cells {
                let route = c.split_once(':').map_or(c.as_str(), |(_, k)| k);
                lines.push(format!(
                    "  fleet store keywords \"{}\" --type {t} --remove \"{c}\" --add \"route:arrival.{route}\"",
                    cut(id, 70)
                ));
            }
        }
        more(&mut lines, report.legacy_routes.len());
    }
    if !report.dup_statements.is_empty() {
        lines.push(format!(
            "NEAR-DUPLICATE STATEMENTS ({}) — counted as ONE contributor by the stem gate's corpus measure (the add door's supersede-not-duplicate overlap); report only, supersede the copy:",
            report.dup_statements.len()
        ));
        for (copy, kept) in report.dup_statements.iter().take(HEAD) {
            let typed = |id: &str| format!("{}:{id}", types.get(id).map_or("", String::as_str));
            lines.push(format!("  fleet store supersede <ts> {} {} <reason...>", cut(&typed(copy), 70), cut(&typed(kept), 70)));
        }
        more(&mut lines, report.dup_statements.len());
    }
    CommandOutput { rc, stdout: lines.join("\n"), stderr: String::new(), payload }
}

#[cfg(test)]
mod near_duplicate_tests {
    use super::*;

    fn all_pairs(words: &[BTreeSet<String>]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for i in 0..words.len() {
            for j in 0..i {
                let inter = words[i].intersection(&words[j]).count();
                let union = words[i].union(&words[j]).count();
                if union > 0 && (inter as f64 / union as f64) >= 0.80 {
                    out.push((i, j));
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn the_prefix_filtered_walk_finds_exactly_the_all_pairs_duplicates() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut words: Vec<BTreeSet<String>> = Vec::new();
        for _ in 0..600 {
            let set: BTreeSet<String> = if !words.is_empty() && next(3) == 0 {
                // A near copy of an earlier statement: drop or add a few words, sometimes past the bar.
                let base = words[next(words.len() as u64) as usize].clone();
                let mut s: BTreeSet<String> = base.into_iter().filter(|_| next(10) != 0).collect();
                for _ in 0..next(4) {
                    s.insert(format!("w{}", next(60)));
                }
                s
            } else {
                (0..next(12)).map(|_| format!("w{}", next(60))).collect()
            };
            words.push(set);
        }
        let (got, checked, compared) = near_duplicates(&words, None);
        let want = all_pairs(&words);
        assert!(want.len() > 50, "the fixture must hold near duplicates, held {}", want.len());
        assert_eq!(checked, words.len());
        assert!(compared < words.len() * (words.len() - 1) / 2, "compared {compared}");
        assert_eq!(got, want);
    }

    #[test]
    fn a_passed_deadline_checks_no_statement() {
        let words: Vec<BTreeSet<String>> = vec![["a".to_string()].into(), ["a".to_string()].into()];
        let (pairs, checked, compared) = near_duplicates(&words, Some(Instant::now()));
        assert_eq!((pairs.len(), checked, compared), (0, 0, 0));
    }

    #[test]
    fn the_prefix_holds_the_words_a_four_fifths_overlap_must_share() {
        assert_eq!([0, 1, 2, 4, 5, 10].map(dup_prefix_len), [0, 1, 1, 1, 2, 3]);
    }
}
