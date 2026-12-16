//! `fleet index cap [--budget-lines N] [--apply] [--project P]`: the MEMORY.md budget actuator (gen3 `fleetd/indexcap.py`,
//! fleet-rebuild d343085b0f; moved there from gen 1's fleet/store/index.py).
//!
//! Demote (unlink) index link lines whose backing file is a live typed jit-resolvable store entry, oldest first, until the
//! index is under budget. Lossless: the content stays reachable through inject, so unlinking a line only drops the
//! projection's pointer. An always-class (pinned) or dormant line, and a line with no live typed backing, is never demoted.
//!
//! WHICH INDEX (gen3 11-30): every `projects/<slug>/memory` dir under the Claude config homes `door.hook_homes` names
//! (fleetd_seats::home::config_homes, the same expansion every seat's harness reads), then the adopted dir: the user
//! home's own `.claude/projects/<slug(user home)>/memory` (gen3 hooks/home.py `adopted_memory_dir`), or
//! `FLEET_ADOPTED_DIR` when the front's own environment names one. A dir is counted once by its real path.
//!
//! The repeat is Unchanged by rule: `--apply` on an index that is missing, under budget, or with nothing safely demotable
//! writes no file and says so, exit 0. `--apply` writes under gen3's sibling `<MEMORY.md>.lock`
//! (fleetd_infra::fs::chain::lock, gen3 ledgerfile.locked), re-reads under it, records the removed lines and a two-phase
//! RECEIPT.json under `<memory>/archive/index-cap-<pid>-<ns>/` before and after it replaces the index. gen3's fail-open
//! journal event (`index.cap`) has no gen5 journal to go to and is not written.

use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const BUDGET_KEY: &str = "store.index_budget_lines";
/// gen3 `INDEX_BUDGET_LINES`: the shipped default, answered when the setting does not read.
pub const INDEX_BUDGET_LINES: i64 = 60;
pub const USAGE: &str = "usage: fleet index cap [--budget-lines N] [--apply] [--project P]   (the MEMORY.md budget actuator: demote link lines whose backing entry stays jit-resolvable, lossless, oldest first; dry run unless --apply)";
/// gen3 ledgerfile.DEFAULT_LOCK_WAIT_S: a lock an old holder keeps answers "not had", never a hang.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// One index's receipt (gen3 `_cap_one`'s dict).
#[derive(Clone, Debug, Default)]
pub struct Cap {
    pub path: PathBuf,
    pub exists: bool,
    pub lines: usize,
    pub bytes: usize,
    pub budget: i64,
    pub over: usize,
    pub demotable: usize,
    /// (line, backing file name), oldest first.
    pub plan: Vec<(String, String)>,
    pub demoted: usize,
    pub net: Option<PathBuf>,
}

/// What the cap reads: the config homes' patterns, the fleet home they expand against, the adopted dir, and the store's
/// live entries for a project.
pub struct Estate<'a> {
    pub hook_homes: Vec<String>,
    pub fleet_home: PathBuf,
    pub adopted: PathBuf,
    pub entries: &'a dyn Fn(Option<&str>) -> Vec<fleetd_store::store_model::StoreEntry>,
}

impl Estate<'_> {
    /// gen3 `memory_index_dirs`: each config home's project memory dirs, then the adopted dir, each once by real path.
    pub fn dirs(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut add = |memory: PathBuf| {
            if let Ok(real) = std::fs::canonicalize(&memory) {
                if real.is_dir() && !seen.contains(&real) {
                    seen.push(real);
                    out.push(memory);
                }
            }
        };
        for home in fleetd_seats::home::config_homes(&self.hook_homes, &self.fleet_home) {
            let Ok(names) = std::fs::read_dir(home.join("projects")) else { continue };
            let mut names: Vec<String> = names.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
            names.sort();
            for name in names {
                let memory = home.join("projects").join(name).join("memory");
                if memory.is_dir() {
                    add(memory);
                }
            }
        }
        add(self.adopted.clone());
        out
    }
}

/// gen3 hooks/home.py `_slug_path`: '/' and every other character outside [A-Za-z0-9-] become '-'.
pub fn slug_path(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect()
}

