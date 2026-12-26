//! THE PASS (`Pass`, mounted as `timer:pass:agy-usage`): first `autoswitch.agy_usage_first_s` after mount, then every
//! `autoswitch.agy_usage_poll_s`, written atomically (0600) as `{v, at, bucket, accounts: [...]}` plus `history`.
//! An account that did not read keeps its row with `why` and no number. `autoswitch.agy_enabled` off writes nothing.
//! No token or vault file is ever opened here.

use crate::autoswitch::agy::{self, Account};
use crate::autoswitch::rule::Reading;
use crate::pools::{self, Pool};
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const RECORD_V: u64 = 1;
/// The most of one CLI answer kept: a few buckets or an Orca account list, well under 4 MiB.
const OUT_MAX: usize = 4 << 20;
/// The usage window the account pools pace (the bucket is the weekly one).
pub(crate) const WEEK_MIN: f64 = 7.0 * 24.0 * 60.0;
/// The 5-hour quota window in minutes.
pub(crate) const FIVE_HOUR_MIN: f64 = 5.0 * 60.0;
/// The third-party (Claude/GPT) weekly bucket ID on Antigravity accounts.
pub const THIRD_PARTY_WEEKLY_BUCKET: &str = "3p-weekly";
/// The third-party (Claude/GPT) 5-hour bucket ID on Antigravity accounts.
pub const THIRD_PARTY_FIVE_HOUR_BUCKET: &str = "3p-5h";
/// Secondary buckets kept beside the primary `gemini-weekly` record in `agy-usage.json`.
pub const EXTRA_BUCKETS: [&str; 2] = [THIRD_PARTY_WEEKLY_BUCKET, THIRD_PARTY_FIVE_HOUR_BUCKET];

/// Read a named bucket's record from `agy-usage.json`: the top-level document when `bucket` matches
/// `doc["bucket"]` (e.g. `"gemini-weekly"`), else the sibling record under `doc["buckets"][bucket]`
/// (e.g. `"3p-weekly"` or `"3p-5h"`), carrying the same `{v, at, bucket, accounts, history}` shape.
pub fn bucket_doc<'a>(doc: &'a Value, bucket: &str) -> Option<&'a Value> {
    if doc["bucket"].as_str() == Some(bucket) {
        return Some(doc);
    }
    doc.get("buckets").and_then(|b| b.get(bucket)).filter(|v| v.is_object())
}

/// The pass's external read (crate::autoswitch::agy::ExecFn), shareable across the clock thread.
pub type Exec = Arc<dyn Fn(&[String], &[(String, String)], &Path, f64) -> Result<String, String> + Send + Sync>;

/// The pass's line in duty 5's book.
pub const PASS_DOC: &str = "the agy account meter's pass: Orca managed Antigravity accounts (orca account list --json) or \
                            legacy autoswitch.agy_accounts (agy usage --json), written as the agy usage record the \
                            antigravity account pools read";

/// One Antigravity account managed by Orca (`orca account list --json` / `orca account list --agent antigravity --json`).
/// Always keyed by Orca's opaque account ID (`id`), never by email alone; never opens the encrypted vault.
#[derive(Clone, Debug, PartialEq)]
pub struct OrcaAccount {
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    pub active: bool,
    /// The login's one-way digest (credhomes::login_digest of Orca's email): the key a capacity.promised_resets word
    /// naming the login joins its member by, the login itself never written.
    pub login_digest: Option<String>,
}

/// One per-account usage reading parsed from Orca's `rateLimits.antigravityAccounts` (or active `rateLimits.antigravity`).
#[derive(Clone, Debug, PartialEq)]
pub struct OrcaReading {
    pub remaining: f64,
    pub resets_at: Option<f64>,
    pub five_hour: Option<f64>,
    pub five_resets_at: Option<f64>,
    pub group: Option<String>,
    pub updated_at: Option<f64>,
}

impl OrcaReading {
    /// Convert into the switch rule's [`Reading`] shape (used % from remaining fraction; 5h as session).
    pub fn to_reading(&self) -> Reading {
        Reading {
            percent: Some(100.0 * (1.0 - self.remaining)),
            remaining: Some(self.remaining),
            resets_at: self.resets_at,
            session_percent: self.five_hour.map(|f| 100.0 * (1.0 - f)),
            session_resets_at: self.five_resets_at,
            ..Reading::default()
        }
    }
}

/// Result of listing managed Antigravity accounts through Orca.
#[derive(Clone, Debug, PartialEq)]
pub struct OrcaListing {
    pub accounts: Vec<OrcaAccount>,
    pub active_id: Option<String>,
    /// Per-account readings keyed by Orca account ID (`account.id`).
    pub readings: BTreeMap<String, Result<OrcaReading, String>>,
}

pub fn record_path(root: &Path, s: &Settings) -> PathBuf {
    root.join(".state").join(s.text("autoswitch.agy_usage_record"))
}

fn safe_duration(secs: f64, min: f64, max: f64, fallback: f64) -> std::time::Duration {
    let clamped = if secs.is_finite() { secs.clamp(min, max) } else { fallback };
    fleetd_infra::time::safe_duration_secs(clamped)
}

fn epoch_ms(v: Option<&Value>) -> Option<f64> {
    let at = v.and_then(Value::as_f64).filter(|f| f.is_finite())?;
    Some(if at > 1e11 { at / 1000.0 } else { at })
}

fn user_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

pub fn exec_bounded(argv: &[String], env: &[(String, String)], cwd: &Path, timeout_s: f64) -> Result<String, String> {
    let (program, args) = argv.split_first().ok_or("no argv")?;
    let said = argv.join(" ");
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).current_dir(cwd);
    for (k, v) in env {
        if v.is_empty() {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }
    let bound = safe_duration(timeout_s, 0.0, 3600.0, 30.0);
    let got = fleetd_infra::child::capped(&mut cmd, None, bound, OUT_MAX)
        .map_err(|e| format!("{said} did not run ({e})"))?;
    match got.status {
        None => Err(format!("{said} passed its {}s bound (autoswitch.agy_usage_timeout_s)", bound.as_secs_f64())),
        Some(st) if !st.success() => {
            let code = st.code().map_or_else(|| "on a signal".into(), |c| c.to_string());
            let detail = [got.err_text(), got.out_text()]
                .into_iter()
                .find_map(|s| {
                    s.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(fleetd_seats::agy_signin::sanitize_refusal)
                })
                .filter(|s| !s.is_empty());
            match detail {
                Some(msg) => Err(format!("{said} exited {code}: {msg}")),
                None => Err(format!("{said} exited {code}")),
            }
        }
        Some(_) => Ok(got.out_text()),
    }
}

/// Parse `autoswitch.agy_orca_accounts` entries: `<id>` or `<name>=<id>`. Emails (`@` in the id part) are rejected
/// so the setting never keys on email alone.
pub fn parse_orca_configured(words: &[String]) -> Vec<(Option<String>, String)> {
    words
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (alias, id) = match trimmed.split_once('=') {
                Some((a, i)) => (Some(a.trim().to_owned()).filter(|s| !s.is_empty()), i.trim()),
                None => (None, trimmed),
            };
            if id.is_empty() || id.contains('@') {
                return None;
            }
            Some((alias, id.to_owned()))
        })
        .collect()
}

/// Parse one Orca `rateLimits` block (`rateLimits.antigravityAccounts[*].rateLimits` or `rateLimits.antigravity`)
/// for `bucket` (e.g. `"gemini-weekly"`).
pub fn parse_orca_ratelimits(rl: &Value, bucket: &str) -> Result<OrcaReading, String> {
    if !rl.is_object() {
        return Err("orca carried no rateLimits object".into());
    }
    if let Some(err) = rl["error"].as_str().filter(|e| !e.trim().is_empty()) {
        return Err(format!("orca antigravity error: {err}"));
    }
    if matches!(rl["status"].as_str(), Some("error" | "unavailable")) {
        return Err(format!("orca antigravity status {}", rl["status"].as_str().unwrap_or("?")));
    }
    let updated_at = epoch_ms(rl.get("updatedAt"));
    let buckets = rl["buckets"].as_array().ok_or("orca rateLimits named no buckets")?;
    let weekly = buckets
        .iter()
        .find(|b| b["id"].as_str() == Some(bucket))
        .ok_or_else(|| format!("orca rateLimits named no bucket {bucket}"))?;
    let used = weekly["usedPercent"]
        .as_f64()
        .filter(|u| u.is_finite() && (0.0..=100.0).contains(u))
        .ok_or_else(|| format!("orca bucket {bucket} has no valid usedPercent"))?;
    let remaining = ((100.0 - used) / 100.0).clamp(0.0, 1.0);
    let resets_at = epoch_ms(weekly.get("resetsAt"));
    let group = weekly["group"].as_str().filter(|g| !g.is_empty()).map(str::to_owned);
    let five_bucket = buckets.iter().find(|b| {
        let same_group = group.as_deref().is_none_or(|g| b["group"].as_str() == Some(g));
        same_group
            && b["id"].as_str() != Some(bucket)
            && (b["windowMinutes"].as_f64() == Some(300.0)
                || b["id"].as_str().is_some_and(|id| id.ends_with("-5h")))
    });
    let five_hour = five_bucket
        .and_then(|b| b["usedPercent"].as_f64())
        .filter(|u| u.is_finite() && (0.0..=100.0).contains(u))
        .map(|u| ((100.0 - u) / 100.0).clamp(0.0, 1.0));
    let five_resets_at = five_bucket.and_then(|b| epoch_ms(b.get("resetsAt")));
    Ok(OrcaReading { remaining, resets_at, five_hour, five_resets_at, group, updated_at })
}

/// Parse an `orca account list --json` OR `orca account list --agent antigravity --json` response.
pub fn parse_orca_list(doc: &Value, configured: &[String], bucket: &str) -> Result<OrcaListing, String> {
    if doc.get("ok") == Some(&Value::Bool(false)) {
        let why = doc["error"].as_str().or_else(|| doc["error"]["message"].as_str()).unwrap_or("orca returned ok=false");
        return Err(format!("orca account list refused: {why}"));
    }
    let result = doc.get("result").filter(|v| v.is_object()).ok_or("orca account list carried no result block")?;
    let agy_block = result.get("antigravity").filter(|v| v.is_object()).unwrap_or(result);
    let raw_accounts = agy_block
        .get("accounts")
        .and_then(Value::as_array)
        .ok_or("orca account list carried no antigravity accounts")?;
    let active_id = agy_block
        .get("selectedAccountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| agy_block.get("activeAccountId").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(str::to_owned);

    // Collect per-account rateLimits from result.rateLimits.antigravityAccounts (plus active rateLimits.antigravity).
    let mut readings: BTreeMap<String, Result<OrcaReading, String>> = BTreeMap::new();
    if let Some(rl_root) = result.get("rateLimits").filter(|v| v.is_object()) {
        if let Some(arr) = rl_root.get("antigravityAccounts").and_then(Value::as_array) {
            for entry in arr {
                let Some(id) = entry["accountId"].as_str().filter(|s| !s.is_empty()) else { continue };
                readings.insert(id.to_owned(), parse_orca_ratelimits(&entry["rateLimits"], bucket));
            }
        }
        if let Some(active_rl) = rl_root.get("antigravity").filter(|v| v.is_object()) {
            let meta_id = active_rl
                .pointer("/usageMetadata/account/id")
                .and_then(Value::as_str)
                .or_else(|| active_rl.pointer("/usageMetadata/readingAccount/accountId").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| active_id.clone());
            if let Some(id) = meta_id {
                readings.entry(id).or_insert_with(|| parse_orca_ratelimits(active_rl, bucket));
            }
        }
    }

    let by_id: BTreeMap<&str, &Value> = raw_accounts
        .iter()
        .filter_map(|a| Some((a["id"].as_str().filter(|s| !s.is_empty())?, a)))
        .collect();

    let cfg = parse_orca_configured(configured);
    let mut accounts = Vec::new();
    if cfg.is_empty() {
        for raw in raw_accounts {
            let Some(id) = raw["id"].as_str().filter(|s| !s.is_empty()) else { continue };
            let login = raw["email"].as_str().filter(|s| !s.is_empty());
            accounts.push(OrcaAccount {
                id: id.to_owned(),
                name: id.to_owned(),
                email: login.map(crate::orcaread::mask_identity),
                active: active_id.as_deref() == Some(id),
                login_digest: login.map(crate::credhomes::login_digest),
            });
        }
    } else {
        for (alias, id) in cfg {
            let name = alias.unwrap_or_else(|| id.clone());
            if let Some(raw) = by_id.get(id.as_str()) {
                let login = raw["email"].as_str().filter(|s| !s.is_empty());
                accounts.push(OrcaAccount {
                    id: id.clone(),
                    name,
                    email: login.map(crate::orcaread::mask_identity),
                    active: active_id.as_deref() == Some(id.as_str()),
                    login_digest: login.map(crate::credhomes::login_digest),
                });
            } else {
                accounts.push(OrcaAccount { id: id.clone(), name, email: None, active: false, login_digest: None });
                readings.entry(id.clone()).or_insert_with(|| Err(format!("orca account id {id} not listed by orca account list")));
            }
        }
    }

    Ok(OrcaListing { accounts, active_id, readings })
}

/// Run `orca account list --json` (falling back to `orca account list --agent antigravity --json` if needed) via `exec`,
/// returning both the raw JSON document and the parsed `OrcaListing` for `bucket` so sibling buckets reuse the same read.
fn orca_list_with_doc(exec: &agy::ExecFn, orca_exe: &str, timeout_s: f64, configured: &[String], bucket: &str) -> Result<(Value, OrcaListing), String> {
    let exe = if orca_exe.trim().is_empty() { "orca" } else { orca_exe.trim() };
    let cwd = user_home();
    let full_argv = [exe.to_owned(), "account".into(), "list".into(), "--json".into()];
    let first = exec(&full_argv, &[], &cwd, timeout_s)
        .and_then(|out| serde_json::from_str::<Value>(&out).map_err(|_| "orca account list printed no JSON".to_owned()))
        .and_then(|doc| parse_orca_list(&doc, configured, bucket).map(|listing| (doc, listing)));
    if first.is_ok() {
        return first;
    }
    let scoped_argv = [exe.to_owned(), "account".into(), "list".into(), "--agent".into(), "antigravity".into(), "--json".into()];
    exec(&scoped_argv, &[], &cwd, timeout_s)
        .and_then(|out| serde_json::from_str::<Value>(&out).map_err(|_| "orca account list --agent antigravity printed no JSON".to_owned()))
        .and_then(|doc| parse_orca_list(&doc, configured, bucket).map(|listing| (doc, listing)))
        .or(first)
}

/// Run `orca account list --json` (falling back to `orca account list --agent antigravity --json` if needed) via `exec`.
/// Never opens `~/.config/orca/antigravity-accounts/vault`.
pub fn orca_list(exec: &agy::ExecFn, orca_exe: &str, timeout_s: f64, configured: &[String], bucket: &str) -> Result<OrcaListing, String> {
    orca_list_with_doc(exec, orca_exe, timeout_s, configured, bucket).map(|(_, listing)| listing)
}

/// Select an Antigravity account in Orca by its Orca account ID (`orca account select --agent antigravity --account <id> --json`).
/// Never accepts an email address; never reads the vault.
pub fn orca_select(exec: &agy::ExecFn, orca_exe: &str, account_id: &str, timeout_s: f64) -> Result<(), String> {
    let id = account_id.trim();
    if id.is_empty() || id.contains('@') {
        return Err(format!("orca account select requires an Orca account id (never an email), got {account_id:?}"));
    }
    let exe = if orca_exe.trim().is_empty() { "orca" } else { orca_exe.trim() };
    let cwd = user_home();
    let argv = [
        exe.to_owned(),
        "account".into(),
        "select".into(),
        "--agent".into(),
        "antigravity".into(),
        "--account".into(),
        id.to_owned(),
        "--json".into(),
    ];
    let out = exec(&argv, &[], &cwd, timeout_s)?;
    if let Ok(doc) = serde_json::from_str::<Value>(&out) {
        if doc.get("ok") == Some(&Value::Bool(false)) {
            let why = doc["error"].as_str().or_else(|| doc["error"]["message"].as_str()).unwrap_or("orca returned ok=false");
            return Err(format!("orca account select refused: {why}"));
        }
    }
    Ok(())
}

fn home_reading(doc: &Value, bucket: &str, now: f64) -> Result<OrcaReading, String> {
    let r = agy::parse_usage(doc, bucket)?;
    let (group, five) = agy::bucket_group(doc, bucket);
    let is_five = bucket.ends_with("-5h");
    Ok(OrcaReading {
        remaining: r.remaining.unwrap_or_default(),
        resets_at: r.resets_at,
        five_hour: if is_five { None } else { five },
        five_resets_at: if is_five { None } else { r.session_resets_at },
        group,
        updated_at: Some(now),
    })
}

fn row_for_bucket(bucket: &str, a: &Account, got: &Result<Value, String>, now: f64) -> Value {
    let mut out = json!({"name": a.name, "ambient": a.home().is_none(), "why": null});
    reading_into(&mut out, &got.as_ref().map_err(Clone::clone).and_then(|doc| home_reading(doc, bucket, now)));
    if let Some(row) = out.as_object_mut() {
        row.remove("read_at");
    }
    out
}

/// A reading's fields in its record row: its numbers and `read_at`, when the reader read it (this pass for a home's
/// `agy usage --json`, Orca's own `updatedAt` for Orca's), or why none.
fn reading_into(out: &mut Value, got: &Result<OrcaReading, String>) {
    match got {
        Ok(r) => {
            out["remaining"] = json!(r.remaining);
            out["resets_at"] = json!(r.resets_at);
            out["five_hour"] = json!(r.five_hour);
            out["five_resets_at"] = json!(r.five_resets_at);
            out["group"] = json!(r.group);
            out["read_at"] = json!(r.updated_at);
        }
        Err(why) => out["why"] = json!(why),
    }
}

/// Why Orca's reading of `a` is past `bound` (`autoswitch.agy_usage_max_age_s`) at `now`, or None while it is
/// current or names no read time. Orca re-reads only the active Antigravity account, so an inactive account's
/// reading is as old as the last time it was active.
pub fn orca_old(a: &OrcaAccount, r: &OrcaReading, now: f64, bound: f64) -> Option<String> {
    let age = now - r.updated_at?;
    (age > bound).then(|| if a.active {
        format!("Orca last read it {:.1}h ago, past autoswitch.agy_usage_max_age_s {}s", age / 3600.0, bound as i64)
    } else {
        format!("Orca last read it {:.1}h ago; Orca does not re-read an inactive Antigravity account", age / 3600.0)
    })
}

/// What a reading says of WHICH login it is, at any later read: its weekly reset instant, fixed until it passes. Its
/// fraction and its 5-hour reset move with use and with the clock (an untouched bucket resets 5 hours from the read), so two
/// reads of one login differ in them.
pub(crate) fn weekly_identity(r: &Reading) -> Option<Identity> {
    Some(Identity { five_reset: None, remaining: None, ..identity_from_reading(r, None)? })
}

/// What the pass knows of one Orca account's row beyond Orca's own reading: the home that re-read it, or why its
/// reading is old.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowNote {
    pub source: Option<String>,
    pub why: Option<String>,
}

