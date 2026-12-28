//! Scheduled registry pass: discover owned repositories, then check due cache entries the listing missed.
//! Hooks share the file reader, expiry rule, and bounded exact-slug live check, never the owner-listing refresh.

use crate::settings::{catalog::Catalog, products::Product, val};
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic_checked, LockGuard, ReplaceOptions};
use fleetd_infra::json::decode_strict;
use fleetd_infra::time::{Deadline, UtcTimestamp};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const DAY: u64 = 86_400;
const MAX_PAGES: usize = 100;
/// Cadence (seconds) between visibility cache refreshes.
const VISIBILITY_REFRESH_S: u64 = 43_200;
/// Overall deadline (seconds) for one visibility refresh pass.
const VISIBILITY_DEADLINE_S: u64 = 120;

fn timestamp(value: &Value, now: f64) -> Option<f64> {
    value.as_f64().filter(|&t| t > 0.0 && t <= now)
}

/// Only a successful check, never an attempt or a file timestamp, can extend private evidence.
pub fn fresh_private(row: &Value, now: f64, ttl: Option<u64>) -> bool {
    let lifetime = ttl.unwrap_or(DAY).min(DAY) as f64;
    row["visibility"] == "private" && timestamp(&row["checked_at"], now).is_some_and(|at| now - at < lifetime)
}

/// Keep the original bytes for the writer's compare-before-replace. A missing file is not a broken one.
pub fn read(path: &Path) -> Result<Option<(Vec<u8>, Value)>, String> {
    let bytes = match read_regular(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc = decode_strict(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((bytes, doc)))
}

pub(super) fn refresh(global: &Path, fab: &Path) -> Result<(), String> {
    let settings = Product::fleet(global, Some(fab), Catalog::shipped_fleet_arc());
    let setting = settings.lookup_host_authority("judge.visibility_cache").map_err(|_| "invalid visibility setting")?;
    let Some(name) = setting.as_str().filter(|s| !s.is_empty()) else { return Ok(()) };
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return Err("expected a visibility filename under the fab state directory".into());
    }
    let seconds = |key| settings.lookup(key, None).and_then(|(v, _)| val::as_i64(&v))
        .and_then(|n| u64::try_from(n).ok())
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_u64(key));
    let ttl = seconds("judge.visibility_private_ttl_s").min(DAY);
    let cadence = VISIBILITY_REFRESH_S.min(ttl / 2);
    let deadline = Deadline::after(Duration::from_secs(VISIBILITY_DEADLINE_S)).ok_or("invalid deadline")?;
    let state = fab.join("_global/.state");
    create_private_dirs(&state).map_err(|_| "cannot create visibility state directory")?;
    let _lock = LockGuard::try_exclusive(&state.join("repo-visibility.lock")).map_err(|_| "visibility lock unavailable")?;
    let now = UtcTimestamp::now().ok_or("no UTC clock")?.as_unix_f64();
    refresh_at(&state.join(name), now, cadence as f64, deadline, api)
}

