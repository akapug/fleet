//! Read-only `fleet store doctor` audit (exact port of Gen3 `store/doctor.rs`):
//! real statement corpus profile + prompt census profile retrieval-field audit.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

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
}

/// The directories the fleet-global store lens reads (duty 11's own `scoped_roots` walk: culture, adopted, the
/// `premises`/`heuristics`/... type dirs under `fleet_global`). gen3's doctor read `store.load`'s roots; the port read
/// `<fleet_global>/store`, which no store has, so `fleet store doctor` and the sensor-bound rules check walked zero
/// rows and answered clean.
pub fn store_dirs(fleet_global: &Path) -> Vec<PathBuf> {
    fleetd_store::store_model::scoped_roots(fleet_global, &BTreeMap::new(), None)
        .iter()
        .flat_map(fleetd_store::store_model::StoreRoot::dirs)
        .collect()
}

/// Load store markdown entries recursively under each of `store_dirs`.
pub fn load_store_entries(store_dirs: &[PathBuf]) -> Vec<StoreEntry> {
    let mut out = Vec::new();
    for dir in store_dirs {
        collect_md_entries(dir, &mut out);
    }
    out.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.path.cmp(&b.path)));
    out
}

fn collect_md_entries(dir: &Path, out: &mut Vec<StoreEntry>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_md_entries(&path, out);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            if let Ok(text) = fs::read_to_string(&path) {
                if let Some(parsed) = parse_store_entry(&path, &text) {
                    out.push(parsed);
                }
            }
        }
    }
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

/// `(turns, common words, why unread)`: a census that is not there is (0, {}, None) (gen3 `promptcensus.load`), one
/// that is there and cannot be read (permission, a link at the path, I/O) is named in the third member, never read as
/// an empty census (task/13842: `fs::read_to_string` followed links and turned every error into 0 turns).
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

/// Audit a store directory + `<fleet_global>/.state/prompt-census.json` (read-only).
pub fn audit_store(store_dirs: &[PathBuf], fleet_global: &Path) -> StoreDoctorReport {
    let all = load_store_entries(store_dirs);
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
        ..Default::default()
    };

    let live_words: Vec<BTreeSet<String>> =
        live.iter().map(|e| statement_words(&e.statement)).collect();
    for i in 0..live.len() {
        for j in 0..i {
            let inter = live_words[i].intersection(&live_words[j]).count();
            let union = live_words[i].union(&live_words[j]).count();
            if union > 0 && (inter as f64 / union as f64) >= 0.80 {
                report
                    .dup_statements
                    .push((live[i].id.clone(), live[j].id.clone()));
                break;
            }
        }
    }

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
    report
}

/// gen3 hooks/store/doctor.py `_HEAD`: the row cap every audit listing shares.
const HEAD: usize = 15;

/// gen3 hooks/store/commands.py `parse_argv("doctor", …)`: `--fix` is the one switch, no word is read and no tail is
/// taken, so a `--` or any other double-dash word is an unknown flag. -> whether --fix was given, or the refusal.
fn parse_doctor(args: &[&str]) -> Result<bool, String> {
    let mut fix = false;
    let mut words = args.iter();
    while let Some(tok) = words.next() {
        // gen3 commands.py lifts `--project NAME` off every store verb before its grammar reads the rest.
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

/// `fleet store doctor [--fix]` as gen3 hooks/store/doctor.py `command` renders the retrieval-field audit.
pub fn serve_store_doctor(args: &[&str], store_dirs: &[PathBuf], fleet_global: &Path) -> CommandOutput {
    let fix = match parse_doctor(args) {
        Ok(fix) => fix,
        Err(why) => {
            return CommandOutput::err(2, format!("fleet store doctor: {why}. It takes: --fix"), json!({ "error": why }));
        }
    };
    if fix {
        // gen3's --fix stages every repair through the entry writers (write.py doctor); those writers are duty 11's and
        // are not ported, so the repair is refused whole rather than half-done.
        return CommandOutput::err(
            1,
            "fleet store doctor: --fix wrote NOTHING — automatic store repair writers are not in fleet 0.1 yet, so no repair can be staged",
            json!({ "error": "fix_unavailable" }),
        );
    }
    let report = audit_store(store_dirs, fleet_global);
    let payload = serde_json::to_value(&report).unwrap_or(Value::Null);
    let types: BTreeMap<String, String> =
        load_store_entries(store_dirs).into_iter().map(|e| (e.id, e.entry_type)).collect();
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
    if report.total_defects == 0 {
        lines.push("fleet store doctor: no retrieval-field defects found".into());
        lines.extend(floor.into_iter().chain(census));
        return CommandOutput::ok(lines.join("\n"), payload);
    }
    lines.extend(floor.into_iter().chain(census));
    let more = |lines: &mut Vec<String>, n: usize| {
        if n > HEAD {
            lines.push(format!("  ... and {} more", n - HEAD));
        }
    };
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
    CommandOutput::ok(lines.join("\n"), payload)
}
