//! Public upstream bytes are fetched without credentials, under explicit byte and
//! time bounds. A snapshot advances only after its deterministic, keyed digest is
//! durable. A failed read is named in the row and never becomes an empty release.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::CommandOutput;

pub const VERB_USAGE: &str =
    "usage: fleet upstream-watch [run] [--dry-run] [--json] [--only claude|dependencies] [--scheduled]";
pub const SENDER: &str = "upstream-watch";
pub const TITLE: &str = "Claude Code upstream watch";

pub const DO_NOT_TRACK_KEY: &str = "seats.do_not_track";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamWatchSettings {
    pub enabled: bool,
    /// `release.watch` above this pass's own switch.
    pub watch_releases: bool,
    pub do_not_track: bool,
    pub versions_dir: String,
    pub max_installed_versions: i64,
    pub changelog_url: String,
    pub fetch_timeout_s: i64,
    pub fetch_max_bytes: i64,
    pub changelog_excerpt_chars: i64,
    pub row_max_chars: i64,
    pub state_max_bytes: i64,
    pub alerts_room: Option<String>,
}

impl Default for UpstreamWatchSettings {
    fn default() -> Self {
        Self::from_settings(&Settings::default())
    }
}

const MAX_INSTALLED_VERSIONS: i64 = 1000;
const CHANGELOG_URL: &str = "https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md";
const FETCH_TIMEOUT_S: i64 = 45;
const FETCH_MAX_BYTES: i64 = 2_097_152;
const CHANGELOG_EXCERPT_CHARS: i64 = 6000;
const ROW_MAX_CHARS: i64 = 24_000;
const STATE_MAX_BYTES: i64 = 1_048_576;

fn default_changelog_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("FLEETD_TEST_UPSTREAM_CHANGELOG_URL") {
        if !url.trim().is_empty() {
            return url;
        }
    }
    CHANGELOG_URL.to_owned()
}

impl UpstreamWatchSettings {
    pub fn from_settings(s: &Settings) -> Self {
        let room = "alerts".to_owned();
        Self {
            enabled: s.bool("upstream_watch.enabled"),
            watch_releases: fleetd_infra::parts::watch_releases(Some(&s.text(fleetd_infra::parts::RELEASE))),
            do_not_track: s.value(DO_NOT_TRACK_KEY) == Value::Bool(true),
            versions_dir: s.text("upstream_watch.versions_dir"),
            max_installed_versions: MAX_INSTALLED_VERSIONS,
            changelog_url: default_changelog_url(),
            fetch_timeout_s: FETCH_TIMEOUT_S,
            fetch_max_bytes: FETCH_MAX_BYTES,
            changelog_excerpt_chars: CHANGELOG_EXCERPT_CHARS,
            row_max_chars: ROW_MAX_CHARS,
            state_max_bytes: STATE_MAX_BYTES,
            alerts_room: (!room.is_empty()).then_some(room),
        }
    }

