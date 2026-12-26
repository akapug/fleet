//! Console Work page list "Changes you can take out" and its two owner buttons (Take out / Keep).
//!
//! Reads flagged unread landings from `crate::engine_lands::read(&global)` (populated by `fleetd-land`
//! when `dangers_mode = "flag"`), overlays live-vs-not-live release status and the owner's durable KEEP
//! ledger (`<global>/land/veto/kept.jsonl`, append-only JSONL under lock, kept outside dotless `land/*.jsonl`
//! so `engine_lands::read` and `lands::Every::read` never scan it as a landing log), auto-clears landings
//! that another family has read clean after 24 hours (keeping unread, finding-flagged, and live/unknown
//! deletions until KEEP or TAKE OUT), renders ONE unified list ordered deletions/migrations -> money/logins
//! -> guards (newest first within tier), and wires:
//! - `POST /api/owner/land/take-out` -> `fleet land undo <commit> <why>` of exactly that landing
//! - `POST /api/owner/land/keep` -> durable confirmation that removes the landing from the list.

use crate::decisions::DecisionStore;
use crate::engine_lands::{self, STILL_READING};
use crate::owner_reads::{read_json_opt, read_regular, valid_word_token};
use crate::owner_writes::{append_jsonl, e400, e503, now_iso, trim_s, verb_refused, WriteRes};
use crate::press;
use crate::render::{ago_words, esc};
use fleetd_infra::child::capped;
use fleetd_land::kinds::Danger;
use fleetd_land::lands::Land;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

const KEPT_REL: &str = "land/veto/kept.jsonl";
const MAX_KEPT_BYTES: usize = 4 << 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_CAP: usize = 64 * 1024;
/// A flagged landing that another model family has read clean leaves the veto list after 24 hours;
/// one unread (or with a finding), or live (or live-status-unknown) and a deletion, stays until KEEP or TAKE OUT.
const AUTO_CLEAR_MS: u64 = 24 * 3_600 * 1_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Whether a flagged landing has aged off the Work veto list on its own:
/// - Another family has read it clean (`clean_read_at_ms == Some(clean_at)`, no findings),
/// - At least `AUTO_CLEAR_MS` (24 h) have elapsed since `max(land.at_ms, clean_at)`,
/// - AND it is NOT a live (or live-status-unknown, fail-closed) deletion / one-way migration.
fn auto_cleared(land: &Land, status: LiveStatus, is_deletion: bool, now_ms: u64) -> bool {
    if !land.finding_by.is_empty() {
        return false;
    }
    if is_deletion && status != LiveStatus::NotLive {
        return false;
    }
    let Some(clean_at) = land.clean_read_at_ms else {
        return false;
    };
    let since = land.at_ms.max(clean_at);
    now_ms.saturating_sub(since) >= AUTO_CLEAR_MS
}

fn is_hex40(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn kept_path(global: &Path) -> PathBuf {
    global.join(KEPT_REL)
}

fn kept_key(project: &str, commit: &str) -> String {
    format!("{project}:{commit}")
}

fn read_kept_set(global: &Path) -> Result<HashSet<String>, String> {
    let path = kept_path(global);
    let Some(bytes) = read_regular(&path, MAX_KEPT_BYTES)? else {
        return Ok(HashSet::new());
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("{}: invalid UTF-8: {e}", path.display()))?;
    let mut set = HashSet::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|e| format!("{}:{}: malformed JSON: {e}", path.display(), idx + 1))?;
        let Some(project) = val.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("{}:{}: missing project", path.display(), idx + 1));
        };
        let Some(commit) = val.get("commit").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("{}:{}: missing commit", path.display(), idx + 1));
        };
        set.insert(kept_key(project, commit));
    }
    Ok(set)
}

/// Optional per-project live release pointer (`<global>/land/<project>.live.json`) or fleet's own
/// live release manifest (`console_follow::live_release_dir` / current exe's `artifact-manifest.json`).
#[derive(Clone, Debug)]
struct LiveRelease {
    commit: String,
    flipped_at_s: Option<i64>,
}

