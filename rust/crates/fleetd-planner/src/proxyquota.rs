//! The vendor's own reading is the budget pass's `.state/codex-pool-budget.json` (codexbudget.rs): a row whose state is ok
//! and no window of which is at 100% says the account is allowed. Each proxy `proxywatch.quota_clear_proxies` names
//! (globs over `<global>/seats/codex/instances`) is asked `GET /v0/management/auth-files` (CLIProxyAPI
//! internal/api/handlers/management/auth_files.go: each auth's file `name`, `auth_index`, `unavailable`,
//! `next_retry_after`, `updated_at`); an auth of an allowed file that the proxy still holds unavailable, whose hold the
//! reading postdates, gets `POST /v0/management/reset-quota {"auth_index": ...}` (quota.go ResetQuota). Right after an
//! autoreset CONSUME the spent account's file is cleared on every proxy whatever the older reading says. Each clear is one
//! [FYI] row in `proxywatch.outbox_fyi_room`. The calls go through proxymgmt.rs, the proxyusage meter's own client, with
//! the proxy's own `proxyusage.secret_file`; the key is never logged, and a row names the auth by its index, never by
//! the file (a file name can carry the account's address).

use crate::proxymgmt;
use crate::settings::Settings;
use fleetd_infra::codexreset as core;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// Whether the pass clears a proxy's quota cooldown for an account the vendor's reading says is allowed.
pub const ENABLED: &str = "proxywatch.quota_clear_enabled";
/// Globs over the codex proxy instance names under `INSTANCES_REL` whose cooldowns the pass clears.
pub const PROXIES: &str = "proxywatch.quota_clear_proxies";
/// Where the codex proxy instances live, one folder each with its `config.yaml` and management secret.
pub const INSTANCES_REL: &str = "seats/codex/instances";
const SECRET_FILE: &str = "proxyusage.secret_file";
const TIMEOUT: &str = "proxyusage.timeout_s";
const AUTH_FILES: &str = "/v0/management/auth-files";
const RESET_QUOTA: &str = "/v0/management/reset-quota";
const CONFIG_MAX: u64 = 1 << 20;
const SECRET_MAX: u64 = 4096;

/// One management call on a named proxy: (proxy, method, path, body) -> (status, body).
pub type Call<'a> = dyn Fn(&str, &str, &str, Option<&[u8]>) -> Result<(u16, Vec<u8>), String> + 'a;
/// Whether a held auth's hold is stale: given its file name and when the hold began, the reading's instant (Some(ts)), an
/// autoreset spend (None), or nothing.
type Want<'a> = dyn Fn(&str, Option<f64>) -> Option<Option<f64>> + 'a;

/// One cooldown cleared on one proxy.
#[derive(Clone, Debug, PartialEq)]
pub struct Cleared {
    pub proxy: String,
    pub auth_index: String,
    pub held_until: Option<String>,
    /// Why: the budget reading's instant, or None after an autoreset CONSUME.
    pub reading_ts: Option<f64>,
}

impl Cleared {
    /// The one [FYI] row: the proxy, the auth by index and why, never the file name.
    pub fn text(&self) -> String {
        let why = match self.reading_ts {
            Some(ts) => format!("the vendor's usage reading of {} says the account is allowed", fleetd_infra::time::epoch_ts_f64(ts)),
            None => "a reset credit was just spent on the account".to_owned(),
        };
        format!(
            "[FYI] proxy quota: {} held auth {} in a quota cooldown{}; {why}, so the pass cleared it (POST {RESET_QUOTA})",
            self.proxy,
            self.auth_index,
            self.held_until.as_deref().map_or(String::new(), |u| format!(" until {u}")),
        )
    }

    /// One row per cooldown: the same hold cleared twice is one key.
    pub fn key(&self) -> String {
        format!("proxy-quota-clear:{}:{}:{}", self.proxy, self.auth_index, self.held_until.as_deref().unwrap_or("-"))
    }
}

/// The auth files the vendor's reading says are allowed: state ok, not refused, and no window at 100%.
pub fn allowed_files(rows: &[Value]) -> BTreeSet<String> {
    rows.iter()
        .filter(|r| r.get("state").and_then(Value::as_str) == Some("ok") && r.get("allowed").and_then(Value::as_bool) != Some(false))
        .filter(|r| {
            r.get("windows").and_then(Value::as_array).into_iter().flatten()
                .all(|w| w.get("used_percent").and_then(Value::as_f64).is_some_and(|u| u < core::WEEKLY_EXHAUSTED_PCT))
        })
        .filter_map(|r| r.get("file").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned))
        .collect()
}