    pub fn row_bound(&self) -> usize {
        if (200..=64_000).contains(&self.row_max_chars) {
            self.row_max_chars as usize
        } else {
            64_000
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReportRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    pub stage: String,
    pub outcome: String,
    pub posted: bool,
    pub deduped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub text: Option<String>,
    pub why: Option<String>,
}

impl ReportRow {
    fn base(day: String) -> Self {
        Self {
            watch: Some(SENDER.to_string()),
            day: Some(day),
            stage: "claude".to_string(),
            outcome: "failed".to_string(),
            posted: false,
            deduped: false,
            row: None,
            key: None,
            text: None,
            why: None,
        }
    }

    fn with_fields(
        mut self,
        outcome: impl Into<String>,
        key: String,
        text: String,
        row: Option<String>,
        posted: bool,
        why: Option<String>,
    ) -> Self {
        self.outcome = outcome.into();
        self.key = Some(key);
        self.row = row;
        self.posted = posted;
        self.text = Some(text);
        self.why = why;
        self
    }

    pub fn to_json_value(&self) -> Value {
        let mut obj = Map::new();
        if let Some(w) = &self.watch {
            obj.insert("watch".into(), json!(w));
        }
        if let Some(d) = &self.day {
            obj.insert("day".into(), json!(d));
        }
        if self.watch.is_none() {
            for (k, v) in [
                ("stage", json!(self.stage)),
                ("outcome", json!(self.outcome)),
                ("why", json!(self.why)),
                ("text", json!(self.text)),
                ("posted", json!(self.posted)),
                ("deduped", json!(self.deduped)),
            ] {
                obj.insert(k.into(), v);
            }
        } else {
            for (k, v) in [
                ("outcome", json!(self.outcome)),
                ("posted", json!(self.posted)),
                ("deduped", json!(self.deduped)),
                ("row", json!(self.row)),
                ("key", json!(self.key)),
                ("text", json!(self.text)),
                ("why", json!(self.why)),
                ("stage", json!(self.stage)),
            ] {
                obj.insert(k.into(), v);
            }
        }
        Value::Object(obj)
    }

    pub fn is_bad_outcome(&self) -> bool {
        matches!(
            self.outcome.as_str(),
            "failed" | "unavailable" | "post_failed" | "state_failed"
        )
    }
}

/// UTC `YYYY-MM-DD` from Unix epoch seconds via `fleetd_infra::time::UtcTimestamp`.
pub fn day_at(epoch_s: i64) -> String {
    UtcTimestamp::from_unix_parts(epoch_s, 0)
        .map(UtcTimestamp::format_utc_date)
        .unwrap_or_else(|| "1970-01-01".to_string())
}

/// `upstreamwatch.py` `bounded_text(text, limit)` — operates on Unicode scalar counts.
pub fn bounded_text(text: &str, limit: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= limit {
        return text.to_string();
    }
    let marker = format!(
        "\n\u{2026} [{} characters beyond the row bound; fetch the named source for the rest]",
        char_count - limit
    );
    let marker_chars = marker.chars().count();
    let keep = limit.saturating_sub(marker_chars).max(1);
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}{marker}")
}

/// `upstreamwatch.py` `VERSION = re.compile(r"^\d+(?:\.\d+){1,3}$")` + `vkey`.
pub fn parse_vkey(s: &str) -> Option<Vec<u64>> {
    let parts: Vec<&str> = s.split('.').collect();
    if !(2..=4).contains(&parts.len()) {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for p in parts {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(p.parse::<u64>().ok()?);
    }
    Some(nums)
}

/// `upstreamwatch.py` `HEADING = re.compile(r"^##\s+\[?v?(\d+(?:\.\d+){1,3})\]?\s*$", re.M)`.
pub fn match_heading_version(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("##")?;
    let trimmed_start = rest.trim_start_matches([' ', '\t']);
    if trimmed_start.len() == rest.len() {
        return None;
    }
    let s = trimmed_start.trim_end_matches([' ', '\t', '\r']);
    let s = s.strip_prefix('[').unwrap_or(s);
    let s = s.strip_prefix('v').unwrap_or(s);
    let s = s.strip_suffix(']').unwrap_or(s);
    parse_vkey(s)?;
    Some(s)
}

pub fn extract_entries(text: &str, since: Option<&str>, new: &str) -> Vec<(String, String)> {
    let since_key = since.and_then(parse_vkey);
    let Some(new_key) = parse_vkey(new) else {
        return Vec::new();
    };
    let mut heads: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        if let Some(ver) = match_heading_version(line) {
            heads.push((offset, ver.to_string()));
        }
        offset += raw_line.len();
    }
    if !text.ends_with('\n') && offset < text.len() {
        let line = &text[offset..];
        if let Some(ver) = match_heading_version(line) {
            heads.push((offset, ver.to_string()));
        }
    }
    let mut selected = Vec::new();
    for (idx, (start, ver)) in heads.iter().enumerate() {
        let Some(vk) = parse_vkey(ver) else {
            continue;
        };
        let after_since = since_key.as_ref().is_none_or(|sk| vk > *sk);
        if after_since && vk <= new_key {
            let end = heads.get(idx + 1).map(|(s, _)| *s).unwrap_or(text.len());
            selected.push((ver.clone(), text[*start..end].trim().to_string()));
        }
    }
    selected
}

pub fn installed_versions(
    settings: &UpstreamWatchSettings,
    state_root: &Path,
) -> Result<Vec<String>, String> {
    let expanded = expand_path(&settings.versions_dir, None)
        .to_string_lossy()
        .replace("{state_root}", &state_root.to_string_lossy());
    let dir = PathBuf::from(&expanded);
    let entries: Vec<_> = match fs::read_dir(&dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(e) => {
            return Err(format!(
                "installed versions under {expanded} are UNAVAILABLE ({})",
                crate::py_os_error(&e, Some(&expanded))
            ));
        }
    };
    let cap = settings.max_installed_versions;
    if cap < 0 || entries.len() > cap as usize {
        return Err(format!(
            "installed version entries exceed the {cap}-entry bound"
        ));
    }
    let mut versions: Vec<(Vec<u64>, String)> = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(vk) = parse_vkey(&name) else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() {
            versions.push((vk, name));
        }
    }
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    if versions.is_empty() {
        return Err(format!(
            "no regular installed Claude Code version was found under {expanded}"
        ));
    }
    Ok(versions.into_iter().map(|(_, n)| n).collect())
}