fn valid_slug(slug: &str) -> bool {
    let Some((owner, repo)) = slug.split_once('/') else { return false };
    !owner.is_empty() && owner.len() <= 39 && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !matches!(repo, "" | "." | "..") && repo.len() <= 100
        && repo.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn api(endpoint: &str, timeout: Duration) -> Option<Value> {
    api_with_env(endpoint, &[], timeout)
}

fn api_with_env(endpoint: &str, env: &[(String, String)], timeout: Duration) -> Option<Value> {
    let mut cmd = Command::new("gh");
    cmd.env("GH_NO_UPDATE_NOTIFIER", "1").env("GH_PROMPT_DISABLED", "1")
        .args(["api", "--hostname", "github.com", endpoint]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let cap = if endpoint.starts_with("user/repos?") { 4 << 20 } else { 64 << 10 };
    let result = fleetd_infra::child::capped(&mut cmd, None, timeout, cap).ok()?;
    if !result.ok() || result.out.len() >= cap { return None; }
    decode_strict(&result.out).ok()
}

/// Bounded live exact-slug REST check (`gh api --hostname github.com repos/<owner>/<repo>`).
/// Rejects redirects / renamed slugs (`full_name` must match `slug` case-insensitively) and
/// requires `visibility` and `private` to agree. Returns `Ok(true)` for private, `Ok(false)` for public.
pub fn live_exact_slug(slug: &str, env: &[(String, String)], timeout: Duration) -> Result<bool, String> {
    if !valid_slug(slug) {
        return Err("invalid GitHub slug".into());
    }
    let reply = api_with_env(&format!("repos/{slug}"), env, timeout)
        .ok_or_else(|| "gh api repos check failed".to_owned())?;
    let Some((_, vis)) = answer(&reply).filter(|(s, _)| s.eq_ignore_ascii_case(slug)) else {
        return Err("gh api repos gave mismatched or invalid visibility".to_owned());
    };
    Ok(vis == "private")
}

fn answer(repo: &Value) -> Option<(&str, &'static str)> {
    let slug = repo["full_name"].as_str().filter(|s| valid_slug(s))?;
    match (repo["visibility"].as_str()?, repo["private"].as_bool()?) {
        ("public", false) => Some((slug, "public")),
        ("private", true) => Some((slug, "private")),
        _ => None,
    }
}

/// A full page is never proof of the end. Require the short final page, including an empty page
/// for exact multiples of 100. Duplicate slugs can mean the page boundary moved during the read.
fn owned(deadline: Deadline, get: &mut impl FnMut(&str, Duration) -> Option<Value>) -> Option<BTreeMap<String, &'static str>> {
    let mut all = BTreeMap::new();
    for page in 1..=MAX_PAGES {
        let endpoint = format!("user/repos?affiliation=owner&per_page=100&page={page}");
        if deadline.is_expired() { return None; }
        let response = get(&endpoint, deadline.remaining())?;
        let rows = response.as_array()?;
        if rows.len() > 100 { return None; }
        for row in rows {
            let (slug, visibility) = answer(row)?;
            if all.insert(slug.to_ascii_lowercase(), visibility).is_some() { return None; }
        }
        if deadline.is_expired() { return None; }
        if rows.len() < 100 { return Some(all); }
    }
    None
}

fn record(row: &mut Value, visibility: &str, now: f64) {
    if row["visibility"] == "public" { return; }
    if !row.is_object() { *row = json!({}); }
    row["visibility"] = visibility.into();
    row["why"] = Value::Null;
    row["checked_at"] = now.into();
}

fn refresh_at(path: &Path, now: f64, cadence: f64, deadline: Deadline, mut get: impl FnMut(&str, Duration) -> Option<Value>) -> Result<(), String> {
    let (before, mut doc) = match read(path).map_err(|_| "unreadable visibility file")? {
        Some((bytes, doc)) => (Some(bytes), doc),
        None => (None, json!({"version":1,"repos":{}})),
    };
    if doc["version"] != 1 { return Err("unsupported visibility version".into()); }
    if timestamp(&doc["owner_checked_at"], now).is_some_and(|at| now - at < cadence) { return Ok(()); }
    let repos = doc.get_mut("repos").and_then(Value::as_object_mut).ok_or("missing repos table")?;
    let listing = owned(deadline, &mut get).ok_or("owner listing incomplete; cache unchanged")?;
    let mut seen = BTreeSet::new();
    let mut due = Vec::new();
    for (slug, row) in repos.iter_mut() {
        let key = slug.to_ascii_lowercase();
        if let Some(&visibility) = listing.get(&key) {
            record(row, visibility, now);
            seen.insert(key);
        } else if matches!(row["visibility"].as_str(), Some("private" | "unknown")) && valid_slug(slug) {
            let last = timestamp(&row["attempted_at"], now).into_iter()
                .chain(timestamp(&row["checked_at"], now)).fold(0.0, f64::max);
            if last == 0.0 || now - last >= cadence { due.push((last, slug, row)); }
        }
    }
    // Oldest attempt first. A failed check advances the retry clock only; a redirect proves nothing.
    due.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut failed = due.len();
    for (_, slug, row) in due {
        let timeout = deadline.remaining().min(Duration::from_secs(5));
        if timeout.is_zero() { break; }
        let reply = get(&format!("repos/{slug}"), timeout).filter(|_| !deadline.is_expired());
        if let Some((_, visibility)) = reply.as_ref().and_then(answer).filter(|(s, _)| s.eq_ignore_ascii_case(slug)) {
            record(row, visibility, now);
            failed -= 1;
        } else {
            row["attempted_at"] = now.into();
        }
    }
    for (slug, visibility) in listing {
        if !seen.contains(&slug) { record(repos.entry(slug).or_insert(Value::Null), visibility, now); }
    }
    doc["owner_checked_at"] = now.into();
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    replace_atomic_checked(path, &bytes, ReplaceOptions { mode: 0o600 }, || {
        match (read_regular(path), before) {
            (Ok(current), Some(old)) if current == old => Ok(()),
            (Err(e), None) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(io::Error::other("visibility changed during refresh")),
        }
    }).map_err(|e| e.to_string())?;
    if failed > 0 { return Err(format!("{failed} forge checks failed or timed out; prior evidence not renewed")); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn visibility_listing_rejects_malformed_repeated_and_unterminated_pages() {
        let deadline = Deadline::after(Duration::from_secs(10)).unwrap();
        let repo = |n| json!({"full_name":format!("owner/r{n}"),"visibility":"private","private":true});
        assert!(owned(deadline, &mut |_, _| Some(json!([repo(1), {}]))).is_none());
        assert!(owned(deadline, &mut |_, _| Some(json!([repo(1), repo(1)]))).is_none());
        let mut pages = 0;
        assert!(owned(deadline, &mut |_, _| {
            pages += 1;
            Some(Value::Array((0..100).map(|i| repo(pages * 100 + i)).collect()))
        }).is_none());
        assert_eq!(pages, MAX_PAGES);
    }

    #[test]
    fn visibility_attempts_are_bounded_and_do_not_extend_privacy() {
        let now = 100.0 * DAY as f64 + 0.25;
        let row = json!({"visibility":"private", "checked_at":now});
        assert!(fresh_private(&row, now + 86_399.99, None));
        assert!(!fresh_private(&row, now + 86_400.0, Some(2 * DAY)));
        assert!(!fresh_private(&row, now + 3600.0, Some(3600)));
        let dir = std::env::temp_dir().join(format!("visibility-budget-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("cache.json");
        let mut doc = json!({"version":1, "repos":{}});
        for i in 0..91 { doc["repos"][format!("a/{i}")] = row.clone(); }
        fs::write(&path, doc.to_string()).unwrap();
        let mut seen = BTreeSet::new();
        let deadline = Deadline::after(Duration::from_secs(10)).unwrap();
        for hour in 0..24 {
            let result = refresh_at(&path, now + 3600.0 * f64::from(hour), 43_200.0, deadline, |endpoint, timeout| {
                if endpoint.starts_with("user/repos?") { return Some(json!([])); }
                assert!(timeout <= Duration::from_secs(5));
                assert!(seen.insert(endpoint.to_owned()));
                None
            });
            assert_eq!(result.is_err(), hour == 12);
        }
        assert_eq!(seen.len(), 91);
        let (_, after) = read(&path).unwrap().unwrap();
        assert!(after["repos"].as_object().unwrap().values().all(|r| !fresh_private(r, now + 86_400.0, None)));
        let expired = Deadline::after(Duration::ZERO).unwrap();
        assert!(refresh_at(&path, now + 86_400.0, 43_200.0, expired, |_, _| panic!("past deadline")).is_err());
        // A competing public observation must survive a late private result.
        let public = r#"{"version":1,"repos":{"a/0":{"visibility":"public"}}}"#;
        assert!(refresh_at(&path, now + 86_400.0, 43_200.0, deadline, |endpoint, _| {
            if endpoint.starts_with("user/repos?") { return Some(json!([])); }
            fs::write(&path, public).unwrap();
            Some(json!({"full_name":&endpoint[6..],"visibility":"private","private":true}))
        }).unwrap_err().contains("changed during refresh"));
        assert_eq!(fs::read_to_string(&path).unwrap(), public);
        fs::remove_dir_all(dir).unwrap();
    }
}