fn read_live_release(global: &Path, project: &str) -> Option<LiveRelease> {
    let pointer = global.join("land").join(format!("{project}.live.json"));
    if let Ok(Some((Value::Object(doc), _))) = read_json_opt(&pointer, 1 << 20) {
        let commit = doc.get("commit").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_owned();
        let flipped_at_s = doc
            .get("flipped_at")
            .or_else(|| doc.get("minted_at"))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));
        return Some(LiveRelease { commit, flipped_at_s });
    }
    // Fall back to the live release symlink/manifest under the fleet artifact estate
    // (`<global>/artifacts/fleet`, matching `seats_readiness.rs`) or legacy/test estate roots.
    let estates = [
        global.join("artifacts/fleet"),
        global.to_path_buf(),
        global.parent().unwrap_or(global).to_path_buf(),
    ];
    if let Some(dir) = estates.iter().find_map(|e| crate::console_follow::live_release_dir(e)) {
        let manifest = read_json_opt(&dir.join("artifact-manifest.json"), 1 << 20).ok().flatten().map(|(v, _)| v);
        let matches_repo = match (
            project_checkout(global, project),
            manifest.as_ref().and_then(|m| m.get("home_repo")).and_then(Value::as_str),
        ) {
            (Some(checkout), Some(home)) => std::fs::canonicalize(&checkout).ok() == std::fs::canonicalize(home).ok(),
            _ => project == "fleet",
        };
        if !matches_repo {
            return None;
        }
        let commit = manifest
            .as_ref()
            .and_then(|m| m.get("commit"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| dir.file_name().and_then(|n| n.to_str()).map(str::to_owned))?;
        let flipped_at_s = manifest
            .as_ref()
            .and_then(|m| m.get("minted_at"))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .or_else(|| {
                std::fs::metadata(&dir)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
            });
        return Some(LiveRelease { commit, flipped_at_s });
    }
    None
}

fn project_checkout(global: &Path, project: &str) -> Option<PathBuf> {
    let reg = read_json_opt(&global.join("registry.json"), 4 << 20).ok().flatten()?.0;
    let raw = reg.get("projects")?.get(project)?.get("path")?.as_str()?;
    let p = PathBuf::from(raw);
    p.is_dir().then_some(p)
}

fn project_repo(global: &Path, project: &str) -> Option<PathBuf> {
    let store = global.join("land").join(project);
    if store.is_dir() { Some(store) } else { project_checkout(global, project) }
}

