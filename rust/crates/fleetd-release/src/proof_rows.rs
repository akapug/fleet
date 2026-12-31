//! What the project's room hears of the proofs a release owes ([`crate::proofs`]): one row when one turns from green to red
//! and one when it is green again. Read from the receipts alone, so a proof with no answer (a lost job, a box that is gone)
//! is no red, and keyed by the first version of its kind, so a later pass or the next red version adds no row.

use crate::export::git_cmd;
use crate::proofs::{boot_why, harm1_receipt, harm1_store, load_fleet_settings, BOOT, HARM1, VM_BOOT_DIR};
use fleetd_infra::fs::read_regular;
use serde_json::Value;
use std::fs;
use std::path::Path;

const LISTED: usize = 8;

/// One judged run of a proof: when, of which version, and why it is red.
struct Run {
    at: String,
    sha: String,
    why: Option<String>,
}

/// A row and the key that lets the room take it once.
pub struct Row {
    pub key: String,
    pub text: String,
}

fn receipt(path: &Path) -> Option<Value> {
    serde_json::from_slice(&read_regular(path).ok()?).ok()
}

/// Every release's receipt under `dir`, the newest first; `judged` says when and why it is red, or None for no answer.
fn runs(dir: &Path, file: impl Fn(&str) -> std::path::PathBuf, judged: impl Fn(&Value) -> Option<(String, Option<String>)>) -> Vec<Run> {
    let names = fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
    let mut runs: Vec<Run> = names.filter_map(|name| {
        let sha = name.strip_suffix(".json").unwrap_or(&name).to_owned();
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        let (at, why) = judged(&receipt(&file(&sha))?)?;
        Some(Run { at, sha, why })
    }).collect();
    runs.sort_by(|x, y| (&y.at, &y.sha).cmp(&(&x.at, &x.sha)));
    runs
}

fn boot_runs(global: &Path) -> Vec<Run> {
    let dir = global.join(VM_BOOT_DIR);
    runs(&dir, |sha| dir.join(format!("{sha}.json")), |doc| {
        let at = format!("{:020}", doc["at"].as_u64()?);
        Some((at, (doc["ok"].as_bool() != Some(true)).then(|| boot_why(doc))))
    })
}

fn harm1_runs(store: &str) -> Vec<Run> {
    runs(Path::new(store), |sha| harm1_receipt(store, sha), |doc| {
        let said = |key: &str| doc["payload"][key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
        let why = match doc["payload"]["verdict"].as_str()? {
            "pass" => None,
            "fail" => Some(Some(said("why")).filter(|why| !why.is_empty()).unwrap_or_else(|| format!("wrong allows: {}", said("wrong_allows")))),
            _ => return None,
        };
        Some((doc["written_at"].as_str()?.to_owned(), why))
    })
}

fn short(sha: &str) -> &str {
    &sha[..12]
}

/// The landings on main between the two that touch more than prose, by lane and the seat that wrote it.
fn landings(repo: &Path, good: &str, bad: &str) -> String {
    let range = format!("{good}..{bad}");
    let command = format!("git log --first-parent --oneline {range}");
    let words = ["log", "--first-parent", "--diff-merges=first-parent", "--name-only", "--format=%x01%an%x00%s%x00%B%x00", &range];
    let Ok(ran) = git_cmd(repo, &words, None, &[]) else { return format!("Landings between: {command}") };
    if !ran.ok() { return format!("Landings between: {command}"); }
    let said = ran.out_text();
    let prose = |path: &str| path.ends_with(".md") || path.starts_with("journal/") || path.starts_with("docs/");
    let code: Vec<String> = said.split('\u{1}').filter_map(|one| {
        let mut parts = one.splitn(4, '\0');
        let (name, subject, body, files) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if files.lines().all(|path| path.is_empty() || prose(path)) { return None; }
        let record: Option<Value> = body.lines().rev().find_map(|l| serde_json::from_str(l.strip_prefix("Land-Record: ")?).ok());
        let of = |key: &str| record.as_ref().and_then(|r| r[key].as_str());
        Some(format!("{} ({})", of("change").unwrap_or(subject), of("author").unwrap_or(name)))
    }).collect();
    match code.len() {
        0 => format!("No landing between them touches code ({command})."),
        n if n <= LISTED => format!("Landings between that touch code: {}.", code.join(", ")),
        n => format!("{n} landings between touch code, the newest {LISTED}: {}. All: {command}", code[..LISTED].join(", ")),
    }
}

/// The row one proof owes by its newest runs, if any.
fn row(slug: &str, name: &str, runs: &[Run], repo: &Path) -> Option<Row> {
    let newest = runs.first()?;
    if newest.why.is_none() {
        runs.get(1)?.why.as_ref()?;
        let text = format!("[STATUS] the release proof is green again: {name}. {} passed it.", short(&newest.sha));
        return Some(Row { key: format!("release-proof-green/{slug}/{}", newest.sha), text });
    }
    let reds = runs.iter().take_while(|r| r.why.is_some()).count();
    let first = &runs[reds - 1];
    let why = first.why.as_deref().unwrap_or_default();
    let since = match runs.get(reds) {
        Some(good) => format!("Last good: {}. {}", short(&good.sha), landings(repo, &good.sha, &first.sha)),
        None => "No version that passed it is on file.".to_owned(),
    };
    let text = format!("[ACT] a release proof turned red: {name}. First bad: {}, its receipt: \"{why}\". {since}", short(&first.sha));
    Some(Row { key: format!("release-proof-red/{slug}/{}", first.sha), text })
}

/// The rows the receipts on file owe the room now. `repo` holds the versions' commits.
pub fn owed(global: &Path, repo: &Path, now_secs: u64) -> Vec<Row> {
    let harm1 = load_fleet_settings(global, now_secs).map(|cfg| harm1_runs(&harm1_store(&cfg, global))).unwrap_or_default();
    [row("boot", BOOT, &boot_runs(global), repo), row("harm1", HARM1, &harm1, repo)].into_iter().flatten().collect()
}

/// A walk can finish after another release took its place. Deliver each red receipt,
/// not just the current one. A retry after losing the write uses the same page key.
pub fn tell_walks(global: &Path, mut page: impl FnMut(&str, &str, &str) -> Result<(), String>) -> Result<usize, String> {
    use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
    let dir = global.join(crate::proofs::STATE_DIR);
    let mut sent = 0;
    let mut failed = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let name = entry.file_name();
        let Some(sha) = name.to_str().and_then(|n| n.strip_prefix("walks-")).and_then(|n| n.strip_suffix(".json")) else { continue };
        if !fleetd_infra::crypto::is_lower_hex(sha, 40) { continue; }
        let Some(mut doc) = receipt(&entry.path()) else { continue };
        if doc["release"] != sha || doc["ok"] != false || !doc["told"].is_null() { continue; }
        let (Some(author), Some(error), Some(log)) = (doc["author"].as_str(), doc["error"].as_str(), doc["log"].as_str()) else { continue };
        let key = format!("release-walks/{sha}");
        let body = format!("Live {sha}: Linux pack, stop and Remove it: {error}. Log: {log}");
        if let Err(e) = page(author, &crate::releaselag::render_page(&key, author, &body), &key) {
            failed.push(format!("{key} to {author}: {e}"));
            continue;
        }
        doc["told"] = doc["author"].clone();
        replace_atomic(&entry.path(), doc.to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
        sent += 1;
    }
    if failed.is_empty() { Ok(sent) } else { Err(failed.join("; ")) }
}