/// One Orca-managed account's row in `agy-usage.json`: keyed by `account_id`, preserving `five_resets_at` and Orca's read
/// time; a reading past `bound` keeps its numbers and says why (`note`, else `orca_old`).
fn orca_row(a: &OrcaAccount, got: &Result<OrcaReading, String>, note: Option<&RowNote>, now: f64, bound: f64) -> Value {
    let mut out = json!({
        "name": a.name,
        "account_id": a.id,
        "ambient": a.active,
        "why": null,
    });
    if let Some(digest) = &a.login_digest {
        out["login_digest"] = json!(digest);
    }
    reading_into(&mut out, got);
    if let Some(source) = note.and_then(|n| n.source.as_ref()) {
        out["source"] = json!(source);
    }
    if let Some(why) = note.and_then(|n| n.why.clone()).or_else(|| got.as_ref().ok().and_then(|r| orca_old(a, r, now, bound))) {
        out["why"] = json!(why);
    }
    out
}

fn contains_word_ascii(haystack: &str, needle: &str) -> bool {
    let b = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || b.len() < n.len() {
        return false;
    }
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let i = start + pos;
        let left_ok = i == 0 || !is_word(b[i - 1]);
        let right_ok = i + n.len() == b.len() || !is_word(b[i + n.len()]);
        if left_ok && right_ok {
            return true;
        }
        start = i + 1;
    }
    false
}

/// Whether a failed `agy usage --json` answer is a rate-limit / quota-exhausted refusal rather than a missed read.
fn is_quota_limit_refusal(text: &str) -> bool {
    if crate::orcaread::is_rate_limit(text) {
        return true;
    }
    let l = text.to_ascii_lowercase();
    contains_word_ascii(&l, "429")
        || l.contains("resource_exhausted")
        || l.contains("resource exhausted")
        || l.contains("limit reached")
        || l.contains("quota exceeded")
        || l.contains("quota exhausted")
        || l.contains("rate limit")
        || l.contains("rate_limit")
        || l.contains("rate-limit")
        || l.contains("too many requests")
}

/// An exhausted reading constructed directly from a 429 / limit-reached refusal, stamped at `now` so a prior full
/// reading never hides a wall, preserving any known future `resets_at` (parsed from the error, kept home row, or Orca).
fn exhausted_limit_reading(kept: Option<&Value>, a: &OrcaAccount, home: &str, old: &OrcaReading, err: &str, now: f64) -> OrcaReading {
    let future = |t: Option<f64>| t.filter(|t| t.is_finite() && *t > now);
    let source = format!("agy usage --json ({home})");
    let kept_row = kept.and_then(|doc| {
        doc["accounts"].as_array()?.iter().find(|r| {
            r["account_id"].as_str() == Some(a.id.as_str()) && r["source"].as_str() == Some(source.as_str())
        })
    });
    let resets_at = fleetd_seats::health::wall_of(err, now, None)
        .or_else(|| future(kept_row.and_then(|r| r["resets_at"].as_f64())))
        .or_else(|| future(old.resets_at));
    let group = old.group.clone().or_else(|| kept_row.and_then(|r| r["group"].as_str().map(str::to_owned)));
    OrcaReading {
        remaining: 0.0,
        resets_at,
        five_hour: Some(0.0),
        five_resets_at: None,
        group,
        updated_at: Some(now),
    }
}

/// A home read is current for `autoswitch.agy_usage_max_age_s`, as Orca's own reading is: `kept` (the record this
/// meter last wrote, and how long past `now` the answer must stay current) answers for the account while its row is
/// that home's own read and stays inside the bound that long; otherwise the vendor CLI runs again. The meter, which
/// writes the record, asks for its next pass (`autoswitch.agy_usage_poll_s`), so its row never ages past the bound
/// between passes; the switch asks for none.
pub fn reread_old(exec: &agy::ExecFn, s: &Settings, kept: Option<(&Value, f64)>, listing: &mut OrcaListing, now: f64) -> BTreeMap<String, RowNote> {
    let mut empty = BTreeMap::new();
    reread_old_with_extras(exec, s, kept, listing, &mut empty, now).0
}

fn carry_extra_shared_home(
    ebucket: &str,
    elisting: &mut OrcaListing,
    a: &OrcaAccount,
    home_name: &str,
    other_name: &str,
    why: &str,
    now: f64,
) -> RowNote {
    let Some(Ok(eold)) = elisting.readings.get(&a.id).cloned() else {
        return RowNote { source: None, why: Some(format!("{why}; {}", other_login(home_name, other_name))) };
    };
    let age_h = eold.updated_at.map_or(0.0, |at| (now - at) / 3600.0);
    let shared_source = format!(
        "{SHARED_HOME_NOTE_PREFIX}{age_h:.1}h ago: its home {home_name} holds {other_name}{SHARED_HOME_NOTE_SUFFIX}"
    );
    if ebucket.ends_with("-5h") {
        if eold.resets_at.is_some_and(|at| at <= now) {
            let level = OrcaReading {
                remaining: REFILLED_FIVE_HOUR,
                resets_at: None,
                five_hour: None,
                five_resets_at: None,
                updated_at: Some(now),
                ..eold
            };
            elisting.readings.insert(a.id.clone(), Ok(level));
            return RowNote { source: Some(shared_source), why: None };
        }
        if eold.resets_at.is_some_and(|at| at > now) || eold.remaining >= 1.0 {
            let level = OrcaReading { updated_at: Some(now), ..eold };
            elisting.readings.insert(a.id.clone(), Ok(level));
            return RowNote { source: Some(shared_source), why: None };
        }
        return RowNote { source: None, why: Some(format!("{why}; {}", other_login(home_name, other_name))) };
    }
    if eold.resets_at.is_some_and(|at| at > now) || (eold.resets_at.is_none() && eold.remaining >= 1.0) {
        let (level, note) = carry_shared_home(&eold, home_name, other_name, now);
        elisting.readings.insert(a.id.clone(), Ok(level));
        return note;
    }
    RowNote { source: None, why: Some(format!("{why}; {}", other_login(home_name, other_name))) }
}

type RowNotes = BTreeMap<String, RowNote>;
type ExtraNotes = BTreeMap<String, RowNotes>;