/// Ask one proxy for its auths and clear each one `want` names that it holds unavailable. `want(name, updated_at)`
/// answers the reading's instant (Some(ts)) or an autoreset spend (None) that makes the hold stale, or nothing.
fn clear_proxy(proxy: &str, call: &Call<'_>, want: &Want<'_>, lines: &mut Vec<String>) -> Vec<Cleared> {
    let answer = match call(proxy, "GET", AUTH_FILES, None) {
        Ok((200, body)) => body,
        Ok((code, _)) => { lines.push(format!("{proxy}: {AUTH_FILES} answered HTTP {code}")); return Vec::new(); }
        Err(why) => { lines.push(format!("{proxy}: {why}")); return Vec::new(); }
    };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&answer) else {
        lines.push(format!("{proxy}: {AUTH_FILES} is not JSON"));
        return Vec::new();
    };
    let mut out = Vec::new();
    for auth in doc.get("files").and_then(Value::as_array).into_iter().flatten() {
        let text = |k: &str| auth.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(name), Some(index)) = (text("name"), text("auth_index")) else { continue };
        if auth.get("unavailable").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let updated = text("updated_at").and_then(fleetd_infra::time::parse_ts_epoch);
        let Some(reading_ts) = want(name, updated) else { continue };
        let body = fleetd_infra::json::encode(&json!({"auth_index": index})).unwrap_or_default();
        match call(proxy, "POST", RESET_QUOTA, Some(&body)) {
            Ok((200, _)) => out.push(Cleared { proxy: proxy.to_owned(), auth_index: index.to_owned(), held_until: text("next_retry_after").map(str::to_owned), reading_ts }),
            Ok((code, _)) => lines.push(format!("{proxy}: {RESET_QUOTA} for auth {index} answered HTTP {code}")),
            Err(why) => lines.push(format!("{proxy}: {RESET_QUOTA} for auth {index}: {why}")),
        }
    }
    out
}

/// The proxies `proxywatch.quota_clear_proxies` names: instance folders under `INSTANCES_REL` matching a glob, sorted.
pub fn proxies(root: &Path, s: &Settings) -> Vec<String> {
    let globs = s.words(PROXIES);
    let mut out: Vec<String> = std::fs::read_dir(root.join(INSTANCES_REL)).into_iter().flatten().flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && globs.iter().any(|g| fleetd_infra::glob::fnmatch_case(n, g)))
        .collect();
    out.sort();
    out
}

/// The live call: the instance's `config.yaml` port and its own management secret, through proxymgmt.
pub fn live(root: &Path, s: &Settings) -> Box<Call<'static>> {
    let base = root.join(INSTANCES_REL);
    let secret_file = s.text(SECRET_FILE);
    let timeout = fleetd_infra::time::safe_duration_secs(s.number(TIMEOUT).unwrap_or(2.0).clamp(0.1, 60.0));
    Box::new(move |proxy, method, path, body| {
        let dir = base.join(proxy);
        let (raw, _) = fleetd_infra::fs::read_no_follow(&dir.join("config.yaml"), CONFIG_MAX, false).map_err(|e| format!("config unreadable ({e})"))?;
        let port: u16 = proxymgmt::parse_top_scalar(&String::from_utf8_lossy(&raw), "port")?.parse().map_err(|_| "config port is not a port".to_owned())?;
        let secret = proxymgmt::read_secret(&dir, &secret_file, SECRET_MAX)?;
        proxymgmt::call(port, method, path, &secret, body, timeout)
    })
}