/// The subject of the author's own commit, without its `fix(x):` head and task number: what a change is about when
/// its landing names no file.
fn own_subject(global: &Path, project: &str, land: &Land) -> Option<String> {
    // A commit's subject never changes, so git is asked for each once.
    static READ: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
    let tip = land.asked.as_ref().map_or(land.commit.as_str(), |(tip, _)| tip.as_str());
    let held = || READ.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = held().get(tip) {
        return Some(known.clone());
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(project_repo(global, project)?).args(["log", "-1", "--format=%s", tip, "--"]).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let out = capped(&mut cmd, None, GIT_TIMEOUT, GIT_CAP).ok()?;
    if !out.ok() {
        return None;
    }
    let subject = Some(plain_subject(&out.out_text())).filter(|s| !s.is_empty())?;
    let mut read = held();
    if read.len() >= 1000 {
        read.clear();
    }
    read.insert(tip.to_owned(), subject.clone());
    Some(subject)
}

fn plain_subject(subject: &str) -> String {
    let mut s = subject.trim();
    if let Some((head, rest)) = s.split_once(": ") {
        let kind = head.split(['(', '!']).next().unwrap_or("");
        if !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_lowercase()) && (head.len() == kind.len() || head.ends_with([')', '!'])) {
            s = rest;
        }
    }
    let words: Vec<&str> = s.split_whitespace().filter(|w| !w.trim_start_matches('(').starts_with("task/")).collect();
    words.join(" ")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveStatus {
    NotLive,
    Live,
    Unknown,
}

fn landing_live_status(global: &Path, project: &str, landed_all: &[Land], idx: usize, live: Option<&LiveRelease>) -> LiveStatus {
    let Some(live) = live else { return LiveStatus::Unknown };
    let landing = &landed_all[idx];
    let commit = landing.commit.as_str();
    let live_sha = live.commit.as_str();
    if commit == live_sha || (live_sha.len() >= 7 && commit.starts_with(live_sha)) || (commit.len() >= 7 && live_sha.starts_with(commit)) {
        return LiveStatus::Live;
    }
    // Fast path: if live_sha is a landing or parent in this project's own chronological landing log, compare order directly.
    if let Some(live_idx) = landed_all.iter().rposition(|l| l.commit.as_str() == live_sha || (live_sha.len() >= 7 && l.commit.as_str().starts_with(live_sha))) {
        return if idx <= live_idx { LiveStatus::Live } else { LiveStatus::NotLive };
    }
    if landed_all[..=idx].iter().any(|l| l.parent.as_str() == live_sha || (live_sha.len() >= 7 && l.parent.as_str().starts_with(live_sha))) {
        return LiveStatus::NotLive;
    }
    // Fallback: ask git merge-base --is-ancestor in the project's bare store or registered checkout.
    if let Some(repo) = project_repo(global, project) {
        let mut cmd = Command::new("git");
        cmd.args(["-C"]).arg(&repo).args(["merge-base", "--is-ancestor", commit, live_sha]).env("GIT_CONFIG_GLOBAL", "/dev/null");
        if let Ok(out) = capped(&mut cmd, None, GIT_TIMEOUT, GIT_CAP) {
            return match out.code() {
                Some(0) => LiveStatus::Live,
                Some(1) => LiveStatus::NotLive,
                _ => LiveStatus::Unknown,
            };
        }
    }
    LiveStatus::Unknown
}

fn danger_word(d: Danger) -> &'static str {
    match d {
        Danger::Deletes => "deletes",
        Danger::OneWayMigration => "one_way_migration",
        Danger::Money => "money",
        Danger::Login => "logins",
        Danger::Public => "public",
        Danger::Guard => "guard",
        Danger::Door => "door",
        Danger::Asked => "read_first",
    }
}

/// Why the owner sees a change: one clause for each danger.
fn why_clause(d: Danger) -> &'static str {
    match d {
        Danger::Deletes => "it can delete data",
        Danger::OneWayMigration => "it changes stored data in a way that cannot be turned back",
        Danger::Money => "it touches money",
        Danger::Login => "it touches how people sign in",
        Danger::Public => "it changes what the public can see",
        Danger::Guard => "it changes a check that protects you",
        Danger::Door => "it changes this list or how changes get in",
        Danger::Asked => "its author asked for a second look",
    }
}

fn why_sentence(land: &Land) -> String {
    let mut dangers: Vec<Danger> = land.dangers.iter().copied().collect();
    dangers.sort_by_key(|d| d.veto_rank());
    let clauses: Vec<&str> = dangers.into_iter().map(why_clause).collect();
    format!("You see it because {}.", clauses.join(", and "))
}

/// The files a change touched; None when its landing names none.
fn plain_sentence(land: &Land) -> Option<String> {
    let files: Vec<&str> = land
        .paths
        .iter()
        .take(3)
        .map(|p| p.rsplit('/').next().unwrap_or(p.as_str()))
        .collect();
    if files.is_empty() {
        return None;
    }
    let more = if land.paths.len() > 3 { format!(" and {} more", land.paths.len() - 3) } else { String::new() };
    Some(format!("Changed {}{more}.", files.join(", ")))
}

fn read_sentence(land: &Land) -> String {
    if !land.finding_by.is_empty() {
        format!("Another model family read it and found a problem (reported by {}).", land.finding_by.join(", "))
    } else if land.read_by.is_empty() {
        "No other model family has read it yet.".to_owned()
    } else if land.clean_read_at_ms.is_none() {
        format!("Read by {}; it needs a second model family too.", land.read_by.join(", "))
    } else {
        "Another model family has read it and found nothing.".to_owned()
    }
}

fn running_sentence(status: LiveStatus, flipped_at_s: Option<i64>) -> String {
    match status {
        LiveStatus::NotLive => "Not running yet.".to_owned(),
        LiveStatus::Live => flipped_at_s.map_or_else(
            || "Already running.".to_owned(),
            |at| format!("Already running; the last release was {} ago.", ago_words((now_ms() as i64 / 1000 - at).max(0))),
        ),
        LiveStatus::Unknown => "Not known whether it runs already.".to_owned(),
    }
}