fn reread_old_with_extras(
    exec: &agy::ExecFn,
    s: &Settings,
    kept: Option<(&Value, f64)>,
    listing: &mut OrcaListing,
    extras: &mut BTreeMap<String, OrcaListing>,
    now: f64,
) -> (RowNotes, ExtraNotes, Option<f64>) {
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let homes = agy::accounts(&s.words("autoswitch.agy_accounts"));
    let (binary, bucket) = (s.text("autoswitch.agy_binary"), s.text("autoswitch.agy_weekly_bucket"));
    let timeout = s.number("autoswitch.agy_usage_timeout_s").unwrap_or(60.0);
    let reset_s = s.number("autoswitch.agy_same_account_reset_s").unwrap_or(60.0);
    let frac = s.number("autoswitch.agy_same_account_fraction").unwrap_or(0.02);
    let mut notes = BTreeMap::new();
    let mut extra_notes: BTreeMap<String, BTreeMap<String, RowNote>> =
        extras.keys().map(|k| (k.clone(), BTreeMap::new())).collect();
    let mut min_fallback_rem: Option<f64> = None;
    for a in &listing.accounts {
        let Some(Ok(old)) = listing.readings.get(&a.id).cloned() else { continue };
        let Some(why) = orca_old(a, &old, now, bound) else { continue };
        let Some(home) = homes.iter().find(|h| h.name == a.name) else { continue };
        if let Some(other_name) = kept_shared_home(kept, a, &old, &home.name, &bucket, &listing.accounts, &listing.readings, now, bound) {
            let (level, note) = carry_shared_home(&old, &home.name, &other_name, now);
            listing.readings.insert(a.id.clone(), Ok(level));
            notes.insert(a.id.clone(), note);
            for (ebucket, elisting) in extras.iter_mut() {
                let enote = carry_extra_shared_home(ebucket, elisting, a, &home.name, &other_name, &why, now);
                extra_notes.entry(ebucket.clone()).or_default().insert(a.id.clone(), enote);
            }
            continue;
        }
        if let Some((other_name, other_msg)) = kept_other_login(kept, a, &home.name, &bucket, listing, now, bound) {
            notes.insert(a.id.clone(), RowNote { source: None, why: Some(format!("{why}; {other_msg}")) });
            for (ebucket, elisting) in extras.iter_mut() {
                let enote = carry_extra_shared_home(ebucket, elisting, a, &home.name, &other_name, &why, now);
                extra_notes.entry(ebucket.clone()).or_default().insert(a.id.clone(), enote);
            }
            continue;
        }
        let kept_primary = kept_home(kept, a, &home.name, &bucket, now, bound);
        let kept_has_buckets = extras
            .keys()
            .all(|ebucket| kept.and_then(|(doc, _)| bucket_doc(doc, ebucket)).is_some());
        if let Some(r) = kept_primary.filter(|_| kept_has_buckets) {
            let ident = weekly_identity(&r.to_reading());
            let other = listing.accounts.iter().filter(|b| b.id != a.id).find(|b| {
                let theirs = listing.readings.get(&b.id).and_then(|g| g.as_ref().ok()).filter(|rb| orca_old(b, rb, now, bound).is_none());
                ident.as_ref().zip(theirs.and_then(|rb| weekly_identity(&rb.to_reading())))
                    .is_some_and(|(x, y)| same_login(x, &y, reset_s, frac))
            });
            match other {
                Some(b) => {
                    let note = if old.resets_at.is_some_and(|at| at > now) {
                        let (level, note) = carry_shared_home(&old, &home.name, &b.name, now);
                        listing.readings.insert(a.id.clone(), Ok(level));
                        note
                    } else {
                        RowNote { source: None, why: Some(format!("{why}; {}", other_login(&home.name, &b.name))) }
                    };
                    notes.insert(a.id.clone(), note);
                    for (ebucket, elisting) in extras.iter_mut() {
                        let enote = carry_extra_shared_home(ebucket, elisting, a, &home.name, &b.name, &why, now);
                        extra_notes.entry(ebucket.clone()).or_default().insert(a.id.clone(), enote);
                    }
                }
                None => {
                    listing.readings.insert(a.id.clone(), Ok(r));
                    notes.insert(a.id.clone(), RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None });
                    for (ebucket, elisting) in extras.iter_mut() {
                        let kept_sub = kept.and_then(|(doc, kf)| bucket_doc(doc, ebucket).map(|sub| (sub, kf)));
                        if let Some(er) = kept_home(kept_sub, a, &home.name, ebucket, now, bound) {
                            elisting.readings.insert(a.id.clone(), Ok(er));
                            extra_notes.entry(ebucket.clone()).or_default().insert(
                                a.id.clone(),
                                RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None },
                            );
                        } else if let Some(prev_why) = kept_sub
                            .and_then(|(sub, _)| sub["accounts"].as_array())
                            .and_then(|rows| rows.iter().find(|row| row["account_id"].as_str() == Some(a.id.as_str())))
                            .and_then(|row| row["why"].as_str())
                            .filter(|w| !w.is_empty())
                        {
                            extra_notes.entry(ebucket.clone()).or_default().insert(
                                a.id.clone(),
                                RowNote { source: None, why: Some(prev_why.to_owned()) },
                            );
                        }
                    }
                }
            }
            continue;
        }
        let mut limit_reading = false;
        let doc_got = agy::usage_doc(exec, &homes, home, &binary, timeout);
        let got = match &doc_got {
            Ok(doc) => home_reading(doc, &bucket, now),
            Err(e) => Err(e.clone()),
        }
        .or_else(|e| {
            // One failed read does not drop a reading still inside the bound: it stands with its own read time.
            // A refused sign-in is no missed read, it is said at once; a 429 / limit-reached refusal is an exhausted
            // reading at `now`, never hidden behind a prior full reading.
            if fleetd_seats::health::agy_login_refusal_text(&e).is_some() {
                Err(e)
            } else if is_quota_limit_refusal(&e) {
                limit_reading = true;
                Ok(exhausted_limit_reading(kept.map(|(doc, _)| doc), a, &home.name, &old, &e, now))
            } else {
                match kept_home(kept.map(|(doc, _)| (doc, 0.0)), a, &home.name, &bucket, now, bound) {
                    Some(r) => {
                        if let Some(rem) = r.updated_at.map(|at| (at + bound) - now).filter(|rem| rem.is_finite() && *rem >= 1.0) {
                            min_fallback_rem = Some(min_fallback_rem.map_or(rem, |m| m.min(rem)));
                        }
                        Ok(r)
                    }
                    None => Err(e),
                }
            }
        });
        let note = match got {
            Err(e) => {
                for (ebucket, elisting) in extras.iter_mut() {
                    let fallback = match fleetd_seats::health::agy_login_refusal_text(&e) {
                        Some(_) => None,
                        None => {
                            let kept_sub = kept.and_then(|(doc, _)| bucket_doc(doc, ebucket).map(|sub| (sub, 0.0)));
                            kept_home(kept_sub, a, &home.name, ebucket, now, bound)
                        }
                    };
                    let enote = match fallback {
                        Some(er) => {
                            elisting.readings.insert(a.id.clone(), Ok(er));
                            RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None }
                        }
                        None => RowNote { source: None, why: Some(format!("{why}; its registered home {} did not read ({e})", home.name)) },
                    };
                    extra_notes.entry(ebucket.clone()).or_default().insert(a.id.clone(), enote);
                }
                RowNote { source: None, why: Some(format!("{why}; its registered home {} did not read ({e})", home.name)) }
            }
            Ok(r) if limit_reading => {
                listing.readings.insert(a.id.clone(), Ok(r));
                if let Err(err) = &doc_got {
                    for (ebucket, elisting) in extras.iter_mut() {
                        if let Some(Ok(eold)) = elisting.readings.get(&a.id).cloned() {
                            let kept_sub = kept.and_then(|(doc, _)| bucket_doc(doc, ebucket));
                            let mut ex = exhausted_limit_reading(kept_sub, a, &home.name, &eold, err, now);
                            if ebucket.ends_with("-5h") {
                                ex.five_hour = None;
                            }
                            elisting.readings.insert(a.id.clone(), Ok(ex));
                            extra_notes.entry(ebucket.clone()).or_default().insert(
                                a.id.clone(),
                                RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None },
                            );
                        }
                    }
                }
                RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None }
            }
            Ok(r) => {
                let ident = weekly_identity(&r.to_reading());
                let other = listing.accounts.iter().filter(|b| b.id != a.id).find(|b| {
                    let theirs = listing.readings.get(&b.id).and_then(|g| g.as_ref().ok()).filter(|rb| orca_old(b, rb, now, bound).is_none());
                    ident.as_ref().zip(theirs.and_then(|rb| weekly_identity(&rb.to_reading())))
                        .is_some_and(|(x, y)| same_login(x, &y, reset_s, frac))
                });
                match other {
                    Some(b) => {
                        for (ebucket, elisting) in extras.iter_mut() {
                            let enote = carry_extra_shared_home(ebucket, elisting, a, &home.name, &b.name, &why, now);
                            extra_notes.entry(ebucket.clone()).or_default().insert(a.id.clone(), enote);
                        }
                        if old.resets_at.is_some_and(|at| at > now) {
                            let (level, note) = carry_shared_home(&old, &home.name, &b.name, now);
                            listing.readings.insert(a.id.clone(), Ok(level));
                            note
                        } else {
                            RowNote { source: None, why: Some(format!("{why}; {}", other_login(&home.name, &b.name))) }
                        }
                    }
                    None => {
                        listing.readings.insert(a.id.clone(), Ok(r));
                        for (ebucket, elisting) in extras.iter_mut() {
                            let egot = match &doc_got {
                                Ok(doc) => home_reading(doc, ebucket, now),
                                Err(e) => Err(e.clone()),
                            }
                            .or_else(|e| {
                                let kept_sub = kept.and_then(|(doc, _)| bucket_doc(doc, ebucket).map(|sub| (sub, 0.0)));
                                kept_home(kept_sub, a, &home.name, ebucket, now, bound).ok_or(e)
                            });
                            let enote = match egot {
                                Ok(er) => {
                                    elisting.readings.insert(a.id.clone(), Ok(er));
                                    RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None }
                                }
                                Err(e) => RowNote { source: None, why: Some(format!("{why}; its registered home {} did not read ({e})", home.name)) },
                            };
                            extra_notes.entry(ebucket.clone()).or_default().insert(a.id.clone(), enote);
                        }
                        RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None }
                    }
                }
            }
        };
        notes.insert(a.id.clone(), note);
    }
    (notes, extra_notes, min_fallback_rem)
}

/// Why the home registered for an account does not read it: another listed account's login is signed in there.
fn other_login(home: &str, other: &str) -> String {
    format!("{home}'s registered home reads the same login as {other}, so its reading is not this account's")
}

/// That answer, kept: an account past its weekly reset has no level to carry, so nothing held its row, and every
/// pass of the switch asked the vendor CLI again and heard the same. It stands as long as a reading would, while
/// the other account's own reading is current and this one is not the selected login.
fn kept_other_login(kept: Option<(&Value, f64)>, a: &OrcaAccount, home: &str, bucket: &str, listing: &OrcaListing, now: f64, bound: f64) -> Option<(String, String)> {
    let (doc, keep_for) = kept?;
    let at = doc["at"].as_f64().filter(|at| (0.0..=bound - keep_for.max(0.0)).contains(&(now - at)));
    if a.active || at.is_none() || doc["bucket"].as_str().is_some_and(|b| b != bucket) {
        return None;
    }
    let row = doc["accounts"].as_array()?.iter().find(|r| r["account_id"].as_str() == Some(a.id.as_str()))?;
    let why = row["why"].as_str()?;
    listing.accounts.iter().filter(|b| b.id != a.id).find_map(|b| {
        let fresh = listing.readings.get(&b.id).and_then(|g| g.as_ref().ok()).is_some_and(|r| orca_old(b, r, now, bound).is_none());
        Some((b.name.clone(), other_login(home, &b.name))).filter(|(_, said)| fresh && why.ends_with(said.as_str()))
    })
}

/// Weekly remaining fraction at or below which a non-ambient account is exhausted and cannot recover until its weekly reset.
const EXHAUSTED_REMAINING_MAX: f64 = 0.0;
/// Full 5-hour bucket fraction after a 5-hour reset has passed on a carried-forward exhausted reading.
const REFILLED_FIVE_HOUR: f64 = 1.0;
const SHARED_HOME_NOTE_PREFIX: &str = "Orca, last read ";
const SHARED_HOME_NOTE_SUFFIX: &str = "'s login now, so its last level stands until its weekly reset";

fn carry_shared_home(old: &OrcaReading, home: &str, other_name: &str, now: f64) -> (OrcaReading, RowNote) {
    let refilled = old.five_resets_at.is_some_and(|at| at <= now);
    let level = OrcaReading {
        updated_at: Some(now),
        five_hour: if refilled { Some(REFILLED_FIVE_HOUR) } else { old.five_hour },
        five_resets_at: old.five_resets_at.filter(|_| !refilled),
        ..old.clone()
    };
    let age_h = old.updated_at.map_or(0.0, |at| (now - at) / 3600.0);
    let note = RowNote {
        source: Some(format!(
            "{SHARED_HOME_NOTE_PREFIX}{age_h:.1}h ago: its home {home} holds {other_name}{SHARED_HOME_NOTE_SUFFIX}"
        )),
        why: None,
    };
    (level, note)
}

/// Whether a record row's `source` says its level was carried for a home that holds another account's login.
pub fn is_shared_home(source: &str) -> bool {
    source.starts_with(SHARED_HOME_NOTE_PREFIX)
}

fn parse_shared_home_other<'a>(source: &'a str, home: &str) -> Option<&'a str> {
    let rest = source.strip_prefix(SHARED_HOME_NOTE_PREFIX)?;
    let mid = format!(": its home {home} holds ");
    let (_, after_mid) = rest.split_once(&mid)?;
    let other = after_mid.strip_suffix(SHARED_HOME_NOTE_SUFFIX)?;
    (!other.is_empty()).then_some(other)
}

/// Reuse a kept carried-forward shared-home row for an inactive non-ambient account whose registered home was already
/// proven to hold another fresh listed account's login, until its weekly reset passes, it becomes active, Orca reports
/// a newer reading or different level, or the other account stops holding a fresh Orca reading.
#[allow(clippy::too_many_arguments)]
fn kept_shared_home(
    kept: Option<(&Value, f64)>,
    a: &OrcaAccount,
    old: &OrcaReading,
    home: &str,
    bucket: &str,
    accounts: &[OrcaAccount],
    readings: &BTreeMap<String, Result<OrcaReading, String>>,
    now: f64,
    bound: f64,
) -> Option<String> {
    if a.active {
        return None;
    }
    let reset = old.resets_at.filter(|at| at.is_finite() && now < *at)?;
    let (doc, _) = kept?;
    if doc["bucket"].as_str().is_some_and(|b| b != bucket) {
        return None;
    }
    let row = doc["accounts"]
        .as_array()?
        .iter()
        .find(|r| r["account_id"].as_str() == Some(a.id.as_str()))?;
    if row["ambient"].as_bool() == Some(true) || !row["why"].is_null() {
        return None;
    }
    let at = row["read_at"].as_f64().filter(|t| t.is_finite() && *t <= now)?;
    if old.updated_at.is_some_and(|u| u > at) {
        return None;
    }
    if row["resets_at"].as_f64().is_none_or(|r| (r - reset).abs() > 1e-6) {
        return None;
    }
    if row["remaining"].as_f64().is_none_or(|r| (r - old.remaining).abs() > 1e-9) {
        return None;
    }
    let other_name = parse_shared_home_other(row["source"].as_str()?, home)?;
    let other_fresh = accounts.iter().any(|b| {
        b.id != a.id
            && b.name == other_name
            && readings
                .get(&b.id)
                .and_then(|g| g.as_ref().ok())
                .is_some_and(|rb| orca_old(b, rb, now, bound).is_none())
    });
    other_fresh.then(|| other_name.to_owned())
}

/// Whether a cached non-ambient account reading is exhausted (`remaining <= 0.0`) with a valid future weekly `resets_at`.
/// Exhausted weekly quota cannot recover before `resets_at`, so re-spawning the vendor CLI before then is wasted work.
fn exhausted_until_reset(a: &OrcaAccount, row: &Value, remaining: f64, resets_at: Option<f64>, now: f64) -> bool {
    !a.active
        && row["ambient"].as_bool() != Some(true)
        && remaining <= EXHAUSTED_REMAINING_MAX
        && resets_at.is_some_and(|reset| now < reset)
}

/// The reading the record `kept` holds for `a` from its registered home `home` (the row's source names that home's
/// `agy usage --json`), while it stays inside `bound` for the kept record's own margin past `now` — or, for an
/// exhausted non-ambient account (`remaining <= 0.0`) with a valid future `resets_at`, until `now >= resets_at`, since
/// exhausted weekly quota cannot recover before reset. A cached reading whose weekly reset passed since it was read is
/// never reused, so the account refreshes promptly at reset.
fn kept_home(kept: Option<(&Value, f64)>, a: &OrcaAccount, home: &str, bucket: &str, now: f64, bound: f64) -> Option<OrcaReading> {
    let (doc, keep_for) = kept?;
    if doc["bucket"].as_str().is_some_and(|b| b != bucket) {
        return None;
    }
    let row = doc["accounts"].as_array()?.iter().find(|r| r["account_id"].as_str() == Some(a.id.as_str()))?;
    if row["source"].as_str() != Some(format!("agy usage --json ({home})").as_str()) || !row["why"].is_null() {
        return None;
    }
    let at = row["read_at"].as_f64().filter(|t| t.is_finite())?;
    if now < at {
        return None;
    }
    let remaining = row["remaining"].as_f64().filter(|f| (0.0..=1.0).contains(f))?;
    let num = |k: &str| row[k].as_f64().filter(|f| f.is_finite());
    let resets_at = num("resets_at");
    // A weekly reset passed since this reading was taken: refresh live immediately.
    if resets_at.is_some_and(|reset| at < reset && now >= reset) {
        return None;
    }
    let inside_bound = (0.0..=bound - keep_for.max(0.0)).contains(&(now - at));
    if !inside_bound && !exhausted_until_reset(a, row, remaining, resets_at, now) {
        return None;
    }
    let raw_five_resets = num("five_resets_at");
    let (updated_at, five_hour, five_resets_at) = if inside_bound {
        (Some(at), num("five_hour"), raw_five_resets)
    } else {
        let refilled = raw_five_resets.is_some_and(|t| t <= now);
        (
            Some(now),
            if refilled { Some(REFILLED_FIVE_HOUR) } else { num("five_hour") },
            raw_five_resets.filter(|_| !refilled),
        )
    };
    Some(OrcaReading {
        remaining,
        resets_at,
        five_hour,
        five_resets_at,
        group: row["group"].as_str().map(str::to_owned),
        updated_at,
    })
}

/// What one account's reading says about WHICH login it is: its Orca account ID (when exposed), every bucket's
/// reset instant, and the weekly fraction. Two configured accounts with the same account ID, OR whose readings
/// agree on every reset instant they both read and whose fractions agree within
/// `autoswitch.agy_same_account_fraction`, are ONE login signed in twice.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub account_id: Option<String>,
    pub weekly_reset: Option<f64>,
    pub five_reset: Option<f64>,
    pub remaining: Option<f64>,
}