/// gen3 `adopted_dir()`: `FLEET_ADOPTED_DIR` (or legacy `MELD_ADOPTED_DIR`), else the user home's own memory dir; the
/// user home is the fleet home's parent (gen3 hooks/home.py `user_home`).
pub fn adopted_dir(fleet_home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(dir) = env("FLEET_ADOPTED_DIR").or_else(|| env("MELD_ADOPTED_DIR")).filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let user = fleet_home.parent().unwrap_or(fleet_home);
    user.join(".claude").join("projects").join(slug_path(&user.to_string_lossy())).join("memory")
}

/// gen3 `_index_link_backing`: the backing .md file name in a markdown link line, else None.
fn backing(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(at) = rest.find("](") {
        let tail = &rest[at + 2..];
        if let Some(end) = tail.find(')') {
            let target = &tail[..end];
            if target.ends_with(".md") && !target.is_empty() && target.len() > 3 {
                return Path::new(target).file_name().map(|n| n.to_string_lossy().into_owned());
            }
        }
        rest = tail;
    }
    None
}

/// One index's text, read as a regular file (no symlink followed), or None: an index that does not read is absent.
fn read_text(path: &Path) -> Option<String> {
    String::from_utf8(fleetd_infra::fs::read_regular(path).ok()?).ok()
}

/// gen3 `_lines`: the fragment after a trailing newline is no row.
fn lines_of(raw: &str) -> Vec<String> {
    let mut lines: Vec<String> = raw.split('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn recency(e: &fleetd_store::store_model::StoreEntry) -> f64 {
    let raw = if e.last_updated.trim().is_empty() { &e.stated_ts } else { &e.last_updated };
    fleetd_store::store_model::recency(raw)
}

/// gen3 `_cap_one`: cap the one MEMORY.md at `path`.
pub fn cap_one(path: &Path, budget: i64, apply: bool, project: Option<&str>, estate: &Estate<'_>) -> Cap {
    let empty = Cap { path: path.to_path_buf(), budget, ..Cap::default() };
    let Some(raw) = read_text(path) else { return empty };
    let lines = lines_of(&raw);
    let over = usize::try_from((lines.len() as i64).saturating_sub(budget).max(0)).unwrap_or(0);
    let mut cap = Cap { exists: true, lines: lines.len(), bytes: raw.len(), over, ..empty };
    if over == 0 {
        return cap;
    }
    let entries = (estate.entries)(project);
    let mut demotable: Vec<(f64, usize, String, String)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(file) = backing(line) else { continue };
        let Some(e) = entries.iter().find(|e| e.path.file_name().is_some_and(|n| n.to_string_lossy() == file)) else { continue };
        // No live typed backing, not jit-typed, or always/dormant: KEPT (unlinking it would lose it).
        if !fleetd_store::store_resolve::JIT_TYPES.contains(&e.entry_type.as_str()) || matches!(e.load_class.as_str(), "always" | "dormant") {
            continue;
        }
        demotable.push((recency(e), i, line.clone(), file));
    }
    demotable.sort_by(|a, b| a.0.total_cmp(&b.0));
    cap.demotable = demotable.len();
    cap.plan = demotable.into_iter().take(over).map(|(_, _, line, file)| (line, file)).collect();
    if !apply || cap.plan.is_empty() {
        return cap;
    }
    let Ok(_held) = fleetd_infra::fs::chain::lock(path, Instant::now() + LOCK_WAIT, Duration::from_millis(5)) else { return cap };
    let Some(cur) = read_text(path) else { return cap };
    let mut remaining: Vec<&str> = cap.plan.iter().map(|(l, _)| l.as_str()).collect();
    let (mut kept, mut removed) = (Vec::new(), Vec::new());
    for line in lines_of(&cur) {
        if let Some(at) = remaining.iter().position(|r| *r == line) {
            remaining.remove(at);
            removed.push(line);
        } else {
            kept.push(line);
        }
    }
    if removed.is_empty() {
        return cap;
    }
    match write_demotion(path, &cur, &kept, &removed, budget) {
        Ok(net) => {
            cap.demoted = removed.len();
            cap.net = Some(net);
        }
        Err(_) => return cap,
    }
    cap
}