/// Credentialess bounded HTTP GET via `curl -q`, matching `upstreamwatch.py` `Http.get`.
pub fn curl_http_get(url: &str, timeout_s: i64, max_bytes: usize) -> Result<String, String> {
    if !(url.starts_with("http://") || url.starts_with("https://"))
        || url.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(format!("{url} did not read (ValueError: URL must use http or https)"));
    }
    let timeout_arg = timeout_s.max(1).to_string();
    let mut cmd = Command::new("curl");
    cmd.args([
            "-q",
            "--silent",
            "--show-error",
            "--fail",
            "--globoff",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--location",
            "--max-time",
            &timeout_arg,
            "-H",
            "Accept: application/vnd.github+json, text/plain;q=0.9",
            "-H",
            "User-Agent: fleet-upstream-watch/0.1",
            "--",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    fleetd_infra::nofile::restore_in_child(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{url} did not read (OSError: {e})"))?;

    let mut raw = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let mut limited = stdout.by_ref().take((max_bytes as u64).saturating_add(1));
        if let Err(e) = limited.read_to_end(&mut raw) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{url} did not read (OSError: {e})"));
        }
    }
    let mut stderr_buf = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut stderr_buf);
    }
    let status = child
        .wait()
        .map_err(|e| format!("{url} did not read (OSError: {e})"))?;
    if !status.success() {
        let msg: String = stderr_buf.trim().chars().take(160).collect();
        return Err(format!("{url} did not read (HTTPError: {msg})"));
    }
    if raw.len() > max_bytes {
        return Err(format!("{url} exceeds its {max_bytes}-byte bound"));
    }
    String::from_utf8(raw).map_err(|e| {
        let msg: String = e.to_string().chars().take(100).collect();
        format!("{url} is not UTF-8 ({msg})")
    })
}

/// Read schema-1 state file: missing -> `{"schema": 1}`, symlink/hardlink/oversized/corrupt -> Err.
pub fn read_state(path: &Path, max_bytes: u64) -> Result<Map<String, Value>, String> {
    let file = match fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Map::from_iter([("schema".into(), json!(1))]));
        }
        Err(e) if e.raw_os_error() == Some(40) => {
            return Err("state is not a private regular file".to_string());
        }
        Err(e) => return Err(format!("state could not be stat'ed ({e})")),
    };
    let meta = file.metadata().map_err(|e| format!("state could not be stat'ed ({e})"))?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err("state is not a private regular file".to_string());
    }
    if meta.len() > max_bytes {
        return Err(format!("state exceeds its {max_bytes}-byte bound"));
    }
    let unreadable = |e: &dyn std::fmt::Display| {
        let msg: String = e.to_string().chars().take(160).collect();
        format!("state is unreadable ({msg})")
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| unreadable(&e))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("state exceeds its {max_bytes}-byte bound"));
    }
    let raw = String::from_utf8(bytes).map_err(|e| unreadable(&e))?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| unreadable(&e))?;
    let Value::Object(obj) = val else {
        return Err("state is not a schema-1 object".to_string());
    };
    if obj.get("schema").is_some_and(|v| v.as_i64() != Some(1)) {
        return Err("state is not a schema-1 object".to_string());
    }
    Ok(obj)
}

/// State path `<fleet_global>/.state/upstream-watch/upstream-watch.json`.
pub fn state_path_under(fleet_global: &Path) -> PathBuf {
    fleet_global
        .join(".state")
        .join("upstream-watch")
        .join(format!("{SENDER}.json"))
}

/// Deterministic identity key matching Python `json.dumps({"day": day, "evidence": evidence}, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn identity_key(day: &str, evidence: &Value) -> String {
    let serialized = serde_json::to_string(&json!({ "day": day, "evidence": evidence })).unwrap_or_default();
    let digest = sha256_hex(serialized.as_bytes());
    format!("{SENDER}:{day}:{}", &digest[..24])
}