/// When one record row was read: its own `read_at` (Orca's `updatedAt`, or the pass whose home read it), else the
/// record's `at` (a row written before rows carried their read time).
pub fn read_at(row: &Value, doc: &Value) -> Option<f64> {
    row["read_at"].as_f64().or_else(|| doc["at"].as_f64()).filter(|f| f.is_finite())
}

/// Why one row's reading is past `max_age` (`autoswitch.agy_usage_max_age_s`) at `now`: its own `why` (what the pass
/// wrote, `orca_old`), else its age. None while it is current: every reader ages a row by its own read time, never the
/// record's.
pub fn row_old(row: &Value, doc: &Value, now: f64, max_age: f64) -> Option<String> {
    let age = now - read_at(row, doc)?;
    (age > max_age).then(|| row["why"].as_str().filter(|w| !w.is_empty()).map_or_else(
        || format!("read {:.1}h ago, past autoswitch.agy_usage_max_age_s {}s", age / 3600.0, max_age as i64), str::to_owned))
}

/// The identity one record row names. None when it carries neither an account ID nor a weekly reset.
pub fn identity(row: &Value) -> Option<Identity> {
    let id = Identity {
        account_id: row["account_id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned),
        weekly_reset: row["resets_at"].as_f64().filter(|f| f.is_finite()),
        five_reset: row["five_resets_at"].as_f64().filter(|f| f.is_finite()),
        remaining: row["remaining"].as_f64().filter(|f| f.is_finite()),
    };
    (id.account_id.is_some() || id.weekly_reset.is_some()).then_some(id)
}

/// The identity one live [`Reading`] names (for autoswitch's target loop).
pub fn identity_from_reading(r: &Reading, account_id: Option<String>) -> Option<Identity> {
    let account_id = account_id.filter(|s| !s.is_empty());
    let weekly_reset = r.resets_at.filter(|f| f.is_finite());
    let five_reset = r.session_resets_at.filter(|f| f.is_finite());
    let remaining = r.remaining.or_else(|| r.percent.map(|p| (100.0 - p) / 100.0)).filter(|f| f.is_finite());
    let id = Identity { account_id, weekly_reset, five_reset, remaining };
    (id.account_id.is_some() || id.weekly_reset.is_some()).then_some(id)
}

/// Whether two readings are one login: identical Orca account ID, OR matching weekly reset instant, matching 5h reset
/// instant where both read, and weekly remaining fraction within `frac`.
pub fn same_login(a: &Identity, b: &Identity, reset_s: f64, frac: f64) -> bool {
    if let (Some(ia), Some(ib)) = (&a.account_id, &b.account_id) {
        if ia == ib {
            return true;
        }
    }
    let near = |x: Option<f64>, y: Option<f64>, eps: f64| match (x, y) {
        (Some(x), Some(y)) => (x - y).abs() <= eps,
        _ => true,
    };
    match (a.weekly_reset, b.weekly_reset) {
        (Some(_), Some(_)) => {
            near(a.weekly_reset, b.weekly_reset, reset_s)
                && near(a.five_reset, b.five_reset, reset_s)
                && near(a.remaining, b.remaining, frac)
        }
        _ => false,
    }
}

/// Account names in registry order for `doc`: Orca records carry their own account list; legacy records use
/// `autoswitch.agy_accounts` (falling back to `doc["accounts"]` when empty).
fn record_account_names(s: &Settings, doc: &Value) -> Vec<String> {
    let doc_names: Vec<String> = doc["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["name"].as_str().filter(|n| !n.is_empty()).map(str::to_owned))
        .collect();
    let is_orca = doc["source"].as_str() == Some("orca")
        || doc["accounts"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["account_id"].as_str().is_some_and(|id| !id.is_empty())));
    if is_orca {
        return doc_names;
    }
    let legacy: Vec<String> = agy::accounts(&s.words("autoswitch.agy_accounts"))
        .into_iter()
        .map(|a| a.name)
        .collect();
    if !legacy.is_empty() {
        legacy
    } else {
        doc_names
    }
}

/// The configured accounts grouped by login, in registry order: each group is the accounts whose readings are ONE
/// login. Accounts that did not read (and have no shared account_id) are groups of one.
pub fn logins(s: &Settings, doc: &Value) -> Vec<Vec<String>> {
    let names = record_account_names(s, doc);
    let reset_s = s.number("autoswitch.agy_same_account_reset_s").unwrap_or(60.0);
    let frac = s.number("autoswitch.agy_same_account_fraction").unwrap_or(0.02);
    let rows: BTreeMap<&str, &Value> = doc["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["name"].as_str()?, r)))
        .collect();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for name in names {
        let id = rows.get(name.as_str()).and_then(|r| identity(r));
        let mut joined = false;
        if let Some(id) = &id {
            for g in &mut groups {
                let lead = rows.get(g[0].as_str()).and_then(|r| identity(r));
                if lead.as_ref().is_some_and(|l| same_login(l, id, reset_s, frac)) {
                    g.push(name.clone());
                    joined = true;
                    break;
                }
            }
        }
        if !joined {
            groups.push(vec![name]);
        }
    }
    groups
}

/// The active ambient account named by a fresh Orca `agy-usage.json` (`active_account_id`, else the unique
/// `ambient: true` row): what an Antigravity seat running on the default home (no `HOME=` in `agent_cmd`)
/// actually draws when Orca switches the ambient login. None when the record is absent, stale, or non-Orca.
pub(crate) fn ambient_account(doc: &Value, s: &Settings, now: f64) -> Option<String> {
    let max_age = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let at = doc["at"].as_f64().filter(|t| t.is_finite())?;
    if now - at > max_age {
        return None;
    }
    let rows = doc["accounts"].as_array()?;
    let is_orca = doc["source"].as_str() == Some("orca")
        || doc["active_account_id"].as_str().is_some_and(|id| !id.is_empty());
    if !is_orca {
        return None;
    }
    if let Some(active_id) = doc["active_account_id"].as_str().filter(|id| !id.is_empty()) {
        if let Some(name) = rows
            .iter()
            .find(|r| r["account_id"].as_str() == Some(active_id))
            .and_then(|r| r["name"].as_str())
            .filter(|n| !n.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    let mut ambient = rows
        .iter()
        .filter(|r| r["ambient"].as_bool() == Some(true))
        .filter_map(|r| r["name"].as_str().filter(|n| !n.is_empty()));
    let first = ambient.next()?;
    ambient.next().is_none().then(|| first.to_owned())
}

/// The exact line a group of more than one account prints: the one login, its weekly reset, and the cure.
pub fn same_account_note_at(group: &[String], weekly_reset: Option<f64>) -> Option<String> {
    if group.len() < 2 {
        return None;
    }
    let names = group.join(" and ");
    Some(match weekly_reset {
        Some(at) => format!(
            "{names} read the same account (weekly reset {}): sign the other account into one of them",
            crate::clock::utc_stamp(at)
        ),
        None => format!("{names} read the same account: sign the other account into one of them"),
    })
}

/// The line a group of more than one account prints from record rows: the one login, its weekly reset, and the cure.
pub fn same_account_note(group: &[String], rows: &BTreeMap<&str, &Value>) -> Option<String> {
    let at = group
        .iter()
        .find_map(|n| rows.get(n.as_str()).and_then(|r| identity(r)).and_then(|i| i.weekly_reset));
    same_account_note_at(group, at)
}

/// The pool's measured room as one number for the lane cap: every DISTINCT login's weekly fraction summed (one login
/// counts once, however many homes it is signed into), the lanes `capacity.agy_lanes_per_100pct` buys at that room,
/// bounded by `capacity.agy_lanes_max`, and the same-account note when configured accounts are fewer logins than names.
/// None when the record is absent, unreadable, stale (past `autoswitch.agy_usage_max_age_s`), or has no valid reading.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomReading {
    pub left_pct: f64,
    pub lanes: u64,
    pub logins: usize,
    pub note: Option<String>,
    pub why: String,
}

pub fn room(root: &Path, s: &Settings, now: f64) -> Option<RoomReading> {
    let doc = load(root, s).ok().flatten()?;
    room_from_doc(&doc, s, now)
}

fn carry_idle(view: &mut std::borrow::Cow<'_, Value>, i: usize, now: f64, bound: f64) -> bool {
    let row = &view["accounts"][i];
    let (Some(name), Some(read), Some(left)) = (row["name"].as_str(), read_at(row, view), row["remaining"].as_f64()) else { return false };
    let reset = row["resets_at"].as_f64();
    let refilled = reset.filter(|at| *at <= now);
    if row["idle"] != true || (refilled.is_none() && row_old(row, view, now, bound).is_none()) {
        return false;
    }
    let name = name.to_owned();
    let hhmm = |at: f64| format!("{}Z", &crate::clock::utc_stamp(at)[11..16]);
    let (left, since, said) = match refilled {
        Some(at) => (1.0, now - PACE_DAY_S, format!("full by its refill of {}, not read yet", hhmm(at))),
        None => (left, read, format!("read {}, nobody draws on it", hhmm(read))),
    };
    let five_over = refilled.is_some() || row["five_resets_at"].as_f64().is_some_and(|at| at <= now);
    let doc = view.to_mut();
    let mut points = match refilled {
        Some(_) => Vec::new(),
        None => doc["history"][&name].as_array().cloned().unwrap_or_default(),
    };
    points.extend(PACE_WINDOWS.iter().map(|(_, secs)| json!([since.max(now - secs), left])));
    points.push(json!([now, left]));
    doc["history"][&name] = Value::Array(points);
    let row = &mut doc["accounts"][i];
    row["remaining"] = json!(left);
    row["read_at"] = json!(now);
    row["why"] = Value::Null;
    row["last_good_note"] = json!(said);
    if refilled.is_some() {
        row["resets_at"] = json!(now + WEEK_MIN * 60.0);
    }
    if five_over {
        row["five_hour"] = json!(REFILLED_FIVE_HOUR);
        row["five_resets_at"] = Value::Null;
    }
    true
}

/// A failed poll is not a new sample. Only planning may use the history tail, and only
/// with its own window: a fraction alone cannot identify a login or predict a refill.
/// Project before grouping so a missed read never counts the same login twice.
fn planning_doc<'a>(doc: &'a Value, s: &Settings, now: f64) -> std::borrow::Cow<'a, Value> {
    let mut view = std::borrow::Cow::Borrowed(doc);
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    for (i, row) in doc["accounts"].as_array().into_iter().flatten().enumerate() {
        if carry_idle(&mut view, i, now, bound) {
            continue;
        }
        let Some(why) = row["why"].as_str().filter(|w| !w.is_empty()) else { continue };
        let Some(window) = row.get("history_window") else { continue };
        let Some(name) = row["name"].as_str() else { continue };
        let Some(point) = doc["history"][name].as_array().and_then(|a| a.last()) else { continue };
        let (Some(at), Some(left)) = (point[0].as_f64(), point[1].as_f64()) else { continue };
        let age = now - at;
        if !(0.0..bound).contains(&age) || !(0.0..=1.0).contains(&left) || window["at"] != point[0]
            || window["resets_at"].as_f64().is_none_or(|r| r <= now) { continue; }
        let r = &mut view.to_mut()["accounts"][i];
        for key in ["group", "resets_at", "five_resets_at"] { r[key] = window[key].clone(); }
        r["remaining"] = json!(left);
        r["read_at"] = json!(at);
        r["last_good_note"] = json!(format!("last good {} ago; {why}", pools::span(age)));
    }
    view
}

/// Compute Antigravity pool room from an already-loaded `agy-usage.json` document (avoids re-reading it per round).
pub fn room_from_doc(doc: &Value, s: &Settings, now: f64) -> Option<RoomReading> {
    let doc = &*planning_doc(doc, s, now);
    let max_age = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let at = doc["at"].as_f64()?;
    if now - at > max_age {
        return None;
    }
    let rows: BTreeMap<&str, &Value> = doc["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["name"].as_str()?, r)))
        .collect();
    let groups = logins(s, doc);
    let mut left = 0.0;
    let mut read = 0usize;
    let mut notes = Vec::new();
    for g in &groups {
        if let Some(note) = same_account_note(g, &rows) {
            notes.push(note);
        }
        let best = g
            .iter()
            .filter_map(|n| rows.get(n.as_str()).copied())
            .filter(|r| row_old(r, doc, now, max_age).is_none())
            .filter_map(|r| r["remaining"].as_f64().filter(|f| (0.0..=1.0).contains(f)))
            .fold(None, |m: Option<f64>, f| Some(m.map_or(f, |m| m.max(f))));
        if let Some(f) = best {
            left += f;
            read += 1;
        }
    }
    if read == 0 {
        return None;
    }
    let per = s.number("capacity.agy_lanes_per_100pct").unwrap_or(10.0).max(0.0);
    let cap = s.number("capacity.agy_lanes_max").unwrap_or(20.0).max(0.0);
    let lanes = (left * per).floor().min(cap).max(0.0) as u64;
    let total_accts: usize = groups.iter().map(Vec::len).sum();
    let why = format!(
        "agy pool room {:.1}% left across {} login{} ({} configured account{}): capacity.agy_lanes_per_100pct {} buys {} lane{}",
        100.0 * left,
        read,
        if read == 1 { "" } else { "s" },
        total_accts,
        if total_accts == 1 { "" } else { "s" },
        per,
        lanes,
        if lanes == 1 { "" } else { "s" }
    );
    Some(RoomReading { left_pct: 100.0 * left, lanes, logins: read, note: notes.first().cloned(), why })
}

fn record_for_bucket(bucket: &str, accts: &[Account], seen: &BTreeMap<String, Result<Value, String>>, now: f64) -> Value {
    let unread = Err("not read by this pass".to_owned());
    let rows: Vec<Value> = accts.iter().map(|a| row_for_bucket(bucket, a, seen.get(&a.name).unwrap_or(&unread), now)).collect();
    json!({"v": RECORD_V, "at": now, "bucket": bucket, "accounts": rows})
}

pub fn record(s: &Settings, accts: &[Account], seen: &BTreeMap<String, Result<Value, String>>, now: f64) -> Value {
    let primary = s.text("autoswitch.agy_weekly_bucket");
    let mut doc = record_for_bucket(&primary, accts, seen, now);
    let mut buckets = serde_json::Map::new();
    for extra in EXTRA_BUCKETS {
        if extra != primary {
            buckets.insert(extra.to_owned(), record_for_bucket(extra, accts, seen, now));
        }
    }
    if !buckets.is_empty() {
        doc["buckets"] = Value::Object(buckets);
    }
    doc
}

fn orca_record_for_bucket(bucket: &str, bound: f64, listing: &OrcaListing, notes: &BTreeMap<String, RowNote>, now: f64) -> Value {
    let unread = Err("orca returned no per-account usage".to_owned());
    let rows: Vec<Value> = listing
        .accounts
        .iter()
        .map(|a| orca_row(a, listing.readings.get(&a.id).unwrap_or(&unread), notes.get(&a.id), now, bound))
        .collect();
    json!({
        "v": RECORD_V,
        "at": now,
        "bucket": bucket,
        "source": "orca",
        "active_account_id": listing.active_id,
        "accounts": rows,
    })
}

/// The record one Orca pass writes: every managed Orca account in registry/Orca order, keyed by `account_id`, each row
/// with its own read time and `notes`' (`reread_old`) source or why.
pub fn orca_record(s: &Settings, listing: &OrcaListing, notes: &BTreeMap<String, RowNote>, now: f64) -> Value {
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    orca_record_for_bucket(&s.text("autoswitch.agy_weekly_bucket"), bound, listing, notes, now)
}

fn orca_record_with_extras(
    s: &Settings,
    listing: &OrcaListing,
    notes: &BTreeMap<String, RowNote>,
    extras: &BTreeMap<String, OrcaListing>,
    extra_notes: &BTreeMap<String, BTreeMap<String, RowNote>>,
    now: f64,
) -> Value {
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let primary = s.text("autoswitch.agy_weekly_bucket");
    let mut doc = orca_record(s, listing, notes, now);
    let empty_notes = BTreeMap::new();
    let mut buckets = serde_json::Map::new();
    for (ebucket, elisting) in extras {
        if ebucket != &primary {
            let enotes = extra_notes.get(ebucket).unwrap_or(&empty_notes);
            buckets.insert(ebucket.clone(), orca_record_for_bucket(ebucket, bound, elisting, enotes, now));
        }
    }
    if !buckets.is_empty() {
        doc["buckets"] = Value::Object(buckets);
    }
    doc
}

pub fn load(root: &Path, s: &Settings) -> Result<Option<Value>, String> {
    crate::meters::load_record(&record_path(root, s), "the agy usage record", RECORD_V, |doc| {
        if !doc["accounts"].is_array() {
            return Err("no accounts list");
        }
        doc["at"].as_f64().filter(|a| a.is_finite()).map(|_| ()).ok_or("no time")
    })
}

/// The account name(s) `doc` explicitly identifies as the pane host's ambient/active login
/// (`active_account_id`, else any row with `"ambient": true`). Empty when `doc` carries neither.
fn doc_ambient_accounts(doc: &Value, rows: &[Value]) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    if let Some(active_id) = doc["active_account_id"].as_str().filter(|id| !id.is_empty()) {
        for r in rows {
            if r["account_id"].as_str() == Some(active_id) {
                if let Some(name) = r["name"].as_str().filter(|n| !n.is_empty()) {
                    out.insert(name.to_owned());
                }
            }
        }
    }
    if out.is_empty() {
        for r in rows {
            if r["ambient"].as_bool() == Some(true) {
                if let Some(name) = r["name"].as_str().filter(|n| !n.is_empty()) {
                    out.insert(name.to_owned());
                }
            }
        }
    }
    out
}

/// Drop any OTHER pool in `pools` (except index `keep_idx`) for the same `(quota_group, login_group)` so one account
/// never survives twice across `detail` + `shared` rooms (e.g. a published sibling beside the pane-host pool).
fn drop_duplicate_account_pools(pools: &mut Vec<Pool>, keep_idx: usize, group: &str, login_group: &[String]) {
    let mut idx = 0usize;
    pools.retain(|p| {
        let cur = idx;
        idx += 1;
        if cur == keep_idx {
            return true;
        }
        let same_group = p.room
            .get("quota_group")
            .and_then(Value::as_str)
            .is_some_and(|g| g.eq_ignore_ascii_case(group));
        if !same_group {
            return true;
        }
        let by_acct = p.room
            .get("account")
            .and_then(Value::as_str)
            .is_some_and(|a| login_group.iter().any(|m| m == a));
        let by_sibling = login_group.iter().any(|m| p.name == format!("{group} pool {m}"));
        !(by_acct || by_sibling)
    });
}

/// `pools` with ONE POOL PER DISTINCT AGY LOGIN: two configured accounts reading the same login collapse into ONE pool whose `members` list the whole group and whose `same_account_note` names the duplicate login, so the board never double-counts 93%+94%=187%.
pub fn account_pools(pools: Vec<Pool>, doc: &Value, s: &Settings, now: f64) -> Vec<Pool> {
    let pools = account_pools_for(pools, doc, s, now, "shared", None, true);
    if doc["bucket"].as_str() != Some(THIRD_PARTY_WEEKLY_BUCKET) {
        if let Some(tp_weekly) = bucket_doc(doc, THIRD_PARTY_WEEKLY_BUCKET) {
            return account_pools_for(
                pools,
                tp_weekly,
                s,
                now,
                "detail",
                bucket_doc(doc, THIRD_PARTY_FIVE_HOUR_BUCKET),
                false,
            );
        }
    }
    pools
}

fn account_pools_for(
    mut pools: Vec<Pool>,
    doc: &Value,
    s: &Settings,
    now: f64,
    default_scope: &str,
    five_doc: Option<&Value>,
    drop_stated: bool,
) -> Vec<Pool> {
    let doc = &*planning_doc(doc, s, now);
    let (Some(rows), Some(at)) = (doc["accounts"].as_array(), doc["at"].as_f64()) else { return pools };
    let groups = logins(s, doc);
    if groups.is_empty() {
        return pools;
    }
    let readings: BTreeMap<&str, &Value> = rows.iter().filter_map(|r| Some((r["name"].as_str()?, r))).collect();
    let five_rows: BTreeMap<&str, &Value> = five_doc
        .and_then(|d| d["accounts"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["name"].as_str()?, r)))
        .collect();
    let group_of = |r: &Value| r["group"].as_str().filter(|g| !g.is_empty()).map(str::to_lowercase);
    // No account read names the model group its bucket is in, so no pool can be named for it: nothing is proven.
    let Some(fallback) = rows.iter().find_map(group_of) else { return pools };
    let max_age = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let age = (now - at).max(0.0);
    let stale = (age > max_age).then(|| format!("agy usage record {} old (autoswitch.agy_usage_max_age_s {}s)", pools::span(age), max_age as i64));
    let named = crate::modes::pool_accounts(s);
    let doc_ambient = doc_ambient_accounts(doc, rows);
    let has_explicit_ambient = !doc_ambient.is_empty()
        || rows.iter().any(|r| r.get("ambient").and_then(Value::as_bool).is_some());
    let configured_ambient: std::collections::BTreeSet<String> = agy::accounts(&s.words("autoswitch.agy_accounts"))
        .into_iter()
        .filter(|a| a.home().is_none())
        .map(|a| a.name)
        .collect();
    let group_key = |p: &Pool| p.room.get("quota_group").and_then(Value::as_str).map(str::to_lowercase);
    let is_orca = doc["source"].as_str() == Some("orca");
    // A stated row under any word the agy meter covers (`gemini`, `gemini-agy`: crate::stated::meter_family) is wall
    // evidence once the meter reads, never a second pool beside it.
    if drop_stated {
        pools.retain(|p| !(p.room.get("stated") == Some(&Value::Bool(true)) && crate::stated::meter_family(&p.family, s) == "antigravity"));
    }
    let empty = json!({});

    for login_group in &groups {
        let Some(lead) = login_group.first() else { continue };
        let lead_got = readings.get(lead.as_str()).copied().unwrap_or(&empty);
        let group = login_group
            .iter()
            .find_map(|n| readings.get(n.as_str()).and_then(|r| group_of(r)))
            .unwrap_or_else(|| fallback.clone());
        let note = same_account_note(login_group, &readings);

        // Drop any pre-existing/published sibling pools for non-lead aliases in this same login group so one login is
        // never rendered twice (e.g. even-pace.json's `gemini models pool acct2` when acct1 and acct2 share one login).
        if login_group.len() > 1 {
            let aliases = &login_group[1..];
            pools.retain(|p| {
                if group_key(p).as_deref() != Some(group.as_str()) {
                    return true;
                }
                let by_acct = p.room.get("account").and_then(Value::as_str).is_some_and(|a| aliases.iter().any(|x| x == a));
                let by_named = named.get(&p.name).is_some_and(|a| aliases.iter().any(|x| x == a));
                !(by_acct || by_named)
            });
        }

        // Match an existing pane-host pool for any member of this login group (preferring lead).
        // When `doc` explicitly names the ambient/active login (`active_account_id` or `"ambient": true/false`),
        // ONLY the ambient login group may claim the pane-host pool `<group> pool`, overriding any stale
        // `capacity.pool_accounts` pin (e.g. `gemini models pool=acct1` after Orca rotated ambient to `acct2`),
        // so another account's `weekly_meter` is never grafted onto the ambient login's `fold` and `left_pct`.
        let is_ambient_group = if has_explicit_ambient {
            login_group.iter().any(|m| doc_ambient.contains(m))
        } else {
            login_group.iter().any(|m| configured_ambient.contains(m))
        };
        let pane_pool_name = format!("{group} pool");
        let at_pool = login_group
            .iter()
            .find_map(|member| {
                pools.iter().position(|p| {
                    named.get(&p.name) == Some(member)
                        && group_key(p).as_deref() == Some(group.as_str())
                        && (p.name != pane_pool_name || !has_explicit_ambient || is_ambient_group)
                })
            })
            .or_else(|| {
                is_ambient_group.then(|| {
                    pools.iter().position(|p| {
                        group_key(p).as_deref() == Some(group.as_str())
                            && p.name == pane_pool_name
                            && (has_explicit_ambient || !named.contains_key(&p.name))
                            && p.room
                                .get("account")
                                .and_then(Value::as_str)
                                .is_none_or(|a| login_group.iter().any(|m| m == a))
                    })
                }).flatten()
            });

        // Pick the best current reading among members of this login group (all represent the same login); a reading past
        // its age bound is only the fallback that says why.
        let best_got = login_group
            .iter()
            .filter_map(|n| readings.get(n.as_str()).copied())
            .filter(|r| r["remaining"].as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)) && row_old(r, doc, now, max_age).is_none())
            .max_by(|a, b| {
                a["remaining"]
                    .as_f64()
                    .unwrap_or(-1.0)
                    .total_cmp(&b["remaining"].as_f64().unwrap_or(-1.0))
            })
            .unwrap_or(lead_got);

        let remaining = best_got["remaining"].as_f64().filter(|f| (0.0..=1.0).contains(f));
        let read = read_at(best_got, doc).unwrap_or(at);
        let why = stale.clone().or_else(|| row_old(best_got, doc, now, max_age)).or_else(|| {
            remaining.is_none().then(|| {
                best_got["why"]
                    .as_str()
                    .filter(|w| !w.is_empty())
                    .unwrap_or("not read by the last pass")
                    .to_owned()
            })
        });
        // Keep the pane's account evidence for wall and switch readers, but pace every login from
        // the same weekly meter. In particular the pane's 24h fold can straddle a weekly reset.
        let best = best_got["name"].as_str().unwrap_or(lead);
        let pace = if stale.is_none() {
            meter_pace(&doc["history"][best], now, s, Some(best), best_got["login_digest"].as_str())
        } else { json!([]) };
        let hist = if stale.is_none() && doc["history"][best].is_array() { doc["history"][best].clone() } else { json!([]) };
        let weekly = remaining.filter(|_| why.is_none() && group_of(best_got).as_ref() == Some(&group))
            .map(|f| json!({"left":100.0*f, "reset":best_got["resets_at"].as_f64(), "at":read, "pace":pace, "history":hist}));
        let digests: Vec<&str> = login_group.iter().filter_map(|n| readings.get(n.as_str()).and_then(|r| r["login_digest"].as_str()))
            .filter(|d| !d.is_empty()).collect();
        let five_from_doc = five_doc.and_then(|fd| {
            let fr = five_rows.get(best).copied()?;
            row_old(fr, fd, now, max_age).is_none().then_some((
                fr["remaining"].as_f64().filter(|f| (0.0..=1.0).contains(f)),
                fr["resets_at"].as_f64().filter(|t| t.is_finite()),
            ))
        });
        let five_hour = best_got["five_hour"]
            .as_f64()
            .filter(|f| (0.0..=1.0).contains(f))
            .or_else(|| five_from_doc.and_then(|(f, _)| f));
        let five_resets_at = best_got["five_resets_at"]
            .as_f64()
            .filter(|t| t.is_finite())
            .or_else(|| five_from_doc.and_then(|(_, r)| r));
        if let Some(i) = at_pool.filter(|&i| pools[i].remaining_pct.is_some() && pools[i].why.is_none()) {
            if !digests.is_empty() {
                pools[i].room.insert("login_digests".into(), json!(digests));
            }
            pools[i].members = login_group.clone();
            pools[i].room.insert("account".into(), json!(lead));
            pools[i].room.insert("members".into(), json!(login_group));
            if let Some(meter) = weekly {
                pools[i].room.insert("weekly_meter".into(), meter);
                if let Some(note) = best_got.get("last_good_note") {
                    pools[i].room.insert("last_good_note".into(), note.clone());
                }
            }
            if let Some(f) = five_hour {
                pools[i].room.insert("five_hour".into(), json!(f));
            }
            if let Some(r) = five_resets_at {
                pools[i].room.insert("five_resets_at".into(), json!(r));
            }
            if let Some(id) = lead_got["account_id"].as_str().filter(|x| !x.is_empty()) {
                pools[i].room.insert("account_id".into(), json!(id));
            }
            if let Some(note) = &note {
                pools[i].room.insert("same_account_note".into(), json!(note));
            }
            drop_duplicate_account_pools(&mut pools, i, &group, login_group);
            continue;
        }

        // The published sibling pool of this login (publisher::adapters agy_accounts): replace in place.
        let at_pool = at_pool.or_else(|| {
            login_group.iter().find_map(|member| {
                pools.iter().position(|p| {
                    p.room.get("account").and_then(Value::as_str) == Some(member.as_str())
                        && group_key(p).as_deref() == Some(group.as_str())
                })
            })
        });
        let name = at_pool.map_or_else(|| format!("{group} pool {lead}"), |i| pools[i].name.clone());
        let left = remaining.filter(|_| why.is_none()).map(|f| (1000.0 * f).round() / 10.0);
        let source = match best_got["source"].as_str() {
            Some(said) => said.to_owned(),
            None if is_orca => format!("orca account list ({lead})"),
            None => format!("agy usage --json ({lead})"),
        };
        let mut room = json!({
            "name": name, "family": "antigravity", "provider": "antigravity", "scope": default_scope, "pool_id": name,
            "quota_group": group, "account": lead, "members": login_group, "best_account": lead,
            "state": if left.is_some() { "READ" } else { "UNKNOWN" }, "why": why, "left_pct": left,
            "capacity_pct": 100.0, "takeability_known": false, "drawn_by": [], "stated": false,
            "window_min": WEEK_MIN, "reset_at": best_got["resets_at"].as_f64(), "age_s": (now - read).max(0.0), "read_at": read,
            "fresh_until": read + max_age, "source": source,
            "fold": {"pace": pace}
        });
        if let Some(id) = best_got["account_id"].as_str().filter(|x| !x.is_empty()) {
            room["account_id"] = json!(id);
        }
        if let Some(note) = &note {
            room["same_account_note"] = json!(note);
        }
        let Some(mut pool) = pools::from_room(&room, now) else { continue };
        if let Some(meter) = weekly {
            pool.room.insert("weekly_meter".into(), meter);
            if let Some(note) = best_got.get("last_good_note") {
                pool.room.insert("last_good_note".into(), note.clone());
            }
        }
        if let Some(f) = five_hour {
            pool.room.insert("five_hour".into(), json!(f));
        }
        if let Some(r) = five_resets_at {
            pool.room.insert("five_resets_at".into(), json!(r));
        }
        if let Some(note) = &note {
            pool.room.insert("same_account_note".into(), json!(note));
        }
        if let Some(id) = best_got["account_id"].as_str().filter(|x| !x.is_empty()) {
            pool.room.insert("account_id".into(), json!(id));
        }
        if !digests.is_empty() {
            pool.room.insert("login_digests".into(), json!(digests));
        }
        let keep_idx = match at_pool {
            Some(i) => {
                pools[i] = pool;
                i
            }
            None => {
                pools.push(pool);
                pools.len() - 1
            }
        };
        drop_duplicate_account_pools(&mut pools, keep_idx, &group, login_group);
    }
    pools
}