/// What a press of Take out does to this change: `fleet land undo` puts a revert on main, so what runs changes with the
/// next release, and data that running code already deleted or moved stays so.
fn take_out_sentence(project: &str, live_state: &str, irreversible: bool) -> String {
    let name = esc(project);
    let mut said = match live_state {
        "not_live" => format!("Take out removes the change from {name}'s code before it starts running."),
        "live" => format!("Take out removes the change from {name}'s code; it stops running with the next release."),
        _ => format!("Take out removes the change from {name}'s code; if it runs already, it stops with the next release."),
    };
    if irreversible {
        match live_state {
            "not_live" => {}
            "live" => said.push_str(" What it has already deleted or converted does not come back."),
            _ => said.push_str(" What it has already deleted or converted, if anything, does not come back."),
        }
    }
    said
}

/// Reads the unified "Landed, yours to veto" document across every project with a landing log.
pub(crate) fn read_list(global: &Path) -> Value {
    read_list_at(global, now_ms())
}

fn read_list_at(global: &Path, now_ms: u64) -> Value {
    let projects = match engine_lands::read(global) {
        Ok(projects) => projects,
        Err((_, why)) if why == STILL_READING => return json!({"state": "reading", "why": why, "items": []}),
        Err((_, why)) => return json!({"state": "unknown", "why": why, "items": []}),
    };
    let kept = match read_kept_set(global) {
        Ok(kept) => kept,
        Err(why) => return json!({"state": "unknown", "why": why, "items": []}),
    };
    struct Row {
        tier: u8,
        at_ms: u64,
        val: Value,
    }
    let mut rows: Vec<Row> = Vec::new();
    for proj in &projects {
        let live = read_live_release(global, &proj.name);
        let landed = &proj.said.landed;
        for (idx, l) in landed.iter().enumerate() {
            if l.out.is_some() || !l.unread || l.dangers.is_empty() {
                continue;
            }
            if kept.contains(&kept_key(&proj.name, l.commit.as_str())) {
                continue;
            }
            let tier = l.dangers.iter().map(|d| d.veto_rank()).min().unwrap_or(2);
            let is_deletion = l.dangers.contains(&Danger::Deletes) || l.dangers.contains(&Danger::OneWayMigration);
            let status = landing_live_status(global, &proj.name, landed, idx, live.as_ref());
            if auto_cleared(l, status, is_deletion, now_ms) {
                continue;
            }
            let live_text = running_sentence(status, live.as_ref().and_then(|r| r.flipped_at_s));
            let files = plain_sentence(l);
            let sentence = own_subject(global, &proj.name, l)
                .or_else(|| files.clone())
                .unwrap_or_else(|| "What it changes did not read; see Details.".to_owned());
            let live_state = match status {
                LiveStatus::NotLive => "not_live",
                LiveStatus::Live => "live",
                LiveStatus::Unknown => "unknown",
            };
            let dangers: Vec<&str> = l.dangers.iter().copied().map(danger_word).collect();
            let short = l.commit.as_str().get(..12).unwrap_or(l.commit.as_str());
            rows.push(Row {
                tier,
                at_ms: l.at_ms,
                val: json!({
                    "project": proj.name,
                    "change": l.change.0,
                    "branch": l.branch,
                    "commit": l.commit.as_str(),
                    "short_commit": short,
                    "author": l.author,
                    "dangers": dangers,
                    "why": why_sentence(l),
                    "irreversible": is_deletion,
                    "sentence": sentence,
                    "files": files,
                    "live_state": live_state,
                    "live_text": live_text,
                    "read_by": l.read_by,
                    "finding_by": l.finding_by,
                    "clean_read_at_ms": l.clean_read_at_ms,
                    "read_text": read_sentence(l),
                    "at_ms": l.at_ms,
                }),
            });
        }
    }
    rows.sort_by(|a, b| a.tier.cmp(&b.tier).then_with(|| b.at_ms.cmp(&a.at_ms)));
    let items: Vec<Value> = rows.into_iter().map(|r| r.val).collect();
    json!({"state": "ok", "count": items.len(), "items": items})
}