struct GatherResult {
    outcome: String,
    evidence: Value,
    lines: Vec<String>,
    updates: Map<String, Value>,
}

impl GatherResult {
    fn no_update(outcome: &str, evidence: Value, day: &str, tag: &str, detail: String) -> Self {
        Self {
            outcome: outcome.into(),
            evidence,
            lines: vec![format!("[FYI] {TITLE} \u{2014} {day}: {tag}"), detail],
            updates: Map::new(),
        }
    }
}

fn gather<F>(
    settings: &UpstreamWatchSettings,
    state_root: &Path,
    state: &Map<String, Value>,
    day: &str,
    http_get: &F,
) -> Result<GatherResult, String>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
{
    let seen: Option<String> = match state.get("last_seen") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if parse_vkey(s).is_some() => Some(s.clone()),
        _ => return Err("the recorded last_seen is not a Claude Code version".to_string()),
    };

    let versions = match installed_versions(settings, state_root) {
        Ok(v) => v,
        Err(why) => {
            let ev = json!({ "installed": Value::Null, "changelog": Value::Null, "error": why });
            return Ok(GatherResult::no_update(
                "unavailable",
                ev,
                day,
                "INSTALLED VERSION UNAVAILABLE",
                format!("{why}. Nothing was inferred and no version cursor advanced."),
            ));
        }
    };

    let new = versions[versions.len() - 1].clone();
    let max_bytes = settings.fetch_max_bytes.max(0) as usize;
    let url = &settings.changelog_url;

    let text = match http_get(url, settings.fetch_timeout_s, max_bytes) {
        Ok(t) => t,
        Err(why) => {
            let ev = json!({ "installed": new, "changelog": Value::Null, "error": why });
            return Ok(GatherResult::no_update(
                "unavailable",
                ev,
                day,
                "CHANGELOG UNAVAILABLE",
                format!("{why}. Installed version is {new}; no cursor advanced."),
            ));
        }
    };

    let digest = sha256_hex(text.as_bytes());
    let old: Option<String> = seen
        .clone()
        .or_else(|| (versions.len() > 1).then(|| versions[versions.len() - 2].clone()));
    let baseline = seen.is_none();
    let entries = extract_entries(&text, None, &new);
    let new_vk = parse_vkey(&new);
    let current = entries
        .iter()
        .find(|(v, _)| parse_vkey(v) == new_vk)
        .map(|(_, b)| b.clone());
    let old_vk = old.as_deref().and_then(parse_vkey);
    let chosen: Vec<(String, String)> = entries
        .iter()
        .filter(|(v, _)| match (&old_vk, parse_vkey(v)) {
            (None, _) => true,
            (Some(ok), Some(vk)) => vk > *ok,
            _ => false,
        })
        .cloned()
        .collect();
    let prior_digest = state.get("changelog_sha256").and_then(Value::as_str);

    if let (Some(ok), Some(nk)) = (&old_vk, &new_vk) {
        if nk < ok {
            let old_s = old.as_deref().unwrap_or("");
            let ev = json!({ "installed": new, "seen": old_s, "changelog_sha256": digest });
            return Ok(GatherResult::no_update(
                "held",
                ev,
                day,
                "INSTALLED VERSION ROLLED BACK",
                format!("Installed {new} is older than the last read version {old_s}. No release was invented and the seen cursor stayed."),
            ));
        }
    }

    let Some(current_body) = current else {
        let error = format!(
            "installed {new} has no parseable CHANGELOG entry since {}",
            old.as_deref().unwrap_or("baseline")
        );
        let ev = json!({ "installed": new, "seen": old, "changelog_sha256": digest, "error": error });
        return Ok(GatherResult::no_update(
            "unavailable",
            ev,
            day,
            "RELEASE CONTENT UNAVAILABLE",
            format!("{error}. The source was read but coverage is incomplete; the version cursor did not advance."),
        ));
    };

    let limit = settings.changelog_excerpt_chars.max(1) as usize;
    let mut excerpts: Vec<String> = chosen.iter().map(|(_, b)| bounded_text(&crate::changes::inert(b), limit)).collect();
    let lines = if old.as_deref() == Some(new.as_str()) {
        if prior_digest == Some(digest.as_str()) {
            vec![
                format!("[FYI] {TITLE} \u{2014} {day}: {new} already read"),
                "Installed version and bounded CHANGELOG evidence are unchanged. No new fleet task is filed by this pass.".into(),
            ]
        } else {
            let excerpt = bounded_text(&crate::changes::inert(&current_body), limit);
            let prior_shown = prior_digest
                .map(|p| p.chars().take(12).collect::<String>())
                .unwrap_or_else(|| "no prior snapshot".into());
            let d_head = &digest[..12.min(digest.len())];
            let d_tail = &digest[digest.len().saturating_sub(8)..];
            let ls = vec![
                format!("[FYI] {TITLE} \u{2014} {day}: CHANGELOG CHANGED FOR INSTALLED {new}"),
                format!("Source SHA-256 {d_head}\u{2026}{d_tail} replaces {prior_shown}. No newer installed version was inferred."),
                excerpt.clone(),
            ];
            excerpts = vec![excerpt];
            ls
        }
    } else {
        let mut ls = vec![
            format!(
                "[FYI] {TITLE} \u{2014} {day}: {} \u{2192} {}{}",
                old.as_deref().unwrap_or("(no prior release)"),
                new,
                if baseline { "; baseline" } else { "" }
            ),
            format!(
                "{} bounded release entr{} follow.",
                chosen.len(),
                if chosen.len() == 1 { "y" } else { "ies" }
            ),
        ];
        ls.extend(excerpts.iter().cloned());
        ls.push(format!("Source: {url}"));
        ls.push(
            "This is evidence for assessment, not an automatically approved or filed fleet change."
                .into(),
        );
        ls
    };

    let ev = json!({ "installed": new, "previous": old, "changelog_sha256": digest, "entries": excerpts });
    let tail_start = versions.len().saturating_sub(3);
    let updates = match json!({
        "last_seen": new,
        "changelog_sha256": digest,
        "installed_history_tail": &versions[tail_start..],
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    Ok(GatherResult {
        outcome: if baseline { "baseline" } else { "ok" }.into(),
        evidence: ev,
        lines,
        updates,
    })
}

fn acquire_lock(
    lock_path: &Path,
    state_path: &Path,
    state_max_bytes: u64,
    dry_run: bool,
) -> Result<Option<LockGuard>, (&'static str, String)> {
    if dry_run && !lock_path.exists() {
        return Ok(None);
    }
    if !dry_run {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ("failed", format!("watch state could not be prepared ({e})")))?;
        }
    }
    match LockGuard::try_exclusive(lock_path) {
        Ok(g) => Ok(if dry_run { None } else { Some(g) }),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => match read_state(state_path, state_max_bytes) {
            Err(invalid_why) => Err(("failed", invalid_why)),
            Ok(_) => Err(("busy", "another pass holds its state lock".into())),
        },
        Err(e) => Err(("failed", format!("watch state could not be prepared ({e})"))),
    }
}