/// The longest window a login's samples pace: one whole day, its idle hours included.
pub(crate) const PACE_DAY_S: f64 = 86_400.0;

/// The windows a meter-read account's own samples pace (the fold's windows, crate::modes `pace_window` reads them).
const PACE_WINDOWS: [(&str, f64); 3] = [("1h", 3600.0), ("2h", 7200.0), ("24h", PACE_DAY_S)];

/// One account's fold pace from the record's `history` (`[[at, remaining fraction],...]`, oldest first): per window, the samples since its last refill inside it; spent over the span they cover.
pub(crate) fn meter_pace(
    history: &Value,
    now: f64,
    s: &Settings,
    member: Option<&str>,
    login_digest: Option<&str>,
) -> Value {
    let mut points: Vec<(f64, f64)> = history.as_array().into_iter().flatten()
        .filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?))).filter(|(t, _)| *t <= now).collect();
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    // with_history cuts at a dated refill. Otherwise require a real jump, even for a correction
    // back to full. Apply the threshold at read time so existing histories recover too.
    let jump = s.number("capacity.runway_min_refill_pct").unwrap_or(5.0) / 100.0;
    if let Some(cut) = points.windows(2).rposition(|w| w[1].1 > w[0].1 && w[1].1 >= w[0].1 + jump) {
        points.drain(..=cut);
    }
    let breaks = crate::modes::multiplier_ends(s, "antigravity", member, member, login_digest);
    json!(PACE_WINDOWS.iter().map(|(word, secs)| {
        let inside: Vec<(f64, f64)> = points.iter().copied().filter(|(t, _)| *t >= now - secs).collect();
        let (span, raw_spent, count) = if inside.len() < 2
            || !crate::publisher::fold::straddles_break(inside[0].0, inside[inside.len() - 1].0, &breaks)
        {
            let span = match (inside.first(), inside.last()) { (Some(a), Some(b)) => b.0 - a.0, _ => 0.0 };
            let drop = if inside.len() >= 2 { ((inside[0].1 - inside[inside.len() - 1].1) * 100.0).max(0.0) } else { 0.0 };
            (span, drop, inside.len())
        } else {
            let (mut span, mut drop, mut seg_start, mut valid_pts) = (0.0, 0.0, 0usize, 0usize);
            for i in 1..=inside.len() {
                let end_seg = i == inside.len()
                    || crate::publisher::fold::straddles_break(inside[i - 1].0, inside[i].0, &breaks);
                if end_seg {
                    let seg = &inside[seg_start..i];
                    if seg.len() >= 2 {
                        span += seg[seg.len() - 1].0 - seg[0].0;
                        drop += ((seg[0].1 - seg[seg.len() - 1].1) * 100.0).max(0.0);
                        valid_pts += seg.len();
                    }
                    seg_start = i;
                }
            }
            (span, drop, valid_pts)
        };
        let (spent, why) = if count < 2 || span < secs / 2.0 {
            (None, Some(format!("the meter's samples cover {:.1}h of {word}", span / 3600.0)))
        } else {
            (Some(raw_spent), None)
        };
        json!({"window": word, "seconds": secs, "spent": spent, "pct_per_h": spent.map(|s| s / (span / 3600.0)), "floor": false,
               "short": [], "idle": [], "stale_base": [], "why": why})
    }).collect::<Vec<_>>())
}