const HEADING: &str = "Changes you can take out";
const UNDER_HEADING: &str = "They are already in, and doing nothing keeps them. Keep takes one off this list and changes nothing else. A change leaves this list by itself one day after \
    another model family has read it and found nothing, except one that can delete or convert data and may already run.";
/// So many cards are open; the rest are folded.
const SHOWN: usize = 3;

/// One change as a card: what, why, who and whether it was read, whether it runs, then the two presses.
fn card(item: &Value, multi_project: bool) -> String {
    let text = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("");
    let (project, change, commit, short) = (text("project"), text("change"), text("commit"), text("short_commit"));
    let proj_badge = if multi_project { format!(" <small>{}</small>", esc(project)) } else { String::new() };
    let when = item.get("at_ms").and_then(Value::as_u64).map_or_else(String::new, |at| {
        format!(", {} ago", ago_words((now_ms().saturating_sub(at) / 1000) as i64))
    });
    let irreversible = item.get("irreversible").and_then(Value::as_bool).unwrap_or(true);
    let fixed = json!({"project": project, "commit": commit, "change": change});
    let take_out = format!(
        r#"{}<button class="risky" data-busy="Taking out…">Take out</button>{}"#,
        press::form("/api/owner/land/take-out", &format!("veto-out:{project}:{short}"), &fixed),
        press::END
    );
    let keep = format!(
        r#"{}<button data-busy="Keeping…">Keep</button>{}"#,
        press::form("/api/owner/land/keep", &format!("veto-keep:{project}:{short}"), &fixed),
        press::END
    );
    format!(
        r#"<div class="card seatcard"><p><b>{}</b>{proj_badge}</p><p>{}</p><p>By {}{when}. {} {}</p><p class="sub">{}</p><div class="acts">{take_out}{keep}</div><details><summary>Details</summary><p class="sub">{}<br>Commit <code>{}</code><br>Lane <code>{}</code><br>Change <code>{}</code></p></details></div>"#,
        esc(text("sentence")),
        esc(text("why")),
        esc(text("author")),
        esc(text("read_text")),
        esc(text("live_text")),
        take_out_sentence(project, text("live_state"), irreversible),
        esc(text("files")),
        esc(short),
        esc(text("branch")),
        esc(change),
    )
}