/// The archive record, then the index: PREPARED is durable before the index changes and claims no completed demotion;
/// once MEMORY.md changes, the receipt is marked committed (gen3 `_cap_one`'s --apply tail).
fn write_demotion(path: &Path, cur: &str, kept: &[String], removed: &[String], budget: i64) -> Result<PathBuf, String> {
    use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
    let put = |at: &Path, bytes: &[u8]| replace_atomic(at, bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", at.display()));
    let ts = fleetd_infra::time::UtcTimestamp::now().map(|t| t.format_utc_seconds()).unwrap_or_default();
    let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = path.parent().unwrap_or(Path::new("."));
    let net = dir.join("archive").join(format!("index-cap-{}-{ns}", std::process::id()));
    std::fs::create_dir_all(net.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
    std::fs::create_dir(&net).map_err(|e| format!("{}: {e}", net.display()))?;
    let record = format!("# demoted from MEMORY.md {ts} (content stays live via inject — this is the unlink record)\n\n{}\n", removed.join("\n"));
    put(&net.join("MEMORY-demoted.md"), record.as_bytes())?;
    let mut transaction = json!({"ts": ts, "status": "prepared", "budget": budget, "demoted": removed.len(),
                                 "removed": removed, "kept_lines": kept.len()});
    put(&net.join("RECEIPT.json"), transaction.to_string().as_bytes())?;
    let body = kept.join("\n") + if cur.ends_with('\n') { "\n" } else { "" };
    put(path, body.as_bytes())?;
    transaction["status"] = json!("committed");
    put(&net.join("RECEIPT.json"), transaction.to_string().as_bytes())?;
    Ok(net)
}

/// gen3 `_report`: one present index's lines; `label` names its dir when the estate holds more than one.
fn report(one: &Cap, label: bool) -> Vec<String> {
    let mut out = Vec::new();
    if label {
        out.push(format!("fleet index cap: {}:", one.path.parent().unwrap_or(Path::new("")).display()));
    }
    out.push(format!(
        "fleet index cap: MEMORY.md {} lines / {}B (budget {} lines, {} over); {} demotable (typed jit-resolvable — lossless)",
        one.lines, one.bytes, one.budget, one.over, one.demotable
    ));
    for (line, file) in one.plan.iter().take(8) {
        out.push(format!("  - {}  [{file} stays live via inject]", line.trim().chars().take(80).collect::<String>()));
    }
    if one.plan.len() > 8 {
        out.push(format!("  ... {} more", one.plan.len() - 8));
    }
    out
}

/// gen3 `Unchanged("fleet index cap --apply", why)`: the do-nothing answer, exit 0.
fn unchanged(why: &str) -> CliAnswer {
    CliAnswer::out(0, vec![format!("fleet index cap --apply: already {why}: nothing was written and nobody was told")])
}

/// `fleet index cap ...` (gen3 `serve`): `args` are the words after `fleet index`.
pub fn serve(args: &[String], budget_setting: Option<&Value>, estate: &Estate<'_>) -> CliAnswer {
    let mut args = args.to_vec();
    let mut project = None;
    if let Some(i) = args.iter().position(|a| a == "--project") {
        project = args.get(i + 1).cloned();
        args.drain(i..(i + 2).min(args.len()));
    }
    if args.first().map(String::as_str) != Some("cap") {
        return CliAnswer::refuse(2, "usage: fleet index cap [--budget-lines N] [--apply]".into());
    }
    let rest = &args[1..];
    if let Some((rc, said)) = fleetd_infra::argv::guard_tail("fleet index cap", rest, &["--apply"], &["--budget-lines"], "index cap [--budget-lines N] [--apply]") {
        return if rc == 0 { CliAnswer::out(0, vec![said]) } else { CliAnswer::refuse(rc, said) };
    }
    // gen3 `_budget`: the setting, else the shipped 60; a value that does not read keeps the shipped budget.
    let mut budget = budget_setting.and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str()?.trim().parse().ok())).unwrap_or(INDEX_BUDGET_LINES);
    if let Some(j) = rest.iter().position(|a| a == "--budget-lines") {
        match rest.get(j + 1).and_then(|v| v.trim().parse::<i64>().ok()) {
            Some(n) => budget = n,
            None => return CliAnswer::refuse(2, "fleet index cap: --budget-lines needs an integer".into()),
        }
    }
    let apply = rest.iter().any(|a| a == "--apply");
    let dirs = estate.dirs();
    let caps: Vec<Cap> = dirs.iter().map(|d| cap_one(&d.join("MEMORY.md"), budget, apply, project.as_deref(), estate)).collect();
    let present: Vec<&Cap> = caps.iter().filter(|c| c.exists).collect();
    if present.is_empty() {
        let first = dirs.first().cloned().unwrap_or_else(|| estate.adopted.clone());
        let at = first.join("MEMORY.md");
        if apply {
            return unchanged(&format!("there is no MEMORY.md to cap at {}", at.display()));
        }
        return CliAnswer::out(0, vec![format!("fleet index cap: no MEMORY.md at {}", at.display())]);
    }
    let mut lines: Vec<String> = present.iter().flat_map(|c| report(c, present.len() > 1)).collect();
    let demoted: usize = present.iter().map(|c| c.demoted).sum();
    let over: usize = present.iter().fold(0usize, |acc, c| acc.saturating_add(c.over));
    let plan: usize = present.iter().map(|c| c.plan.len()).sum();
    if over == 0 {
        if apply {
            return unchanged(&format!("MEMORY.md is under its {budget}-line budget"));
        }
        lines.push("fleet index cap: under budget — nothing to demote".into());
        return CliAnswer::out(0, lines);
    }
    if plan == 0 {
        if apply {
            return unchanged("MEMORY.md's overflow is always-class or untyped lines, and none of them is safely demotable");
        }
        lines.push("fleet index cap: over budget but NOTHING safely demotable — the overflow is always-class or untyped lines; run `fleet drain` (v2 upgrade) first so more lines become jit-resolvable".into());
        return CliAnswer::out(0, lines);
    }
    if !apply {
        lines.push("fleet index cap: DRY-RUN (MEMORY.md untouched). Re-run with --apply.".into());
        return CliAnswer::out(0, lines);
    }
    if demoted > 0 {
        let nets: Vec<String> = present.iter().filter_map(|c| c.net.as_ref().map(|n| n.display().to_string())).collect();
        lines.push(format!(
            "fleet index cap: DEMOTED {demoted} line{} across {} index{} (net + receipt at {})",
            if demoted == 1 { "" } else { "s" },
            present.len(),
            if present.len() == 1 { "" } else { "es" },
            if nets.is_empty() { "-".to_owned() } else { nets.join(", ") }
        ));
        return CliAnswer::out(0, lines);
    }
    // --apply planned demotions and wrote none: the lock was not had, or the lines were already gone.
    CliAnswer { rc: 1, lines, notes: vec![format!(
        "fleet index cap: planned {plan} demotion{} but wrote none (the cap lock was not had, or the lines were already gone)",
        if plan == 1 { "" } else { "s" }
    )] }
}