/// One pass: with `proxywatch.quota_clear_enabled` on, clear every named proxy's quota cooldown on an auth the budget
/// reading (no older than the reset gate's bound, and newer than the hold) says is allowed, and on `refilled` (the files
/// an autoreset CONSUME just refilled) whatever the reading says. Answers the clears and a line per proxy that would not.
pub fn pass(root: &Path, s: &Settings, now: f64, refilled: &[String], call: &Call<'_>) -> (Vec<Cleared>, Vec<String>) {
    let mut lines = Vec::new();
    if !s.flag(ENABLED) {
        return (Vec::new(), lines);
    }
    let (ts, allowed) = match crate::codexautoreset::read_budget(root) {
        Some((ts, _, rows)) if (0.0..=core::GATE_MAX_AGE_S).contains(&(now - ts)) => (ts, allowed_files(&rows)),
        Some((ts, _, _)) => { lines.push(format!("the codex budget reading is {:.0}s old: only a refilled account is cleared", now - ts)); (ts, BTreeSet::new()) }
        None => (0.0, BTreeSet::new()),
    };
    if allowed.is_empty() && refilled.is_empty() {
        return (Vec::new(), lines);
    }
    // A hold the reading postdates is stale; one set after the reading may be a new wall the reading has not seen yet.
    let want = |name: &str, updated: Option<f64>| -> Option<Option<f64>> {
        if refilled.iter().any(|f| f == name) {
            return Some(None);
        }
        (allowed.contains(name) && updated.is_some_and(|u| u < ts)).then_some(Some(ts))
    };
    let mut cleared = Vec::new();
    for proxy in proxies(root, s) {
        cleared.extend(clear_proxy(&proxy, call, &want, &mut lines));
    }
    (cleared, lines)
}

/// Post each clear once to the FYI room; a key the room already took makes no second row.
pub fn tell(cleared: &[Cleared], room: &str, post: &dyn Fn(&str, &str, &str) -> Result<(), String>) {
    for c in cleared {
        let _ = post(room, &c.text(), &c.key());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(crate) fn proxy_answer(name: &str, index: &str, updated_at: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"files": [
            {"name": name, "auth_index": index, "unavailable": true, "status": "error", "status_message": "quota",
             "next_retry_after": "2026-12-22T00:00:00Z", "updated_at": updated_at},
            {"name": "codex-other.json", "auth_index": "idx-other", "unavailable": false}
        ]})).unwrap()
    }

    #[test]
    fn a_window_at_100_percent_or_a_refused_row_is_not_allowed() {
        let rows = vec![
            json!({"file": "codex-alpha.json", "state": "ok", "allowed": true, "windows": [{"label": "7d", "used_percent": 0.0}]}),
            json!({"file": "codex-beta.json", "state": "ok", "allowed": true, "windows": [{"label": "7d", "used_percent": 100.0}]}),
            json!({"file": "codex-gamma.json", "state": "exhausted", "allowed": false, "windows": [{"label": "5h", "used_percent": 100.0}]}),
        ];
        assert_eq!(allowed_files(&rows), BTreeSet::from(["codex-alpha.json".to_owned()]));
    }

    #[test]
    fn a_hold_set_after_the_reading_is_left_and_a_refilled_file_is_cleared_anyway() {
        let calls = Mutex::new(Vec::new());
        let call = |proxy: &str, method: &str, path: &str, body: Option<&[u8]>| -> Result<(u16, Vec<u8>), String> {
            calls.lock().unwrap().push((proxy.to_owned(), method.to_owned(), path.to_owned(), body.map(|b| String::from_utf8_lossy(b).into_owned())));
            if method == "GET" { Ok((200, proxy_answer("codex-alpha.json", "idx-alpha", "2027-03-01T00:00:00Z"))) } else { Ok((200, b"{}".to_vec())) }
        };
        let mut lines = Vec::new();
        let none = clear_proxy("alpha-codex", &call, &|name, updated| (name == "codex-alpha.json" && updated.is_some_and(|u| u < 1_800_000_000.0)).then_some(Some(1_800_000_000.0)), &mut lines);
        assert!(none.is_empty(), "a hold newer than the reading may be a new wall");
        let got = clear_proxy("alpha-codex", &call, &|name, _| (name == "codex-alpha.json").then_some(None), &mut lines);
        assert_eq!(got.len(), 1);
        assert!(got[0].text().contains("idx-alpha") && !got[0].text().contains("codex-alpha.json"), "{}", got[0].text());
        let posts: Vec<_> = calls.lock().unwrap().iter().filter(|c| c.1 == "POST").cloned().collect();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].3.as_deref(), Some(r#"{"auth_index":"idx-alpha"}"#));
    }
}