/// Renders the owner's list of changes he can take out, on the Work page.
pub(crate) fn draw_section(facts: &Map<String, Value>, door: Option<&str>) -> String {
    let Some(veto) = facts.get("veto") else { return String::new() };
    let state = veto.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "reading" {
        return format!(r#"<h2>{HEADING}</h2><p class="sub">Reading the list…</p>"#);
    }
    if state != "ok" {
        let why = veto.get("why").and_then(Value::as_str).unwrap_or("the list did not read");
        return format!(r#"<h2>{HEADING}</h2><p class="notice warn">{}</p>"#, esc(why));
    }
    let items = veto.get("items").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if items.is_empty() {
        return String::new();
    }
    // Keep private words off unsigned responses: show only the count when not signed in. One who is signed in and has no
    // presses here reads why (crate::http).
    if door.is_none() {
        // The heading already says how many: the line under it says only what to do.
        let n = items.len();
        let how = facts.get("no_door").and_then(Value::as_str).map_or_else(|| "Sign in to see them.".to_owned(), |why| format!("They are not listed here: {}", esc(why)));
        return format!(r#"<h2>{HEADING} <small>{n}</small></h2><p class="sub">{how}</p>"#);
    }
    let multi_project = items.iter().filter_map(|r| r.get("project").and_then(Value::as_str)).collect::<HashSet<_>>().len() > 1;
    let cards = |some: &[Value]| some.iter().map(|item| card(item, multi_project)).collect::<String>();
    let (shown, rest) = items.split_at(items.len().min(SHOWN));
    let folded = if rest.is_empty() {
        String::new()
    } else {
        format!(r#"<details><summary>{} more</summary><div class="cards">{}</div></details>"#, rest.len(), cards(rest))
    };
    format!(
        r#"<section class="veto-list"><h2>{HEADING} <small>{}</small></h2><p class="sub">{UNDER_HEADING}</p><div class="cards">{}</div>{folded}</section>"#,
        items.len(),
        cards(shown)
    )
}

/// `POST /api/owner/land/keep`: durably records the owner's KEEP confirmation so the item leaves the veto list.
pub(crate) fn post_keep(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let project = trim_s(payload.get("project"));
    let commit = trim_s(payload.get("commit"));
    let change = trim_s(payload.get("change"));
    if project.is_empty() || !valid_word_token(project) {
        return Err(e400("project is required"));
    }
    if !is_hex40(commit) {
        return Err(e400("commit must be a full 40-hex or 64-hex SHA"));
    }
    let path = kept_path(store.global_dir());
    let label = if change.is_empty() { commit[..12].to_owned() } else { change.to_owned() };
    let row = json!({
        "project": project,
        "commit": commit,
        "change": label,
        "by": store.owner_name(),
        "at": now_iso(),
    });
    append_jsonl(&path, &row)?;
    Ok(json!({"ok": true, "said": format!("Kept {label} ({}).", &commit[..12]), "project": project, "commit": commit}))
}

/// `POST /api/owner/land/take-out`: runs `fleet land undo <commit> <why>` of exactly that landing.
pub(crate) fn post_take_out(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let project = trim_s(payload.get("project"));
    let commit = trim_s(payload.get("commit"));
    let change = trim_s(payload.get("change"));
    if project.is_empty() || !valid_word_token(project) {
        return Err(e400("project is required"));
    }
    if !is_hex40(commit) {
        return Err(e400("commit must be a full 40-hex or 64-hex SHA"));
    }
    let why = payload
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .unwrap_or("owner veto from console")
        .to_owned();
    let verb = store.land_verb().ok_or_else(|| verb_refused("Not taken out: this door has no land undo verb bound".into()))?;
    let checkout = project_checkout(store.global_dir(), project);
    let checkout_s = checkout.as_ref().map(|p| p.display().to_string());
    let mut words: Vec<&str> = vec!["land", "undo", commit, &why];
    if let Some(ref dir) = checkout_s {
        words.push("--repo");
        words.push(dir);
    }
    let Some((rc, out)) = verb(&words) else {
        return Err(e503("TAKE OUT did not answer in time; check fleet land heads before pressing twice"));
    };
    if rc != 0 {
        let msg = out.trim();
        let detail = if msg.is_empty() { format!("fleet land undo exited {rc}") } else { msg.to_owned() };
        return Err(verb_refused(format!("Not taken out: {detail}")));
    }
    let label = if change.is_empty() { commit[..12].to_owned() } else { change.to_owned() };
    let said = if out.trim().is_empty() { format!("Took out {label} ({}).", &commit[..12]) } else { out.trim().to_owned() };
    Ok(json!({"ok": true, "said": said, "project": project, "commit": commit}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_land(at_ms: u64, danger: Danger, clean_read_at_ms: Option<u64>, finding: bool) -> Land {
        serde_json::from_value(json!({
            "change": "lane/x",
            "branch": "lane/x",
            "author": "alice",
            "asked": null,
            "commit": "a".repeat(40),
            "parent": "b".repeat(40),
            "at_ms": at_ms,
            "out": null,
            "dangers": [danger],
            "unread": true,
            "paths": ["checks/x.go"],
            "author_family": "claude",
            "read_by": if clean_read_at_ms.is_some() { vec!["codex"] } else { Vec::<&str>::new() },
            "clean_read_at_ms": clean_read_at_ms,
            "finding_by": if finding { vec!["codex"] } else { Vec::<&str>::new() },
        }))
        .unwrap()
    }

    /// danger: lost-data: exact 24h boundary, pre-landing clock start, findings, and live/unknown
    /// deletion retention must never silently drop an unverified or live deletion from the veto list.
    #[test]
    fn auto_cleared_respects_24h_boundary_live_deletions_and_findings() {
        let t0 = 1_700_000_000_000u64;
        let read_at = t0 + 60_000;

        // Guard read clean: stays at 24h - 1ms, leaves at exactly 24h.
        let guard = sample_land(t0, Danger::Guard, Some(read_at), false);
        assert!(!auto_cleared(&guard, LiveStatus::Live, false, read_at + AUTO_CLEAR_MS - 1));
        assert!(auto_cleared(&guard, LiveStatus::Live, false, read_at + AUTO_CLEAR_MS));
        assert!(auto_cleared(&guard, LiveStatus::Unknown, false, read_at + AUTO_CLEAR_MS));

        // Pre-landing read (clean_read_at_ms < land.at_ms): 24h clock runs from land.at_ms.
        let pre_read = sample_land(t0 + 10_000, Danger::Login, Some(t0), false);
        assert!(!auto_cleared(&pre_read, LiveStatus::Live, false, t0 + 10_000 + AUTO_CLEAR_MS - 1));
        assert!(auto_cleared(&pre_read, LiveStatus::Live, false, t0 + 10_000 + AUTO_CLEAR_MS));

        // Finding blocks auto-clear even if clean_read_at_ms were set.
        let with_finding = sample_land(t0, Danger::Guard, Some(read_at), true);
        assert!(!auto_cleared(&with_finding, LiveStatus::NotLive, false, read_at + 10 * AUTO_CLEAR_MS));

        // Unread stays indefinitely.
        let unread = sample_land(t0, Danger::Guard, None, false);
        assert!(!auto_cleared(&unread, LiveStatus::NotLive, false, t0 + 10 * AUTO_CLEAR_MS));

        // Deletion: Live stays, Unknown stays (fail-closed), NotLive leaves after 24h clean read.
        let del = sample_land(t0, Danger::Deletes, Some(read_at), false);
        assert!(!auto_cleared(&del, LiveStatus::Live, true, read_at + 10 * AUTO_CLEAR_MS));
        assert!(!auto_cleared(&del, LiveStatus::Unknown, true, read_at + 10 * AUTO_CLEAR_MS));
        assert!(!auto_cleared(&del, LiveStatus::NotLive, true, read_at + AUTO_CLEAR_MS - 1));
        assert!(auto_cleared(&del, LiveStatus::NotLive, true, read_at + AUTO_CLEAR_MS));
    }
    #[test]
    fn a_visitor_reads_the_count_and_nothing_of_the_change() {
        let facts = json!({"veto": {"state": "ok", "items": [{"sentence": "Changed secret.rs.", "author": "alice", "commit": "a".repeat(40)}]}});
        let html = draw_section(facts.as_object().unwrap(), None);
        assert!(html.contains("<h2>Changes you can take out <small>1</small></h2><p class=\"sub\">Sign in to see them.</p>"), "{html}");
        assert!(!html.contains("secret") && !html.contains("alice") && !html.contains("<form"), "{html}");
    }

    #[test]
    fn a_commit_subject_loses_its_head_and_task_number() {
        assert_eq!(plain_subject("fix(land,console): keep the list short\n"), "keep the list short");
        assert_eq!(plain_subject("Note: task/12 stays readable"), "Note: stays readable");
    }

    /// danger: lost-data: live release resolution must read `<global>/artifacts/fleet`
    /// so flagged deletions report live vs not-live accurately instead of failing to Unknown.
    #[test]
    fn read_live_release_finds_artifacts_fleet_release_link() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("veto-live-rel-{}-{nanos}", std::process::id()));
        let global = root.join("_global");
        let checkout = root.join("fleet-repo");
        let live_sha = "5b0139b37375eaf1883a280565676c76595657d6";
        let rel_dir = global.join("artifacts/fleet/releases").join(live_sha);
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&rel_dir).unwrap();
        std::fs::write(
            rel_dir.join("artifact-manifest.json"),
            json!({
                "commit": live_sha,
                "minted_at": 1_798_204_017,
                "home_repo": checkout.to_str().unwrap(),
            })
            .to_string(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            Path::new("releases").join(live_sha),
            global.join("artifacts/fleet/current"),
        )
        .unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"version": 1, "projects": {"fleet-main": {"path": checkout.to_str().unwrap()}}}).to_string(),
        )
        .unwrap();

        let got = read_live_release(&global, "fleet-main").expect("must resolve artifacts/fleet live release");
        assert_eq!(got.commit, live_sha);
        assert_eq!(got.flipped_at_s, Some(1_798_204_017));
        assert!(read_live_release(&global, "other-project").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