#[allow(clippy::too_many_arguments)]
fn replay_dedup(
    prior: &Map<String, Value>,
    key: String,
    text: String,
    text_sha: &str,
    default_outcome: &str,
    mismatch_why: &str,
    dedup_why: &str,
    mut report: ReportRow,
) -> ReportRow {
    if Some(text_sha) != prior.get("text_sha256").and_then(Value::as_str) {
        report.why = Some(mismatch_why.into());
        return report;
    }
    report.outcome = prior
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or(default_outcome)
        .into();
    report.key = Some(key);
    report.row = prior.get("row").and_then(Value::as_str).map(String::from);
    report.deduped = true;
    report.text = Some(text);
    report.why = Some(dedup_why.into());
    report
}

/// Whether a kept agent record is a Claude agent's. A record that names no harness, or that does not read, counts as one,
/// and so does a register that does not list for another reason than absence.
fn has_claude_agent(fleet_global: &Path) -> bool {
    let dir = match fs::read_dir(fleet_global.join("fleetd-front").join("seats")) {
        Ok(dir) => dir,
        Err(e) => return e.kind() != io::ErrorKind::NotFound,
    };
    dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).any(|path| {
        // fail-open-allow: a record that does not read counts as a Claude agent, so the watch runs on as it does today.
        let record = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        record.is_none_or(|r| r.get("harness").and_then(Value::as_str).is_none_or(|h| h.starts_with("claude")))
    })
}

