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
        .unwrap_or_else(|| u64::try_from(fleetd_infra::settings_read::fleet_default_i64(key)).unwrap_or(DAY));
    let ttl = seconds("judge.visibility_private_ttl_s").min(DAY);
    let cadence = VISIBILITY_REFRESH_S.min(ttl / 2);
    let deadline = Deadline::after(Duration::from_secs(VISIBILITY_DEADLINE_S)).ok_or("invalid deadline")?;
    let state = fab.join("_global/.state");
    create_private_dirs(&state).map_err(|_| "cannot create visibility state directory")?;
    let _lock = LockGuard::try_exclusive(&state.join("repo-visibility.lock")).map_err(|_| "visibility lock unavailable")?;
    let now = UtcTimestamp::now().ok_or("no UTC clock")?.as_unix_f64();
    refresh_at(&state.join(name), now, cadence as f64, deadline, api)
}

pub(super) fn valid_slug(slug: &str) -> bool {
    let Some((owner, repo)) = slug.split_once('/') else { return false };
    !owner.is_empty() && owner.len() <= 39 && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !matches!(repo, "" | "." | "..") && repo.len() <= 100
        && repo.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

const GH_MISSING: &str = "gh is not installed (not found on PATH)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApiError {
    NotFound,
    Failed,
}

/// Beside the cache: GitHub refused the hub's gh sign-in and has not answered well since. The resident says so.
const REFUSED_FILE: &str = "github-signin-refused.json";

/// What one gh call tells of the hub's sign-in. A 401, or gh saying it has none, writes the record and only an answer
/// takes it away; every other failure says nothing. Nothing here fails the call it listens to.
pub fn heard(env: &[(String, String)], answered: bool, err: &[u8]) {
    heard_at(env, fleetd_infra::account::own_home().as_deref(), answered, err);
}

/// `heard` for the account whose home is `home`. gh takes a token from the environment, else reads `GH_CONFIG_DIR`,
/// `XDG_CONFIG_HOME/gh` or `HOME/.config/gh`: a caller led anywhere but the account's own folder speaks of another sign-in.
// writes: fleet's own
fn heard_at(env: &[(String, String)], home: Option<&Path>, answered: bool, err: &[u8]) {
    let var = |key: &str| env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        .or_else(|| std::env::var_os(key).map(|v| v.to_string_lossy().into_owned()));
    let set = |key: &str| var(key).filter(|v| !v.is_empty());
    let Some(home) = home else { return };
    if ["GH_TOKEN", "GITHUB_TOKEN", "GH_CONFIG_DIR"].iter().any(|key| set(key).is_some())
        || set("XDG_CONFIG_HOME").is_some_and(|dir| Path::new(&dir) != home.join(".config"))
        || set("HOME").is_none_or(|dir| Path::new(&dir) != home)
    {
        return;
    }
    let said = String::from_utf8_lossy(err);
    let refused = !answered && (said.contains("HTTP 401") || said.contains("gh auth login"));
    let Some(fab) = (answered || refused).then(|| fleetd_infra::fabhome::fab_home_in(&var)).flatten() else { return };
    let state = fab.join("_global/.state");
    let path = state.join(REFUSED_FILE);
    if answered {
        let _ = std::fs::remove_file(path);
        return;
    }
    let Some(now) = UtcTimestamp::now() else { return };
    let doc = json!({"since": now.as_unix_f64() as u64, "host": "github.com", "why": "GitHub refused the gh sign-in (HTTP 401), or gh has none"});
    // The first refusal dates the episode: a record that stands is left as it is.
    if create_private_dirs(&state).is_ok() {
        let _ = replace_atomic_checked(&path, doc.to_string().as_bytes(), ReplaceOptions { mode: 0o600 }, || {
            if path.exists() { Err(io::Error::other("already recorded")) } else { Ok(()) }
        });
    }
}

/// Since when the sign-in reads refused: Ok(None) with no record; Err for one that does not read, which proves neither.
pub fn refused_since(fab_home: &Path) -> Result<Option<u64>, String> {
    let Some((_, doc)) = read(&fab_home.join("_global/.state").join(REFUSED_FILE))? else { return Ok(None) };
    doc["since"].as_u64().map(Some).ok_or_else(|| "the sign-in record names no time".into())
}