/// The front's answer over the estate at `global` (the fleet's `_global` dir): its settings, its store and its own
/// environment's adopted-dir override.
pub fn answer(global: &Path, args: &[String]) -> CliAnswer {
    let settings = fleetd_store::SettingsDuty::new(global);
    let fold = settings.fold();
    let setting = |key: &str| fold.get("fleet").and_then(|p| p.lookup(key, None)).map(|(v, _)| fleetd_store::settings::val::to_serde(&v));
    let fleet_home = global.parent().unwrap_or(global).to_path_buf();
    let hook_homes = setting("door.hook_homes")
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
        .unwrap_or_default();
    let root = global.to_path_buf();
    // gen3 `load_all(include_retired=False)`, read as gen5's heal door reads it: live and provisional, not expired.
    let entries = move |project: Option<&str>| {
        let now = fleetd_store::time::now();
        fleetd_store::store_model::load_all_rows(&root, project, now)
            .into_iter()
            .filter(|e| matches!(e.status.as_str(), fleetd_store::store_model::STATUS_LIVE | fleetd_store::store_model::STATUS_PROVISIONAL)
                && !fleetd_store::store_model::expired(e, now))
            .collect()
    };
    let adopted = adopted_dir(&fleet_home, &|k| std::env::var(k).ok());
    let estate = Estate { hook_homes, fleet_home, adopted, entries: &entries };
    serve(args, setting(BUDGET_KEY).as_ref(), &estate)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn cap_one_does_not_panic_on_i64_min_budget() {
        let dir = std::env::temp_dir().join(format!("g5indexcapmin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mem = dir.join("MEMORY.md");
        std::fs::write(&mem, "line 1\nline 2\n").unwrap();
        let entries = |_project: Option<&str>| Vec::new();
        let estate = Estate {
            hook_homes: Vec::new(),
            fleet_home: dir.clone(),
            adopted: dir.clone(),
            entries: &entries,
        };
        let cap = cap_one(&mem, i64::MIN, false, None, &estate);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(cap.exists);
        assert_eq!(cap.lines, 2);
        assert!(cap.over >= 2);
    }
}