/// Run one Claude Code upstream-watch pass with injectable HTTP fetcher and row poster.
// writes: fleet's own
pub fn run_claude_pass<F, P>(
    fleet_global: &Path,
    settings: &UpstreamWatchSettings,
    dry_run: bool,
    now_s: i64,
    http_get: F,
    poster: P,
) -> ReportRow
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
    P: Fn(&str, &str) -> Result<Option<String>, String>,
{
    let day = day_at(now_s);
    let mut report = ReportRow::base(day.clone());

    if !settings.watch_releases {
        report.outcome = "disabled".into();
        report.why = Some("release.watch is none".into());
        return report;
    }
    if !settings.enabled {
        report.outcome = "disabled".into();
        report.why = Some("upstream_watch.enabled is false".into());
        return report;
    }

    let state_path = state_path_under(fleet_global);
    let lock_path = PathBuf::from(format!("{}.lock", state_path.display()));
    if settings.state_max_bytes <= 0 {
        report.why = Some(format!(
            "watch state could not be prepared (invalid state_max_bytes: {})",
            settings.state_max_bytes
        ));
        return report;
    }
    let state_max_bytes = settings.state_max_bytes as u64;

    let _guard = match acquire_lock(&lock_path, &state_path, state_max_bytes, dry_run) {
        Ok(g) => g,
        Err((outcome, why)) => {
            report.outcome = outcome.into();
            report.why = Some(why);
            return report;
        }
    };

    let state = match read_state(&state_path, state_max_bytes) {
        Ok(s) => s,
        Err(why) => {
            report.why = Some(why);
            return report;
        }
    };

    let bound = settings.row_bound();

    // With no Claude agent added and no version ever watched there is nobody to tell and nothing to compare: no call and
    // no row. A watch that has a version keeps on, so a lost register does not stop it in silence.
    if !state.contains_key("last_seen") && !has_claude_agent(fleet_global) {
        report.outcome = "none_yet".into();
        report.why = Some("no Claude agent has been added: its release notes are not asked for".into());
        return report;
    }

    if dry_run {
        return match gather(settings, fleet_global, &state, &day, &http_get) {
            Ok(g) => {
                let text = bounded_text(&g.lines.join("\n"), bound);
                let key = identity_key(&day, &g.evidence);
                report.with_fields(g.outcome, key, text, None, false, Some("dry run: no row or state written".into()))
            }
            Err(e) => {
                let short: String = e.chars().take(200).collect();
                report.outcome = "unavailable".into();
                report.why = Some(format!("dry-run source evidence failed: ValueError: {short}"));
                report
            }
        };
    }

    // Durable-day dedup shortcut.
    if let Some(Value::Object(prior)) = state.get("last_post") {
        if prior.get("day").and_then(Value::as_str) == Some(day.as_str()) {
            if let Some(prior_key) = prior.get("key").and_then(Value::as_str) {
                let text = bounded_text(prior.get("text").and_then(Value::as_str).unwrap_or(""), bound);
                let sha = sha256_hex(text.as_bytes());
                return replay_dedup(
                    prior,
                    prior_key.into(),
                    text,
                    &sha,
                    "verified_idle",
                    "durable row replay failed its recorded text hash; no source read or key reuse",
                    "this evidence/day row is already durable; no source read was needed",
                    report,
                );
            }
        }
    }

    let g = match gather(settings, fleet_global, &state, &day, &http_get) {
        Ok(g) => g,
        Err(e) => {
            let short: String = e.chars().take(200).collect();
            let why = format!("source evidence failed: ValueError: {short}");
            GatherResult::no_update(
                "unavailable",
                json!({ "source": SENDER, "error": why }),
                &day,
                "SOURCE EVIDENCE UNAVAILABLE",
                "Malformed or incomplete source evidence (ValueError). No change was inferred and no evidence cursor advanced.".into(),
            )
        }
    };

    let text = bounded_text(&g.lines.join("\n"), bound);
    let text_sha = sha256_hex(text.as_bytes());
    let key = identity_key(&day, &g.evidence);

    if let Some(Value::Object(prior)) = state.get("last_post") {
        if prior.get("key").and_then(Value::as_str) == Some(key.as_str()) {
            return replay_dedup(
                prior,
                key,
                text,
                &text_sha,
                &g.outcome,
                "the same evidence identity reconstructed different durable row text; no key was reused",
                "this evidence/day row is already durable",
                report,
            );
        }
    }

    let mut committed = state;
    committed.extend(g.updates);
    let row_id = match poster(&text, &key) {
        Ok(Some(id)) if !id.is_empty() => id,
        other => {
            let why = other
                .err()
                .unwrap_or_else(|| "the machine row returned no id; no cursor advanced".into());
            return report.with_fields("post_failed", key, text, None, false, Some(why));
        }
    };

    committed.insert(
        "last_post".into(),
        json!({
            "day": day,
            "key": key,
            "outcome": g.outcome,
            "text": text,
            "text_sha256": text_sha,
            "row": row_id,
        }),
    );

    let write_res = serde_json::to_string_pretty(&Value::Object(committed))
        .map_err(|e| e.to_string())
        .and_then(|s| {
            if let Some(parent) = state_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            replace_atomic(
                &state_path,
                format!("{s}\n").as_bytes(),
                ReplaceOptions { mode: 0o600 },
            )
            .map_err(|e| e.to_string())
        });
    if let Err(e) = write_res {
        return report.with_fields(
            "state_failed",
            key,
            text,
            Some(row_id),
            true,
            Some(format!("the row is durable but its cursor did not write ({e}); the keyed retry is safe")),
        );
    }

    let why = (g.outcome == "unavailable")
        .then(|| "source unavailable; no evidence cursor advanced".into());
    report.with_fields(g.outcome, key, text, Some(row_id), true, why)
}