/// What every login of the usage record at `root` burned together over its last day, as a fraction of one login's week: the
/// seats' own pace, whichever login they ran on. None when the record does not stand, when any login's day is not measured
/// (a missing one is never counted as zero), or when nothing burned.
pub(crate) fn joint_pace(root: &Path, s: &Settings, now: f64) -> Option<f64> {
    let doc = load(root, s).ok().flatten()?;
    let max_age = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    if doc["bucket"].as_str().is_some_and(|b| b != s.text("autoswitch.agy_weekly_bucket")) || !(0.0..=max_age).contains(&(now - doc["at"].as_f64()?)) {
        return None;
    }
    let digests: BTreeMap<&str, &str> = doc["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["name"].as_str()?, r["login_digest"].as_str().filter(|d| !d.is_empty())?)))
        .collect();
    let mut spent = 0.0;
    for login in logins(s, &doc) {
        let day = |name: &String| meter_pace(&doc["history"][name], now, s, Some(name), digests.get(name.as_str()).copied()).as_array()?.iter()
            .find(|w| w["seconds"].as_f64() == Some(PACE_DAY_S))?["pct_per_h"].as_f64();
        spent += login.iter().find_map(day)? * (PACE_DAY_S / 3600.0) / 100.0;
    }
    (spent > 0.0).then_some(spent)
}

fn with_history_window(mut doc: Value, prev: Option<&Value>, s: &Settings, now: f64, window_min: f64) -> Value {
    let keep = s.number("autoswitch.agy_usage_history_s").unwrap_or(86_400.0);
    let mut out = serde_json::Map::new();
    let prev = prev.filter(|p| p["bucket"] == doc["bucket"]);
    let prior: BTreeMap<_, _> = prev.and_then(|p| p["accounts"].as_array()).into_iter().flatten()
        .filter_map(|r| Some((r["name"].as_str()?, r))).collect();
    for row in doc["accounts"].as_array_mut().into_iter().flatten() {
        let Some(name) = row["name"].as_str().map(str::to_owned) else { continue };
        let old = prior.get(name.as_str()).copied();
        // A legacy record has no ID. Never inherit a different known account's history under a reused name.
        let changed = old.and_then(|r| r["account_id"].as_str()).zip(row["account_id"].as_str()).is_some_and(|(a, b)| a != b);
        let mut samples: Vec<Value> = prev.filter(|_| !changed).and_then(|p| p["history"][&name].as_array()).into_iter().flatten()
            .filter(|p| p.get(0).and_then(Value::as_f64).is_some_and(|t| t >= now - keep && t <= now)).cloned().collect();
        if row["why"].as_str().is_some_and(|w| !w.is_empty()) {
            // Orca may leave old numbers on an unsuccessful read. Neither those nor a retry are new samples.
            // Preserve only the reset evidence of the history tail, never a switchable reading on this row.
            if let (Some(p), Some(last), Some(point)) = (prev, old, samples.last()) {
                if let Some(window) = last.get("history_window") {
                    row["history_window"] = window.clone();
                } else if last["why"].is_null() && read_at(last, p) == point[0].as_f64() && last["remaining"] == point[1] {
                    row["history_window"] = json!({"at":point[0], "group":last["group"], "resets_at":last["resets_at"],
                                                   "five_resets_at":last["five_resets_at"]});
                }
            }
        } else if let Some(left) = row["remaining"].as_f64() {
            let at = row["read_at"].as_f64().unwrap_or(now);
            let newest = samples.last().and_then(|p| p.get(0)).and_then(Value::as_f64);
            if (now - keep..=now).contains(&at) && newest.is_none_or(|n| at > n) {
                // Only here do we have both reset dates, including the last good one across missed polls.
                // A full, untouched login continually reports a full window from the read, not a dated refill.
                if let (Some(last), Some(point), Some(reset)) = (old, samples.last(), row["resets_at"].as_f64()) {
                    let window = last.get("history_window").unwrap_or(last);
                    let tolerance = s.number("evenpace.reset_tolerance_s").unwrap_or(300.0);
                    if let (Some(prior_reset), Some(t)) = (window["resets_at"].as_f64(), newest) {
                        let rolling = point[1].as_f64() == Some(1.0) && prior_reset - t >= window_min * 60.0 - tolerance;
                        if !rolling && reset > at && prior_reset > t && reset > prior_reset + tolerance {
                            samples.clear();
                        }
                    }
                } else if let (Some(last), Some(t)) = (old, newest) {
                    if row["resets_at"].is_null() {
                        let window = last.get("history_window").unwrap_or(last);
                        if let Some(prior_reset) = window["resets_at"].as_f64() {
                            if prior_reset > t && prior_reset <= at {
                                samples.clear();
                            }
                        }
                    }
                }
                samples.push(json!([at, left]));
            }
        }
        out.insert(name, Value::Array(samples));
    }
    doc["history"] = Value::Object(out);
    doc
}

/// `doc` with the history it carries forward from `prev` (the record this pass replaces): every account's samples younger
/// than `autoswitch.agy_usage_history_s`, and each account's reading at its own read time when that is newer than its
/// last sample (an old Orca reading repeated by this pass is no new sample). Sibling records under `doc["buckets"]`
/// (`3p-weekly`, `3p-5h`) carry their own history in the exact same shape.
pub fn with_history(doc: Value, prev: Option<&Value>, s: &Settings, now: f64) -> Value {
    let mut doc = with_history_window(doc, prev, s, now, WEEK_MIN);
    if let Some(buckets) = doc.as_object_mut().and_then(|o| o.remove("buckets")) {
        if let Value::Object(map) = buckets {
            let mut updated = serde_json::Map::new();
            for (id, sub) in map {
                let prev_sub = prev.and_then(|p| p.get("buckets")).and_then(|b| b.get(&id));
                let window_min = if id.ends_with("-5h") { FIVE_HOUR_MIN } else { WEEK_MIN };
                updated.insert(id, with_history_window(sub, prev_sub, s, now, window_min));
            }
            doc["buckets"] = Value::Object(updated);
        } else {
            doc["buckets"] = buckets;
        }
    }
    doc
}

/// The accounts some agent's live process may draw on: those held (by name), or all of them where one process's login
/// cannot be told. Why it matters: agy reads its login once, at start, so a process started before Orca's selection moved
/// draws the earlier account.
enum Drawn {
    Some(std::collections::BTreeSet<String>),
    Any,
}

fn drawn_accounts(root: &Path, s: &Settings, seats: &dyn crate::autoswitch::Seams, doc: &Value) -> Drawn {
    let Ok(records) = seats.records() else { return Drawn::Any };
    let homes = agy::accounts(&s.words("autoswitch.agy_accounts"));
    let state = crate::autoswitch::read_doc_with(root, s).ok().flatten().unwrap_or(Value::Null);
    let selected: &[Value] = state["agy_selected"].as_array().map_or(&[], Vec::as_slice);
    let mut held = std::collections::BTreeSet::new();
    seats.begin_pass();
    for (seat, rec) in &records {
        let Some(cmd) = rec["agent_cmd"].as_str().filter(|c| agy::binary_of(c).is_some()) else { continue };
        // Only a proved absence clears a record: an unread or ambiguous process counts as running.
        if matches!(seats.agy_live(seat, rec), Ok(None)) {
            continue;
        }
        if !agy::runs_ambient(cmd) {
            let Some(home) = agy::account_of(&homes, cmd) else { return Drawn::Any };
            held.insert(home.name.clone());
            continue;
        }
        let Some(ids) = rec["started_at"].as_f64().and_then(|at| selected_at(selected, at)) else { return Drawn::Any };
        held.extend(doc["accounts"].as_array().into_iter().flatten()
            .filter(|r| r["account_id"].as_str().is_some_and(|id| ids.contains(&id)))
            .filter_map(|r| r["name"].as_str().map(str::to_owned)));
    }
    seats.end_pass();
    Drawn::Some(held)
}

/// The Orca login(s) a process of the default home begun at `at` may have started on, from the switch's `agy_selected`
/// (`[id, first seen, last seen]`): the one seen selected then; both neighbours when it began between two passes. None
/// before the oldest selection kept.
fn selected_at(selected: &[Value], at: f64) -> Option<Vec<&str>> {
    let i = selected.iter().rposition(|e| e[1].as_f64().is_some_and(|t| t <= at))?;
    let after = selected[i][2].as_f64().is_some_and(|t| at > t);
    Some([Some(&selected[i]), selected.get(i + 1).filter(|_| after)].into_iter().flatten().filter_map(|e| e[0].as_str()).collect())
}

/// Say on each row whether anybody draws on its account: `idle` for one neither selected nor held, `held` for one a
/// process holds. A held reading stays held until the account is read again or its week resets.
fn mark_idle(doc: &mut Value, prev: Option<&Value>, drawn: &Drawn, now: f64) {
    let mark = |doc: &mut Value, prev: Option<&Value>| {
        for row in doc["accounts"].as_array_mut().into_iter().flatten() {
            let Some(name) = row["name"].as_str().map(str::to_owned) else { continue };
            let holds = match drawn {
                Drawn::Any => true,
                Drawn::Some(held) => held.contains(&name),
            };
            let unread_since_held = prev.and_then(|p| p["accounts"].as_array()).into_iter().flatten()
                .any(|r| r["name"] == name.as_str() && r["held"] == true && r["read_at"] == row["read_at"])
                && row["resets_at"].as_f64().is_none_or(|at| at > now);
            let held = holds || unread_since_held;
            row["held"] = json!(held);
            row["idle"] = json!(!held && row["ambient"] != true);
        }
    };
    if let Some(buckets) = doc.get_mut("buckets").and_then(Value::as_object_mut) {
        for (id, sub) in buckets {
            mark(sub, prev.and_then(|p| p["buckets"].get(id)));
        }
    }
    mark(doc, prev);
}

/// The agy usage pass on duty 5's clock (see the module doc).
pub struct Pass {
    root: PathBuf,
    exec: Exec,
    /// Optional Orca CLI exec seam (bound by the live front via [`Pass::with_orca`]); when present under
    /// `autoswitch.agy_source = "auto"`, Orca accounts are discovered automatically with legacy fallback.
    orca: Option<Exec>,
    /// The agents' records and live processes (the front binds them): what says an account nobody draws on.
    seats: Option<crate::autoswitch::Bound>,
    /// Said once per start that agy is not installed.
    told_off: std::sync::atomic::AtomicBool,
    /// Passes in a row in which a failed registered home read fell back to a kept reading inside its bound.
    missed: std::sync::atomic::AtomicU32,
    /// Seconds until the next retry while a kept fallback reading is inside its bound (`f64::NAN` = full poll).
    retry_s: std::sync::atomic::AtomicU64,
}

/// Base retry delay after a failed home read covered by a kept reading; doubles while still inside the bound.
const MISSED_RETRY_S: f64 = 60.0;

/// Both meter and switch obey explicit legacy, even if the configured Orca list was retained for later.
/// Otherwise return the configured IDs and whether Orca is required rather than discovered opportunistically.
/// `usage.meters` orca requires it too, over a legacy source.
pub(crate) fn orca_config(s: &Settings, can_discover: bool) -> Option<(Vec<String>, bool)> {
    let source = s.text("autoswitch.agy_source");
    let only_orca = s.text("usage.meters") == "orca";
    if source == "legacy" && !only_orca {
        return None;
    }
    let ids = s.words("autoswitch.agy_orca_accounts");
    let required = only_orca || source == "orca" || !ids.is_empty();
    (required || can_discover).then_some((ids, required))
}

impl Pass {
    pub fn new(root: &Path, exec: Exec) -> Pass {
        Pass {
            root: root.to_path_buf(),
            exec,
            orca: None,
            seats: None,
            told_off: Default::default(),
            missed: Default::default(),
            retry_s: std::sync::atomic::AtomicU64::new(f64::NAN.to_bits()),
        }
    }

    fn clear_retry(&self) {
        self.missed.store(0, std::sync::atomic::Ordering::Relaxed);
        self.retry_s.store(f64::NAN.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Bind an Orca CLI exec seam for automatic Orca account discovery (`autoswitch.agy_source = "auto"`).
    pub fn with_orca(mut self, orca: Exec) -> Pass {
        self.orca = Some(orca);
        self
    }

    /// Bind the agents' records and their live processes: without them no account is ever said to be drawn on by nobody.
    pub fn with_seats(mut self, seats: crate::autoswitch::Bound) -> Pass {
        self.seats = Some(seats);
        self
    }

    fn write_and_summarize(&self, s: &Settings, raw_doc: Value, now: f64) -> Result<Vec<String>, String> {
        let prev = load(&self.root, s).ok().flatten();
        let mut raw_doc = raw_doc;
        if let Some(seats) = &self.seats {
            let drawn = drawn_accounts(&self.root, s, &**seats, &raw_doc);
            mark_idle(&mut raw_doc, prev.as_ref(), &drawn, now);
        }
        let doc = with_history(raw_doc, prev.as_ref(), s, now);
        let path = record_path(&self.root, s);
        crate::orcaread::write_record(&path, &doc).map_err(|e| format!("agy usage record not written ({e})"))?;
        Ok(doc["accounts"].as_array().into_iter().flatten().map(|r| match r["remaining"].as_f64() {
            Some(f) => format!("{} {:.1}% weekly left", r["name"].as_str().unwrap_or("?"), 100.0 * f),
            None => format!("{} UNKNOWN ({})", r["name"].as_str().unwrap_or("?"), r["why"].as_str().unwrap_or("no reason")),
        }).collect())
    }

    /// Seconds from the last pass to the next one, `poll` being `autoswitch.agy_usage_poll_s`.
    pub fn next_in(&self, poll: f64) -> f64 {
        let retry = f64::from_bits(self.retry_s.load(std::sync::atomic::Ordering::Relaxed));
        if retry.is_finite() && retry > 0.0 { poll.min(retry) } else { poll }
    }

    /// One pass at `now`: what it wrote, or why it could not.
    pub fn tick(&self, now: f64) -> Result<Vec<String>, String> {
        let s = Settings::load(&self.root)?;
        if s.meter_off("autoswitch.agy_enabled").is_some() {
            self.clear_retry();
            return Ok(Vec::new());
        }
        let timeout = s.number("autoswitch.agy_usage_timeout_s").unwrap_or(60.0);
        if let Some((orca_cfg, force_orca)) = orca_config(&s, self.orca.is_some() && fleetd_bones::panehost::orca_used(&self.root)) {
            let bucket = s.text("autoswitch.agy_weekly_bucket");
            let orca_exe = s.text("seats.orca_exe");
            let orca_exec = self.orca.as_ref().unwrap_or(&self.exec);
            match orca_list_with_doc(&**orca_exec, &orca_exe, timeout, &orca_cfg, &bucket) {
                Ok((raw_doc, mut listing)) if !listing.accounts.is_empty() => {
                    let mut extras: BTreeMap<String, OrcaListing> = BTreeMap::new();
                    for extra in EXTRA_BUCKETS {
                        if extra != bucket {
                            if let Ok(elisting) = parse_orca_list(&raw_doc, &orca_cfg, extra) {
                                extras.insert(extra.to_owned(), elisting);
                            }
                        }
                    }
                    let kept = load(&self.root, &s).ok().flatten();
                    let next = s.number("autoswitch.agy_usage_poll_s").unwrap_or(900.0);
                    let (notes, extra_notes, min_fallback_rem) =
                        reread_old_with_extras(&*self.exec, &s, kept.as_ref().map(|k| (k, next)), &mut listing, &mut extras, now);
                    if let Some(rem) = min_fallback_rem {
                        let n = self.missed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        let backoff = MISSED_RETRY_S * 2.0_f64.powi((n.saturating_sub(1)).min(10) as i32);
                        self.retry_s.store(backoff.min(rem).to_bits(), std::sync::atomic::Ordering::Relaxed);
                    } else {
                        self.clear_retry();
                    }
                    return self.write_and_summarize(
                        &s,
                        orca_record_with_extras(&s, &listing, &notes, &extras, &extra_notes, now),
                        now,
                    );
                }
                Ok(_) if force_orca => {
                    self.clear_retry();
                    return Ok(Vec::new());
                }
                Err(why) if force_orca => {
                    self.clear_retry();
                    return Err(why);
                }
                Ok(_) | Err(_) => {
                    self.clear_retry();
                    // Graceful compatibility fallback to legacy autoswitch.agy_accounts when Orca has no accounts.
                }
            }
        }

        let accts = agy::accounts(&s.words("autoswitch.agy_accounts"));
        if accts.is_empty() {
            return Ok(Vec::new());
        }
        let binary = s.text("autoswitch.agy_binary");
        let seen: BTreeMap<String, Result<Value, String>> = accts.iter()
            .map(|a| (a.name.clone(), agy::usage_doc(&*self.exec, &accts, a, &binary, timeout)))
            .collect();
        // No program, none named by a setting, and no record ever written: the meter has no subject here, so it is off.
        // A record on file means it was read here once, and a program gone since then is recorded as UNKNOWN.
        let not_installed = seen.values().all(|r| matches!(r, Err(why) if why.contains("did not run (No such file or directory")));
        if not_installed
            && !s.overridden("autoswitch.agy_accounts")
            && !s.overridden("autoswitch.agy_binary")
            && matches!(load(&self.root, &s), Ok(None))
        {
            let first = !self.told_off.swap(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(first.then(|| format!("{binary} is not installed: the agy usage meter is off")).into_iter().collect());
        }
        self.write_and_summarize(&s, record(&s, &accts, &seen, now), now)
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let poll = Settings::load(&self.root).ok().and_then(|s| s.number("autoswitch.agy_usage_poll_s")).unwrap_or(900.0);
        let got = self.tick(now);
        ctx.wake_in(safe_duration(self.next_in(poll), 1.0, 86_400.0, 900.0));
        match got {
            Ok(said) if said.is_empty() => Outcome::Unchanged,
            Ok(said) => {
                ctx.emit("agy-usage", "antigravity", json!({"said": said}));
                Outcome::Changed
            }
            Err(why) => Outcome::Failed(why),
        }
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn an_absent_agy_is_off_said_once_and_one_that_was_read_stays_on_record() {
        let dir = std::env::temp_dir().join(format!("g5-agymeter-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gone: Exec = Arc::new(|argv: &[String], env: &[(String, String)], _: &Path, t: f64| {
            exec_bounded(&["/nonexistent-agy-bin".to_owned(), argv[1].clone()], env, &std::env::temp_dir(), t)
        });
        let pass = Pass::new(&dir, gone);
        let s = Settings::load(&dir).unwrap();
        assert_eq!(pass.tick(1.0).unwrap().len(), 1);
        assert!(pass.tick(2.0).unwrap().is_empty(), "said once");
        assert!(!record_path(&dir, &s).exists(), "an absent program writes no record");

        crate::orcaread::write_record(&record_path(&dir, &s), &json!({"v": RECORD_V, "at": 0.0, "accounts": []})).unwrap();
        let said = pass.tick(3.0).unwrap();
        assert!(said.iter().any(|l| l.contains("UNKNOWN") && l.contains("did not run")), "{said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_bounded_does_not_panic_on_non_finite_or_huge_timeout() {
        let argv = vec!["/nonexistent-hardening-w2-agy-bin".to_owned()];
        let cwd = std::env::temp_dir();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
            let res = exec_bounded(&argv, &[], &cwd, bad);
            assert!(res.is_err(), "missing binary must error cleanly without panicking for {bad}");
        }
    }

    // danger: login: dropping stderr on non-zero agy usage exit hides the sign-in refusal reason from agy-usage.json.
    #[test]
    fn exec_bounded_preserves_agy_usage_signin_refusal_stderr() {
        let argv = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf 'Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.\\n' >&2; exit 1".to_owned(),
        ];
        let err = exec_bounded(&argv, &[], &std::env::temp_dir(), 10.0).expect_err("non-zero exit must error");
        assert!(err.contains("exited 1: Error: Please sign in to view account usage"), "{err}");
        let classified = fleetd_seats::health::agy_login_refusal_text(&err).expect("refusal must classify");
        assert!(classified.contains("Please sign in to view account usage"), "{classified}");
    }

    #[test]
    fn pass_run_does_not_panic_on_huge_poll_setting() {
        struct Probe {
            pass: Pass,
            tx: std::sync::mpsc::Sender<bool>,
        }
        impl Body for Probe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.pass.run(ctx)
                }));
                let ok = matches!(&res, Ok(Outcome::Unchanged));
                let _ = self.tx.send(ok);
                res.unwrap_or_else(|_| Outcome::Failed("panicked".into()))
            }
        }

        let dir = std::env::temp_dir().join(format!("g5-w2-agymeter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"autoswitch.agy_enabled": false, "autoswitch.agy_usage_poll_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let loaded = Settings::load(&dir).expect("load the fixture settings");
        assert!(loaded.number("autoswitch.agy_usage_poll_s").is_some_and(|secs| secs > u64::MAX as f64));
        assert!(!loaded.flag("autoswitch.agy_enabled"));

        let bones = fleetd_bones::Bones::start_in(&dir, &|_| None).expect("start the clock");
        let (tx, rx) = std::sync::mpsc::channel();
        let exec: Exec = Arc::new(|_, _, _, _| panic!("the disabled pass must not probe"));
        let pass = Pass::new(&dir, exec);
        bones
            .mount(
                "timer:pass:agy-usage",
                fleetd_bones::clock::Mount {
                    inputs: vec![],
                    due_in: None,
                    at_start: true,
                    doc: "hardening w2 agymeter probe".into(),
                    body: Box::new(Probe { pass, tx }),
                },
            )
            .expect("mount the registered agymeter timer");
        let ok = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("probe ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "agymeter Pass::run must not panic on huge poll setting");
    }
}

#[cfg(test)]
mod exhausted_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BASE_NOW: f64 = 1_797_600_000.0;
    const HOUR_S: f64 = 3600.0;
    const MAX_AGE_S: f64 = 1200.0;
    const POLL_S: f64 = 900.0;
    const ACCT1_ID: &str = "orca-id-acct1";
    const ACCT2_ID: &str = "orca-id-acct2";

    fn fixture_settings() -> Settings {
        let mut map = serde_json::Map::new();
        map.insert("autoswitch.agy_usage_max_age_s".into(), json!(MAX_AGE_S));
        map.insert("autoswitch.agy_usage_poll_s".into(), json!(POLL_S));
        map.insert("autoswitch.agy_weekly_bucket".into(), json!("gemini-weekly"));
        map.insert(
            "autoswitch.agy_accounts".into(),
            json!(["acct1=", "acct2=HOME=/h/agy-homes/acct2"]),
        );
        Settings::from_doc(map)
    }

    fn fixture_listing(now: f64, acct2_active: bool) -> OrcaListing {
        let mut readings = BTreeMap::new();
        readings.insert(
            ACCT1_ID.to_owned(),
            Ok(OrcaReading {
                remaining: 0.24,
                resets_at: Some(now + 110.0 * HOUR_S),
                five_hour: Some(0.72),
                five_resets_at: Some(now + 1.5 * HOUR_S),
                group: Some("Gemini Models".into()),
                updated_at: Some(now - 30.0),
            }),
        );
        readings.insert(
            ACCT2_ID.to_owned(),
            Ok(OrcaReading {
                remaining: 0.01,
                resets_at: Some(now - 20.0 * HOUR_S),
                five_hour: Some(1.0),
                five_resets_at: None,
                group: Some("Gemini Models".into()),
                updated_at: Some(now - 30.0 * HOUR_S),
            }),
        );
        OrcaListing {
            accounts: vec![
                OrcaAccount {
                    id: ACCT1_ID.to_owned(),
                    name: "acct1".into(),
                    email: None,
                    active: !acct2_active,
                    login_digest: None,
                },
                OrcaAccount {
                    id: ACCT2_ID.to_owned(),
                    name: "acct2".into(),
                    email: None,
                    active: acct2_active,
                    login_digest: None,
                },
            ],
            active_id: Some(if acct2_active { ACCT2_ID } else { ACCT1_ID }.to_owned()),
            readings,
        }
    }

    fn kept_doc(read_at: f64, remaining: f64, resets_at: Option<f64>, ambient: bool) -> Value {
        json!({
            "v": RECORD_V,
            "at": read_at,
            "bucket": "gemini-weekly",
            "source": "orca",
            "accounts": [
                {
                    "account_id": ACCT2_ID,
                    "name": "acct2",
                    "ambient": ambient,
                    "remaining": remaining,
                    "resets_at": resets_at,
                    "five_hour": 1.0,
                    "five_resets_at": null,
                    "group": "Gemini Models",
                    "read_at": read_at,
                    "source": "agy usage --json (acct2)",
                    "why": null
                }
            ]
        })
    }

    fn agy_json(remaining: f64, reset_at: f64, five_reset: f64) -> String {
        let stamp = crate::clock::utc_stamp;
        json!({
            "status": "SUCCESS",
            "command": {
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [
                            {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": remaining, "reset_time": stamp(reset_at)},
                            {"id": "gemini-5h", "window": "5h", "remaining_fraction": 1.0, "reset_time": stamp(five_reset)}
                        ]
                    }]
                }
            }
        })
        .to_string()
    }

    #[test]
    fn exhausted_non_ambient_account_skips_reread_until_reset() {
        let s = fixture_settings();
        let reset = BASE_NOW + 31.6 * HOUR_S;
        let kept = kept_doc(BASE_NOW - 3.0 * HOUR_S, 0.0, Some(reset), false);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let exec = move |_: &[String], _: &[(String, String)], _: &Path, _: f64| -> Result<String, String> {
            count.fetch_add(1, Ordering::SeqCst);
            panic!("exhausted non-ambient account with future resets_at must not re-run agy CLI");
        };

        let mut listing = fixture_listing(BASE_NOW, false);
        let notes = reread_old(&exec, &s, Some((&kept, POLL_S)), &mut listing, BASE_NOW);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let reading = listing.readings[ACCT2_ID].as_ref().expect("kept exhausted reading");
        assert_eq!(reading.remaining, 0.0);
        assert_eq!(reading.resets_at, Some(reset));
        assert_eq!(reading.updated_at, Some(BASE_NOW));
        assert_eq!(
            notes[ACCT2_ID],
            RowNote { source: Some("agy usage --json (acct2)".into()), why: None }
        );

        // The emitted record stays fresh with why=null and continues skipping CLI spawns on later passes.
        let written = orca_record(&s, &listing, &notes, BASE_NOW);
        let row = written["accounts"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["account_id"] == ACCT2_ID))
            .expect("acct2 row");
        assert!(row["why"].is_null(), "exhausted carried-forward row must have no stale why: {row}");
        assert!(row_old(row, &written, BASE_NOW, MAX_AGE_S).is_none(), "carried-forward row must be fresh: {row}");

        let later = BASE_NOW + 2.0 * HOUR_S;
        let mut later_listing = fixture_listing(later, false);
        let later_notes = reread_old(&exec, &s, Some((&written, POLL_S)), &mut later_listing, later);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(later_listing.readings[ACCT2_ID].as_ref().expect("still kept").remaining, 0.0);
        assert!(later_notes[ACCT2_ID].why.is_none());
    }

    #[test]
    fn exhausted_non_ambient_account_rereads_immediately_at_and_after_reset() {
        let s = fixture_settings();
        let reset = BASE_NOW + 10.0 * HOUR_S;
        let new_reset = reset + 168.0 * HOUR_S;

        // Even when cached 100s before reset (inside max_age_s), reaching now == reset refreshes immediately.
        let just_before = kept_doc(reset - 100.0, 0.0, Some(reset), false);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let exec = move |_: &[String], _: &[(String, String)], _: &Path, _: f64| -> Result<String, String> {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(agy_json(1.0, new_reset, reset + 5.0 * HOUR_S))
        };

        let mut at_reset = fixture_listing(reset, false);
        let _notes = reread_old(&exec, &s, Some((&just_before, 0.0)), &mut at_reset, reset);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "must refresh immediately when now == resets_at");
        let fresh = at_reset.readings[ACCT2_ID].as_ref().expect("refreshed reading");
        assert_eq!(fresh.remaining, 1.0);
        assert_eq!(fresh.updated_at, Some(reset));

        // Past reset with an older cached entry also refreshes immediately.
        let stale_before = kept_doc(reset - 2.0 * HOUR_S, 0.0, Some(reset), false);
        let after = reset + 60.0;
        let mut after_reset = fixture_listing(after, false);
        let _notes = reread_old(&exec, &s, Some((&stale_before, POLL_S)), &mut after_reset, after);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "must refresh immediately when now > resets_at");
        assert_eq!(after_reset.readings[ACCT2_ID].as_ref().expect("refreshed").remaining, 1.0);
    }

    #[test]
    fn non_exhausted_account_still_refreshes_after_max_age() {
        let s = fixture_settings();
        let reset = BASE_NOW + 31.6 * HOUR_S;
        let kept = kept_doc(BASE_NOW - MAX_AGE_S - 60.0, 0.25, Some(reset), false);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let exec = move |_: &[String], _: &[(String, String)], _: &Path, _: f64| -> Result<String, String> {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(agy_json(0.20, reset, BASE_NOW + 5.0 * HOUR_S))
        };

        let mut listing = fixture_listing(BASE_NOW, false);
        let _notes = reread_old(&exec, &s, Some((&kept, 0.0)), &mut listing, BASE_NOW);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "non-exhausted account must still refresh past max_age_s");
        assert_eq!(listing.readings[ACCT2_ID].as_ref().expect("refreshed").remaining, 0.20);
    }

    #[test]
    fn exhausted_account_without_valid_future_reset_or_ambient_still_refreshes_after_max_age() {
        let s = fixture_settings();
        let future = BASE_NOW + 31.6 * HOUR_S;
        let cases = [
            ("missing resets_at", kept_doc(BASE_NOW - MAX_AGE_S - 60.0, 0.0, None, false), false),
            ("past resets_at", kept_doc(BASE_NOW - MAX_AGE_S - 60.0, 0.0, Some(BASE_NOW - 10.0), false), false),
            ("ambient account", kept_doc(BASE_NOW - MAX_AGE_S - 60.0, 0.0, Some(future), true), true),
        ];

        for (label, kept, active) in cases {
            let calls = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&calls);
            let exec = move |_: &[String], _: &[(String, String)], _: &Path, _: f64| -> Result<String, String> {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(agy_json(0.5, future, BASE_NOW + 5.0 * HOUR_S))
            };
            let mut listing = fixture_listing(BASE_NOW, active);
            let _notes = reread_old(&exec, &s, Some((&kept, 0.0)), &mut listing, BASE_NOW);
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{label} must still refresh past max_age_s");
        }
    }

    #[test]
    fn shared_home_carried_forward_skips_reread_until_reset_or_invalidation() {
        let s = fixture_settings();
        let reset = BASE_NOW + 31.6 * HOUR_S;
        let old_orca_at = BASE_NOW - 0.6 * HOUR_S;
        let make_listing = |now: f64, acct1_active: bool, acct2_fresh: bool, acct1_rem: f64, acct1_updated: f64| {
            let mut readings = BTreeMap::new();
            readings.insert(
                ACCT1_ID.to_owned(),
                Ok(OrcaReading {
                    remaining: acct1_rem,
                    resets_at: Some(reset),
                    five_hour: Some(0.4),
                    five_resets_at: Some(BASE_NOW + 1.0 * HOUR_S),
                    group: Some("Gemini Models".into()),
                    updated_at: Some(acct1_updated),
                }),
            );
            readings.insert(
                ACCT2_ID.to_owned(),
                Ok(OrcaReading {
                    remaining: 0.99,
                    resets_at: Some(now + 140.0 * HOUR_S),
                    five_hour: Some(1.0),
                    five_resets_at: Some(now + 4.0 * HOUR_S),
                    group: Some("Gemini Models".into()),
                    updated_at: Some(if acct2_fresh { now - 60.0 } else { now - MAX_AGE_S - 300.0 }),
                }),
            );
            OrcaListing {
                accounts: vec![
                    OrcaAccount { id: ACCT1_ID.to_owned(), name: "acct1".into(), email: None, active: acct1_active, login_digest: None },
                    OrcaAccount { id: ACCT2_ID.to_owned(), name: "acct2".into(), email: None, active: !acct1_active, login_digest: None },
                ],
                active_id: Some(if acct1_active { ACCT1_ID } else { ACCT2_ID }.to_owned()),
                readings,
            }
        };

        // First pass: acct1's home holds acct2's login -> 1 live CLI probe for acct1, writes carried-forward source.
        let acct1_calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&acct1_calls);
        let acct2_reset = BASE_NOW + 140.0 * HOUR_S;
        let exec = move |_: &[String], env: &[(String, String)], _: &Path, _: f64| -> Result<String, String> {
            let is_acct2_home = env.iter().rev().any(|(k, v)| k == "HOME" && v == "/h/agy-homes/acct2");
            if !is_acct2_home {
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(agy_json(0.99, acct2_reset, BASE_NOW + 4.0 * HOUR_S))
        };
        let mut first = make_listing(BASE_NOW, false, true, 0.0, old_orca_at);
        let notes1 = reread_old(&exec, &s, None, &mut first, BASE_NOW);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 1, "initial pass probes acct1 home once");
        let doc1 = orca_record(&s, &first, &notes1, BASE_NOW);
        let row1 = doc1["accounts"].as_array().unwrap().iter().find(|r| r["account_id"] == ACCT1_ID).unwrap();
        assert!(row1["source"].as_str().unwrap_or("").contains("holds acct2's login now"), "{row1}");
        assert!(row1["why"].is_null(), "{row1}");

        // Second pass (autoswitch: keep_for = 0.0) & third pass (meter: keep_for = POLL_S, past five_resets_at):
        // MUST NOT re-spawn agy CLI while acct1 is inactive, before reset, and acct2 stays fresh.
        let t2 = BASE_NOW + 180.0;
        let mut second = make_listing(t2, false, true, 0.0, old_orca_at);
        let notes2 = reread_old(&exec, &s, Some((&doc1, 0.0)), &mut second, t2);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 1, "autoswitch pass must reuse kept shared-home row with 0 CLI spawns");
        assert!(notes2[ACCT1_ID].why.is_none());
        assert_eq!(second.readings[ACCT1_ID].as_ref().unwrap().remaining, 0.0);
        assert_eq!(second.readings[ACCT1_ID].as_ref().unwrap().updated_at, Some(t2));

        let t3 = BASE_NOW + 2.0 * HOUR_S;
        let doc2 = orca_record(&s, &second, &notes2, t2);
        let mut third = make_listing(t3, false, true, 0.0, old_orca_at);
        let notes3 = reread_old(&exec, &s, Some((&doc2, POLL_S)), &mut third, t3);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 1, "meter pass past max_age_s must still reuse kept shared-home row until weekly reset");
        assert_eq!(third.readings[ACCT1_ID].as_ref().unwrap().five_hour, Some(1.0), "5h bucket must refill past five_resets_at");
        assert!(notes3[ACCT1_ID].source.as_deref().unwrap_or("").contains("holds acct2's login now"));

        // Invalidation 1: weekly reset reached -> MUST re-probe live.
        let mut at_reset = make_listing(reset, false, true, 0.0, old_orca_at);
        let _ = reread_old(&exec, &s, Some((&doc2, POLL_S)), &mut at_reset, reset);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 2, "must re-probe when now >= resets_at");

        // Invalidation 2: acct2 stops being fresh -> MUST re-probe acct1 live.
        let mut acct2_stale = make_listing(t3, false, false, 0.0, old_orca_at);
        let _ = reread_old(&exec, &s, Some((&doc2, 0.0)), &mut acct2_stale, t3);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 3, "must re-probe when other account stops being fresh");

        // Invalidation 3: acct1 becomes active -> MUST re-probe live.
        let mut became_active = make_listing(t3, true, true, 0.0, old_orca_at);
        let _ = reread_old(&exec, &s, Some((&doc2, 0.0)), &mut became_active, t3);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 4, "must re-probe when account becomes active");

        // Invalidation 4: Orca delivered a newer updated_at or changed remaining -> MUST re-probe live.
        let mut newer_orca = make_listing(t3, false, true, 0.0, t2 + 10.0);
        let _ = reread_old(&exec, &s, Some((&doc2, 0.0)), &mut newer_orca, t3);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 5, "must re-probe when Orca updated_at advances");

        let mut level_changed = make_listing(t3, false, true, 0.5, old_orca_at);
        let _ = reread_old(&exec, &s, Some((&doc2, 0.0)), &mut level_changed, t3);
        assert_eq!(acct1_calls.load(Ordering::SeqCst), 6, "must re-probe when Orca remaining changes");
    }

    #[test]
    fn a_home_that_holds_another_login_is_not_asked_again_by_every_pass() {
        let s = fixture_settings();
        let listing = |now: f64, acct1_active: bool, acct2_age: f64| {
            let reading = |remaining: f64, resets_at: f64, updated_at: f64| Ok(OrcaReading {
                remaining, resets_at: Some(resets_at), five_hour: None, five_resets_at: None, group: Some("Gemini Models".into()), updated_at: Some(updated_at),
            });
            let account = |id: &str, name: &str, active: bool| OrcaAccount { id: id.to_owned(), name: name.into(), email: None, active, login_digest: None };
            OrcaListing {
                accounts: vec![account(ACCT1_ID, "acct1", acct1_active), account(ACCT2_ID, "acct2", !acct1_active)],
                active_id: Some(if acct1_active { ACCT1_ID } else { ACCT2_ID }.to_owned()),
                readings: BTreeMap::from([
                    (ACCT1_ID.to_owned(), reading(0.0, BASE_NOW - HOUR_S, BASE_NOW - 74.0 * HOUR_S)),
                    (ACCT2_ID.to_owned(), reading(0.07, BASE_NOW + 80.0 * HOUR_S, now - acct2_age)),
                ]),
            }
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let exec = move |_: &[String], env: &[(String, String)], _: &Path, _: f64| -> Result<String, String> {
            if !env.iter().rev().any(|(k, v)| k == "HOME" && v == "/h/agy-homes/acct2") {
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(agy_json(0.07, BASE_NOW + 80.0 * HOUR_S, BASE_NOW + HOUR_S))
        };
        let mut first = listing(BASE_NOW, false, 5.0);
        let notes = reread_old(&exec, &s, None, &mut first, BASE_NOW);
        let kept = orca_record(&s, &first, &notes, BASE_NOW);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        for pass in 1..=3 {
            let now = BASE_NOW + 300.0 * f64::from(pass);
            let again = reread_old(&exec, &s, Some((&kept, 0.0)), &mut listing(now, false, 5.0), now);
            assert!(again[ACCT1_ID].why.as_deref().unwrap_or("").contains("reads the same login as acct2"), "{:?}", again[ACCT1_ID].why);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "three switch passes inside the bound ask nothing");
        let asks = |keep_for: f64, now: f64, active: bool, acct2_age: f64| {
            let before = calls.load(Ordering::SeqCst);
            let _ = reread_old(&exec, &s, Some((&kept, keep_for)), &mut listing(now, active, acct2_age), now);
            calls.load(Ordering::SeqCst) - before
        };
        assert_eq!(asks(POLL_S, BASE_NOW + POLL_S, false, 5.0), 1, "the meter's own pass asks again");
        assert_eq!(asks(0.0, BASE_NOW + MAX_AGE_S + 1.0, false, 5.0), 1, "so does anybody past the bound");
        assert_eq!(asks(0.0, BASE_NOW + 300.0, true, 5.0), 1, "and once the account is the selected login");
        assert_eq!(asks(0.0, BASE_NOW + 300.0, false, MAX_AGE_S + 60.0), 1, "and once the other account's reading is old");
    }
}