fn api(endpoint: &str, timeout: Duration) -> Result<Value, ApiError> {
    api_with_env(endpoint, &[], timeout)
}

pub(super) fn api_with_env(endpoint: &str, env: &[(String, String)], timeout: Duration) -> Result<Value, ApiError> {
    let mut cmd = Command::new("gh");
    cmd.env("GH_NO_UPDATE_NOTIFIER", "1").env("GH_PROMPT_DISABLED", "1")
        .args(["api", "--hostname", "github.com", endpoint]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let cap = if endpoint.starts_with("user/repos?") { 4 << 20 } else { 64 << 10 };
    let result = match fleetd_infra::child::capped(&mut cmd, None, timeout, cap) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ApiError::NotFound),
        Err(_) => return Err(ApiError::Failed),
    };
    heard(env, result.ok(), &result.err);
    if !result.ok() || result.out.len() >= cap { return Err(ApiError::Failed); }
    decode_strict(&result.out).map_err(|_| ApiError::Failed)
}

/// Bounded live exact-slug REST check (`gh api --hostname github.com repos/<owner>/<repo>`).
/// Rejects redirects / renamed slugs (`full_name` must match `slug` or one of its `others` case-insensitively) and
/// requires `visibility` and `private` to agree. Returns `Ok(true)` for private, `Ok(false)` for public.
pub fn live_exact_slug(slug: &str, others: &[String], env: &[(String, String)], timeout: Duration) -> Result<bool, String> {
    if !valid_slug(slug) {
        return Err("invalid GitHub slug".into());
    }
    let reply = match api_with_env(&format!("repos/{slug}"), env, timeout) {
        Ok(v) => v,
        Err(ApiError::NotFound) => return Err(GH_MISSING.to_owned()),
        Err(ApiError::Failed) => return Err("gh api repos check failed".to_owned()),
    };
    let Some((_, vis)) = answer(&reply).filter(|(s, _)| s.eq_ignore_ascii_case(slug) || others.iter().any(|o| o.eq_ignore_ascii_case(s))) else {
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
fn owned(deadline: Deadline, get: &mut impl FnMut(&str, Duration) -> Result<Value, ApiError>) -> Result<BTreeMap<String, &'static str>, ApiError> {
    let mut all = BTreeMap::new();
    for page in 1..=MAX_PAGES {
        let endpoint = format!("user/repos?affiliation=owner&per_page=100&page={page}");
        if deadline.is_expired() { return Err(ApiError::Failed); }
        let response = get(&endpoint, deadline.remaining())?;
        let rows = response.as_array().ok_or(ApiError::Failed)?;
        if rows.len() > 100 { return Err(ApiError::Failed); }
        for row in rows {
            let (slug, visibility) = answer(row).ok_or(ApiError::Failed)?;
            if all.insert(slug.to_ascii_lowercase(), visibility).is_some() { return Err(ApiError::Failed); }
        }
        if deadline.is_expired() { return Err(ApiError::Failed); }
        if rows.len() < 100 { return Ok(all); }
    }
    Err(ApiError::Failed)
}

fn record(row: &mut Value, visibility: &str, now: f64) {
    if row["visibility"] == "public" { return; }
    if !row.is_object() { *row = json!({}); }
    row["visibility"] = visibility.into();
    row["why"] = Value::Null;
    row["checked_at"] = now.into();
}

fn refresh_at(path: &Path, now: f64, cadence: f64, deadline: Deadline, mut get: impl FnMut(&str, Duration) -> Result<Value, ApiError>) -> Result<(), String> {
    let (before, mut doc) = match read(path).map_err(|_| "unreadable visibility file")? {
        Some((bytes, doc)) => (Some(bytes), doc),
        None => (None, json!({"version":1,"repos":{}})),
    };
    if doc["version"] != 1 { return Err("unsupported visibility version".into()); }
    if timestamp(&doc["owner_checked_at"], now).is_some_and(|at| now - at < cadence) { return Ok(()); }
    let repos = doc.get_mut("repos").and_then(Value::as_object_mut).ok_or("missing repos table")?;
    let listing = match owned(deadline, &mut get) {
        Ok(listing) => listing,
        Err(ApiError::NotFound) => return Err(GH_MISSING.to_owned()),
        Err(ApiError::Failed) => return Err("owner listing incomplete; cache unchanged".into()),
    };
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
        let reply = get(&format!("repos/{slug}"), timeout).ok().filter(|_| !deadline.is_expired());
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
        assert!(owned(deadline, &mut |_, _| Ok(json!([repo(1), {}]))).is_err());
        assert!(owned(deadline, &mut |_, _| Ok(json!([repo(1), repo(1)]))).is_err());
        let mut pages = 0;
        assert!(owned(deadline, &mut |_, _| {
            pages += 1;
            Ok(Value::Array((0..100).map(|i| repo(pages * 100 + i)).collect()))
        }).is_err());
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
                if endpoint.starts_with("user/repos?") { return Ok(json!([])); }
                assert!(timeout <= Duration::from_secs(5));
                assert!(seen.insert(endpoint.to_owned()));
                Err(ApiError::Failed)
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
            if endpoint.starts_with("user/repos?") { return Ok(json!([])); }
            fs::write(&path, public).unwrap();
            Ok(json!({"full_name":&endpoint[6..],"visibility":"private","private":true}))
        }).unwrap_err().contains("changed during refresh"));
        assert_eq!(fs::read_to_string(&path).unwrap(), public);
        // Missing gh surfaces a clear binary-missing reason from refresh_at as well.
        assert!(refresh_at(&path, now + 86_400.0, 43_200.0, deadline, |_, _| Err(ApiError::NotFound))
            .unwrap_err()
            .contains("gh is not installed"));
        fs::remove_dir_all(dir).unwrap();
    }

    // danger: refusal: only the account's own sign-in, refused or absent, writes the record; nothing else writes or takes it.
    #[test]
    fn only_a_401_records_and_only_an_answer_clears() {
        let dir = std::env::temp_dir().join(format!("signin-heard-{}", std::process::id()));
        let home = dir.join("home");
        // An empty value is an unset one, so the runner's own variables do not decide the test.
        let env = |extra: &[(&str, &str)]| -> Vec<(String, String)> {
            let base = [("FAB_HOME", dir.display().to_string()), ("HOME", home.display().to_string()), ("GH_TOKEN", String::new()),
                ("GITHUB_TOKEN", String::new()), ("GH_CONFIG_DIR", String::new()), ("XDG_CONFIG_HOME", String::new())];
            base.into_iter().map(|(k, v)| (k.to_owned(), v))
                .chain(extra.iter().map(|&(k, v)| (k.to_owned(), v.to_owned()))).collect()
        };
        let hear = |extra: &[(&str, &str)], answered: bool, err: &[u8]| heard_at(&env(extra), Some(&home), answered, err);
        let elsewhere = dir.join("seat").display().to_string();
        let others: [&[u8]; 6] = [b"", b"gh: Not Found (HTTP 404)", b"gh: Forbidden (HTTP 403)",
            b"HTTP 429: rate limit", b"HTTP 502: Bad Gateway", b"error connecting to api.github.com"];
        let not_ours: [(&str, &str); 3] = [("GH_TOKEN", "a-seat's-own"), ("HOME", &elsewhere), ("XDG_CONFIG_HOME", &elsewhere)];
        let hear_nothing = || {
            others.iter().for_each(|err| hear(&[], false, err));
            not_ours.iter().for_each(|&own| hear(&[own], false, b"gh: Bad credentials (HTTP 401)"));
        };
        hear_nothing();
        assert_eq!(refused_since(&dir), Ok(None));
        for refusal in [&b"gh: Bad credentials (HTTP 401)"[..], b"To get started with GitHub CLI, please run:  gh auth login"] {
            hear(&[("XDG_CONFIG_HOME", &home.join(".config").display().to_string())], false, refusal);
            let since = refused_since(&dir).unwrap();
            assert!(since.is_some());
            hear_nothing();
            not_ours.iter().for_each(|&own| hear(&[own], true, b""));
            assert_eq!(refused_since(&dir), Ok(since));
            hear(&[], true, b"");
            assert_eq!(refused_since(&dir), Ok(None));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_gh_binary_names_missing_gh_instead_of_generic_failure() {
        let env = [("PATH".to_owned(), "/nonexistent-empty-path-16565".to_owned())];
        let err = live_exact_slug("owner/repo", &[], &env, Duration::from_secs(2))
            .expect_err("missing gh must fail closed");
        assert!(
            err.contains("gh is not installed"),
            "missing gh must name missing binary, got: {err}"
        );
    }
}