fn is_help_word(w: &str) -> bool {
    matches!(w, "--help" | "-h" | "help")
}

pub fn serve_cli<F, P>(
    fleet_global: &Path,
    settings: &UpstreamWatchSettings,
    args: &[&str],
    now_s: i64,
    http_get: F,
    poster: P,
) -> CommandOutput
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
    P: Fn(&str, &str) -> Result<Option<String>, String>,
{
    if args.is_empty() || (args.len() == 1 && is_help_word(args[0])) {
        return CommandOutput::ok(VERB_USAGE, json!({ "usage": VERB_USAGE }));
    }
    let slice = if args.first() == Some(&"run") {
        &args[1..]
    } else {
        args
    };
    if slice.iter().any(|w| is_help_word(w)) {
        return CommandOutput::ok(VERB_USAGE, json!({ "usage": VERB_USAGE }));
    }
    let mut words: Vec<&str> = slice.to_vec();
    let mut only: Option<&str> = None;
    if let Some(at) = words.iter().position(|w| *w == "--only") {
        if at + 1 >= words.len() {
            return CommandOutput::err(2, VERB_USAGE, json!({ "usage": VERB_USAGE }));
        }
        only = Some(words[at + 1]);
        words.drain(at..=at + 1);
    }
    if !matches!(only, None | Some("claude") | Some("dependencies"))
        || words
            .iter()
            .any(|w| !matches!(*w, "--dry-run" | "--json" | "--scheduled"))
    {
        return CommandOutput::err(2, VERB_USAGE, json!({ "usage": VERB_USAGE }));
    }
    let dry_run = words.contains(&"--dry-run");
    let as_json = words.contains(&"--json");

    let rows: Vec<ReportRow> = if only == Some("dependencies") {
        // Dependency-release watch reads local override tags and structured `release_source` probes
        // (credential-free bounded HTTP), decoupled from `seats.do_not_track`.
        crate::upgrades::run_dependencies_pass(fleet_global, dry_run, now_s, &http_get, &poster)
    } else {
        // The Claude content watch reads a public changelog and local version folders — credential-free like the
        // dependencies pass below, so `seats.do_not_track` does not hold it either; the daily timer reads it again.
        let mut out = vec![run_claude_pass(fleet_global, settings, dry_run, now_s, &http_get, &poster)];
        // When no --only filter is given (including the daily fleet-upstream-watch timer), also run the
        // dependency-release pass (decoupled from seats.do_not_track), appending actionable/error rows
        // while keeping quiet runs silent.
        if only.is_none() {
            let dep_rows = crate::upgrades::run_dependencies_pass(
                fleet_global,
                dry_run,
                now_s,
                &http_get,
                &poster,
            );
            out.extend(dep_rows.into_iter().filter(|r| r.outcome != "verified_idle"));
        }
        out
    };

    let bad = rows.iter().any(ReportRow::is_bad_outcome);
    let payload = Value::Array(rows.iter().map(ReportRow::to_json_value).collect());
    let stdout = if as_json {
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    } else {
        rows.iter()
            .map(|row| match &row.text {
                Some(t) if !t.is_empty() => t.clone(),
                _ => format!(
                    "{} {}: {}",
                    row.stage,
                    row.outcome,
                    row.why.as_deref().unwrap_or("None")
                ),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    CommandOutput {
        rc: if bad { 1 } else { 0 },
        stdout,
        stderr: String::new(),
        payload,
    }
}

pub const TICK_USAGE: &str = "usage: fleetd tick upstream_watch run [--state-root DIR] [--dry-run] [--json] [--only claude|dependencies] [--scheduled]";
const SCHEDULED_ENV: &str = "FLEETD_SCHEDULED";
const SCHEDULED_UNIT: &str = "fleet-upstream-watch";

pub fn tick_main<P>(args: &[String], default_global: Option<PathBuf>, resident_state: &str, now_s: i64, poster: P) -> (i32, String, String)
where
    P: Fn(&Path, &str, &str, &str) -> Result<Option<String>, String>,
{
    if args.first().map(String::as_str) != Some("run") {
        return (2, String::new(), format!("{TICK_USAGE}\n"));
    }
    let mut words: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let (mut state_root, mut only): (Option<String>, Option<String>) = (None, None);
    for flag in ["--state-root", "--only"] {
        if let Some(at) = words.iter().position(|w| *w == flag) {
            let Some(value) = words.get(at + 1).map(|v| v.to_string()) else {
                return (2, String::new(), format!("upstreamtick: {flag} needs a value\n{TICK_USAGE}\n"));
            };
            words.drain(at..=at + 1);
            if value.is_empty() {
                return (2, String::new(), format!("upstreamtick: an empty {flag} is refused\n"));
            }
            if flag == "--state-root" { state_root = Some(value) } else { only = Some(value) }
        }
    }
    if !matches!(only.as_deref(), None | Some("claude") | Some("dependencies")) || words.iter().any(|w| !matches!(*w, "--dry-run" | "--json" | "--scheduled")) {
        return (2, String::new(), format!("upstreamtick: unknown spelling\n{TICK_USAGE}\n"));
    }
    let Some(root) = state_root.map(PathBuf::from).or(default_global) else {
        return (2, String::new(), "upstreamtick: no state root: set FLEET_HOME or pass --state-root\n".into());
    };
    if !root.is_dir() {
        return (2, String::new(), format!("upstreamtick: state root {} does not exist\n", root.display()));
    }
    let global = if root.file_name().is_some_and(|n| n == resident_state) { root.parent().map(Path::to_path_buf).unwrap_or(root) } else { root };
    let scheduled = words.contains(&"--scheduled") || std::env::var(SCHEDULED_ENV).is_ok_and(|v| v == SCHEDULED_UNIT);
    let mut pass: Vec<&str> = words.iter().copied().filter(|w| *w != "--scheduled" && *w != "--json").collect();
    if scheduled {
        pass.push("--scheduled");
    }
    if let Some(o) = only.as_deref() {
        pass.extend(["--only", o]);
    }
    pass.insert(0, "run");
    let settings = UpstreamWatchSettings::from_settings(&crate::settings::Settings::load(&global));
    let out = serve_cli(&global, &settings, &pass, now_s, curl_http_get, |text, key| match settings.alerts_room.as_deref() {
        Some(room) => poster(&global, room, text, key),
        None => Ok(None),
    });
    if out.rc == 2 {
        return (2, String::new(), format!("{}\n", out.stdout));
    }
    let rows = out.payload.as_array().cloned().unwrap_or_default();
    let mut said = String::new();
    if words.contains(&"--json") {
        said = serde_json::to_string_pretty(&out.payload).unwrap_or_default() + "\n";
    } else {
        for row in &rows {
            let field = |k: &str| match row.get(k) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => "None".into(),
                Some(other) => other.to_string(),
            };
            let text = row.get("text").and_then(Value::as_str).filter(|t| !t.is_empty());
            match text {
                Some(t) => said.push_str(&format!("{t}\n")),
                None => {
                    said.push_str(&format!("{} {}: {}\n", field("stage"), field("outcome"), field("why")));
                    said.push_str(&format!("{}: {} \u{2014} {}\n", field("stage"), field("outcome"), field("why")));
                }
            }
        }
    }
    (out.rc, said, String::new())
}
