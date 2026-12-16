//! The agy (Antigravity) account meter (gen3 fleetd/agyswitch.py `save_usage`/`load_usage`, fleetd/capacity.py
//! `_agy_account_rooms`): every registered Google account's own weekly reading — from Orca's managed Antigravity
//! accounts (`orca account list --json`, keyed by Orca account ID, never reading `~/.config/orca/antigravity-accounts/vault`)
//! or legacy `agy usage --json` under `autoswitch.agy_accounts` — recorded on duty 5's clock and read back as ONE pool
//! per distinct login.
//!
//! THE CLASS (12-08 05:52Z, live `fleet capacity board`): gen3 wrote `<state root>/.state/agy-usage.json` from each
//! `fleet autoswitch` pass; the gen5 switch reads no account (its exec seam is unbound on the front) and nothing wrote
//! the record, so after the cutover acct2's only reading was a stated row 55 hours old and the antigravity family's
//! second pool read UNKNOWN forever.
//!
//! SAME-LOGIN DEDUP & ORCA SOURCE (12-13, 58fb86b2 + 409b5e2e): when two configured accounts read the same Google login
//! (same Orca account ID, or matching weekly + 5h reset instants with weekly fraction within
//! `autoswitch.agy_same_account_fraction`), they are ONE pool member: counted once (never double-counted to 187.3%),
//! emitting one pool per login with `same_account_note()`, and never switched between by autoswitch. Pool room from
//! `room()` feeds `capacity::Inputs::authorized()` (`floor(left * capacity.agy_lanes_per_100pct)` capped at
//! `capacity.agy_lanes_max`), replacing the fixed 1-lane class.
//!
//! ORCA READ TIME (12-14, lead 23:05Z): Orca re-reads only the active Antigravity account (`rateLimits.inactiveAntigravityReads`
//! is empty), so an inactive account's Orca reading is as old as its last turn active (live: 32.1h, its weekly reset 22.7h
//! past). Each Orca row carries Orca's `updatedAt` as its `read_at` and, past `autoswitch.agy_usage_max_age_s`, a `why`
//! naming its age (`orca_old`). Where `autoswitch.agy_orca_accounts` `<name>=<id>` binds the account to an
//! `autoswitch.agy_accounts` home, the pass re-reads it there by `agy usage --json` (gen3 save_usage, task/13483;
//! `reread_old`) unless that home reads another listed account's login. Every reader ages a row by its own read time
//! (`read_at`, `row_old`), never the record's.
//!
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

/// gen3 agyswitch USAGE_V: the record's version.
pub const RECORD_V: u64 = 1;
/// The most of one CLI answer kept: a few buckets or an Orca account list, well under 4 MiB.
const OUT_MAX: usize = 4 << 20;
/// The usage window the account pools pace (the bucket is the weekly one).
pub(crate) const WEEK_MIN: f64 = 7.0 * 24.0 * 60.0;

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

/// The record's path (gen3 `usage_path`).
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

/// The front's [`Exec`]: one bounded child in its own session, killed with its group at the bound; an empty env value
/// unsets that key (gen3 read_usage drops the registry-managed keys from the inherited env).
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
        Some(st) if !st.success() => Err(format!("{said} exited {}", st.code().map_or_else(|| "on a signal".into(), |c| c.to_string()))),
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
            let email = raw["email"].as_str().filter(|s| !s.is_empty()).map(crate::orcaread::mask_identity);
            accounts.push(OrcaAccount {
                id: id.to_owned(),
                name: id.to_owned(),
                email,
                active: active_id.as_deref() == Some(id),
            });
        }
    } else {
        for (alias, id) in cfg {
            let name = alias.unwrap_or_else(|| id.clone());
            if let Some(raw) = by_id.get(id.as_str()) {
                let email = raw["email"].as_str().filter(|s| !s.is_empty()).map(crate::orcaread::mask_identity);
                accounts.push(OrcaAccount {
                    id: id.clone(),
                    name,
                    email,
                    active: active_id.as_deref() == Some(id.as_str()),
                });
            } else {
                accounts.push(OrcaAccount { id: id.clone(), name, email: None, active: false });
                readings.entry(id.clone()).or_insert_with(|| Err(format!("orca account id {id} not listed by orca account list")));
            }
        }
    }

    Ok(OrcaListing { accounts, active_id, readings })
}

/// Run `orca account list --json` (falling back to `orca account list --agent antigravity --json` if needed) via `exec`.
/// Never opens `~/.config/orca/antigravity-accounts/vault`.
pub fn orca_list(exec: &agy::ExecFn, orca_exe: &str, timeout_s: f64, configured: &[String], bucket: &str) -> Result<OrcaListing, String> {
    let exe = if orca_exe.trim().is_empty() { "orca" } else { orca_exe.trim() };
    let cwd = user_home();
    let full_argv = [exe.to_owned(), "account".into(), "list".into(), "--json".into()];
    let first = exec(&full_argv, &[], &cwd, timeout_s)
        .and_then(|out| serde_json::from_str::<Value>(&out).map_err(|_| "orca account list printed no JSON".to_owned()))
        .and_then(|doc| parse_orca_list(&doc, configured, bucket));
    if first.is_ok() {
        return first;
    }
    let scoped_argv = [exe.to_owned(), "account".into(), "list".into(), "--agent".into(), "antigravity".into(), "--json".into()];
    exec(&scoped_argv, &[], &cwd, timeout_s)
        .and_then(|out| serde_json::from_str::<Value>(&out).map_err(|_| "orca account list --agent antigravity printed no JSON".to_owned()))
        .and_then(|doc| parse_orca_list(&doc, configured, bucket))
        .or(first)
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

/// One `agy usage --json` answer as the meter's reading of `bucket`, read at `now` (gen3 agyswitch `parse_usage`).
fn home_reading(doc: &Value, bucket: &str, now: f64) -> Result<OrcaReading, String> {
    let r = agy::parse_usage(doc, bucket)?;
    let (group, five) = agy::bucket_group(doc, bucket);
    Ok(OrcaReading { remaining: r.remaining.unwrap_or_default(), resets_at: r.resets_at, five_hour: five,
                     five_resets_at: r.session_resets_at, group, updated_at: Some(now) })
}

/// One account's row (gen3 `save_usage`): its name, whether it is the ambient login, and its reading (read by this pass)
/// or why none.
fn row(s: &Settings, a: &Account, got: &Result<Value, String>, now: f64) -> Value {
    let bucket = s.text("autoswitch.agy_weekly_bucket");
    let mut out = json!({"name": a.name, "ambient": a.home().is_none(), "why": null});
    reading_into(&mut out, &got.as_ref().map_err(Clone::clone).and_then(|doc| home_reading(doc, &bucket, now)));
    // gen3's row exactly: a home read by this pass was read at the record's `at`, which `read_at` falls back to.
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

/// Why Orca's reading of `a` is past `bound` (`autoswitch.agy_usage_max_age_s`) at `now`, or None while it is current or
/// names no read time. Orca re-reads only the active Antigravity account (`rateLimits.inactiveAntigravityReads` is empty,
/// 12-14), so an inactive account's reading is as old as the last time it was active.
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
    reading_into(&mut out, got);
    if let Some(source) = note.and_then(|n| n.source.as_ref()) {
        out["source"] = json!(source);
    }
    if let Some(why) = note.and_then(|n| n.why.clone()).or_else(|| got.as_ref().ok().and_then(|r| orca_old(a, r, now, bound))) {
        out["why"] = json!(why);
    }
    out
}

/// gen3 agyswitch `save_usage` (task/13483) for the accounts Orca no longer reads: each one whose Orca reading is past
/// `autoswitch.agy_usage_max_age_s` is read by `agy usage --json` under its registered home, where the owner's settings
/// bind it to one (`autoswitch.agy_orca_accounts` `<name>=<id>` naming an `autoswitch.agy_accounts` `<name>=HOME=...`).
/// A home whose reading is another listed account's login (`weekly_identity`) is not this account's reading: 12-16, Orca's
/// selection moved, acct1's home read acct2's login, and 98% was recorded as 15%. Orca reads no unselected login that a
/// running process holds, so nothing can read such an account now: its last level stands until its weekly reset, and the row
/// says how old it is. An account no setting binds is never matched to a home by guess. -> each such account's note.
pub fn reread_old(exec: &agy::ExecFn, s: &Settings, listing: &mut OrcaListing, now: f64) -> BTreeMap<String, RowNote> {
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let homes = agy::accounts(&s.words("autoswitch.agy_accounts"));
    let (binary, bucket) = (s.text("autoswitch.agy_binary"), s.text("autoswitch.agy_weekly_bucket"));
    let timeout = s.number("autoswitch.agy_usage_timeout_s").unwrap_or(60.0);
    let reset_s = s.number("autoswitch.agy_same_account_reset_s").unwrap_or(60.0);
    let frac = s.number("autoswitch.agy_same_account_fraction").unwrap_or(0.02);
    let mut notes = BTreeMap::new();
    for a in &listing.accounts {
        let Some(Ok(old)) = listing.readings.get(&a.id).cloned() else { continue };
        let Some(why) = orca_old(a, &old, now, bound) else { continue };
        let Some(home) = homes.iter().find(|h| h.name == a.name) else { continue };
        let got = agy::usage_doc(exec, &homes, home, &binary, timeout).and_then(|doc| home_reading(&doc, &bucket, now));
        let note = match got {
            Err(e) => RowNote { source: None, why: Some(format!("{why}; its registered home {} did not read ({e})", home.name)) },
            Ok(r) => {
                let ident = weekly_identity(&r.to_reading());
                let other = listing.accounts.iter().filter(|b| b.id != a.id).find(|b| {
                    let theirs = listing.readings.get(&b.id).and_then(|g| g.as_ref().ok()).filter(|rb| orca_old(b, rb, now, bound).is_none());
                    ident.as_ref().zip(theirs.and_then(|rb| weekly_identity(&rb.to_reading())))
                        .is_some_and(|(x, y)| same_login(x, &y, reset_s, frac))
                });
                match other {
                    Some(b) if old.resets_at.is_some_and(|at| at > now) => {
                        let refilled = old.five_resets_at.is_some_and(|at| at <= now);
                        let level = OrcaReading { updated_at: Some(now), five_hour: if refilled { Some(1.0) } else { old.five_hour },
                                                  five_resets_at: old.five_resets_at.filter(|_| !refilled), ..old.clone() };
                        let age_h = old.updated_at.map_or(0.0, |at| (now - at) / 3600.0);
                        listing.readings.insert(a.id.clone(), Ok(level));
                        RowNote { source: Some(format!("Orca, last read {age_h:.1}h ago: its home {} holds {}'s login now, so its last level stands until its weekly reset", home.name, b.name)), why: None }
                    }
                    Some(b) => RowNote { source: None, why: Some(format!(
                        "{why}; {}'s registered home reads the same login as {}, so its reading is not this account's", home.name, b.name)) },
                    None => {
                        listing.readings.insert(a.id.clone(), Ok(r));
                        RowNote { source: Some(format!("agy usage --json ({})", home.name)), why: None }
                    }
                }
            }
        };
        notes.insert(a.id.clone(), note);
    }
    notes
}

/// What one account's reading says about WHICH login it is: its Orca account ID (when exposed), every bucket's reset
/// instant, and the weekly fraction. Two configured accounts with the same account ID, OR whose readings agree on every
/// reset instant they both read and whose fractions agree within `autoswitch.agy_same_account_fraction`, are ONE login
/// signed in twice (12-13: acct1 0.93216 / acct2 0.93206, both weekly reset 2026-12-19T21:52:32Z, both 5h reset
/// 19:25:31Z, and the board printed "acct2 93.3% left; acct1 94% left; together 187.3%").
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

/// A failed poll is not a new sample. Only planning may use the history tail, and only
/// with its own window: a fraction alone cannot identify a login or predict a refill.
/// Project before grouping so a missed read never counts the same login twice.
fn planning_doc<'a>(doc: &'a Value, s: &Settings, now: f64) -> std::borrow::Cow<'a, Value> {
    let mut view = std::borrow::Cow::Borrowed(doc);
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    for (i, row) in doc["accounts"].as_array().into_iter().flatten().enumerate() {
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

/// The record one pass writes (gen3 `save_usage`'s doc): every registered account in registry order.
pub fn record(s: &Settings, accts: &[Account], seen: &BTreeMap<String, Result<Value, String>>, now: f64) -> Value {
    let unread = Err("not read by this pass".to_owned());
    let rows: Vec<Value> = accts.iter().map(|a| row(s, a, seen.get(&a.name).unwrap_or(&unread), now)).collect();
    json!({"v": RECORD_V, "at": now, "bucket": s.text("autoswitch.agy_weekly_bucket"), "accounts": rows})
}

/// The record one Orca pass writes: every managed Orca account in registry/Orca order, keyed by `account_id`, each row
/// with its own read time and `notes`' (`reread_old`) source or why.
pub fn orca_record(s: &Settings, listing: &OrcaListing, notes: &BTreeMap<String, RowNote>, now: f64) -> Value {
    let unread = Err("orca returned no per-account usage".to_owned());
    let bound = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let rows: Vec<Value> = listing
        .accounts
        .iter()
        .map(|a| orca_row(a, listing.readings.get(&a.id).unwrap_or(&unread), notes.get(&a.id), now, bound))
        .collect();
    json!({
        "v": RECORD_V,
        "at": now,
        "bucket": s.text("autoswitch.agy_weekly_bucket"),
        "source": "orca",
        "active_account_id": listing.active_id,
        "accounts": rows,
    })
}

/// The record at `root`: `Ok(None)` when absent, or why it did not read (gen3 `load_usage` reads those as absent; here
/// the board names why).
pub fn load(root: &Path, s: &Settings) -> Result<Option<Value>, String> {
    crate::meters::load_record(&record_path(root, s), "the agy usage record", RECORD_V, |doc| {
        if !doc["accounts"].is_array() {
            return Err("no accounts list");
        }
        doc["at"].as_f64().filter(|a| a.is_finite()).map(|_| ()).ok_or("no time")
    })
}

/// `pools` with ONE POOL PER DISTINCT AGY LOGIN (gen3 `_agy_account_rooms` + 12-13 same-login dedup):
/// two configured accounts reading the same login collapse into ONE pool whose `members` list the whole group and whose
/// `same_account_note` names the duplicate login, so the board never double-counts 93%+94%=187%.
pub fn account_pools(mut pools: Vec<Pool>, doc: &Value, s: &Settings, now: f64) -> Vec<Pool> {
    let doc = &*planning_doc(doc, s, now);
    let (Some(rows), Some(at)) = (doc["accounts"].as_array(), doc["at"].as_f64()) else { return pools };
    let groups = logins(s, doc);
    if groups.is_empty() {
        return pools;
    }
    let readings: BTreeMap<&str, &Value> = rows.iter().filter_map(|r| Some((r["name"].as_str()?, r))).collect();
    let group_of = |r: &Value| r["group"].as_str().filter(|g| !g.is_empty()).map(str::to_lowercase);
    // No account read names the model group its bucket is in, so no pool can be named for it: nothing is proven.
    let Some(fallback) = rows.iter().find_map(group_of) else { return pools };
    let max_age = s.number("autoswitch.agy_usage_max_age_s").unwrap_or(1200.0);
    let age = (now - at).max(0.0);
    let stale = (age > max_age).then(|| format!("agy usage record {} old (autoswitch.agy_usage_max_age_s {}s)", pools::span(age), max_age as i64));
    let named = crate::modes::pool_accounts(s);
    let configured_ambient: std::collections::BTreeSet<String> = agy::accounts(&s.words("autoswitch.agy_accounts"))
        .into_iter()
        .filter(|a| a.home().is_none())
        .map(|a| a.name)
        .collect();
    let group_key = |p: &Pool| p.room.get("quota_group").and_then(Value::as_str).map(str::to_lowercase);
    let is_orca = doc["source"].as_str() == Some("orca");
    // A stated row under any word the agy meter covers (`gemini`, `gemini-agy`: crate::stated::meter_family) is wall
    // evidence once the meter reads, never a second pool beside it.
    pools.retain(|p| !(p.room.get("stated") == Some(&Value::Bool(true)) && crate::stated::meter_family(&p.family, s) == "antigravity"));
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
        // When `capacity.pool_accounts` is empty (generic shipped default), an ambient login group
        // matches the pane-host pool `<group> pool` of the same quota group (whether unstamped or
        // already stamped with a member of this login group), while non-ambient published sibling
        // pools `<group> pool <acct>` still fall through to in-place replacement below.
        let is_ambient_group = login_group.iter().any(|m| {
            readings.get(m.as_str()).and_then(|r| r.get("ambient")).and_then(Value::as_bool) == Some(true)
                || configured_ambient.contains(m)
        });
        let pane_pool_name = format!("{group} pool");
        let at_pool = login_group
            .iter()
            .find_map(|member| {
                pools.iter().position(|p| named.get(&p.name) == Some(member) && group_key(p).as_deref() == Some(group.as_str()))
            })
            .or_else(|| {
                is_ambient_group.then(|| {
                    pools.iter().position(|p| {
                        group_key(p).as_deref() == Some(group.as_str())
                            && p.name == pane_pool_name
                            && !named.contains_key(&p.name)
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
        let pace = if stale.is_none() { meter_pace(&doc["history"][best], now, s) } else { json!([]) };
        let weekly = remaining.filter(|_| why.is_none() && group_of(best_got).as_ref() == Some(&group))
            .map(|f| json!({"left":100.0*f, "reset":best_got["resets_at"].as_f64(), "at":read, "pace":pace}));
        if let Some(i) = at_pool.filter(|&i| pools[i].remaining_pct.is_some() && pools[i].why.is_none()) {
            pools[i].members = login_group.clone();
            pools[i].room.insert("account".into(), json!(lead));
            pools[i].room.insert("members".into(), json!(login_group));
            if let Some(meter) = weekly {
                pools[i].room.insert("weekly_meter".into(), meter);
                if let Some(note) = best_got.get("last_good_note") {
                    pools[i].room.insert("last_good_note".into(), note.clone());
                }
            }
            if let Some(id) = lead_got["account_id"].as_str().filter(|x| !x.is_empty()) {
                pools[i].room.insert("account_id".into(), json!(id));
            }
            if let Some(note) = &note {
                pools[i].room.insert("same_account_note".into(), json!(note));
            }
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
            "name": name, "family": "antigravity", "provider": "antigravity", "scope": "shared", "pool_id": name,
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
        if let Some(note) = &note {
            pool.room.insert("same_account_note".into(), json!(note));
        }
        if let Some(id) = best_got["account_id"].as_str().filter(|x| !x.is_empty()) {
            pool.room.insert("account_id".into(), json!(id));
        }
        match at_pool {
            Some(i) => pools[i] = pool,
            None => pools.push(pool),
        }
    }
    pools
}

/// The longest window a login's samples pace: one whole day, its idle hours included.
pub(crate) const PACE_DAY_S: f64 = 86_400.0;

/// The windows a meter-read account's own samples pace (the fold's windows, crate::modes `pace_window` reads them).
const PACE_WINDOWS: [(&str, f64); 3] = [("1h", 3600.0), ("2h", 7200.0), ("24h", PACE_DAY_S)];

/// One account's fold pace from the record's `history` (`[[at, remaining fraction], ...]`, oldest first): per window, the
/// samples since its last refill inside it; spent over the span they cover. A window the samples cover less than
/// half of says why, never a rate (row af9993d1, 12-10: acct2's pool, which no pane host reads, had no pace at all).
pub fn meter_pace(history: &Value, now: f64, s: &Settings) -> Value {
    let mut points: Vec<(f64, f64)> = history.as_array().into_iter().flatten()
        .filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?))).filter(|(t, _)| *t <= now).collect();
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    // with_history cuts at a dated refill. Otherwise require a real jump, even for a correction
    // back to full. Apply the threshold at read time so existing histories recover too.
    let jump = s.number("capacity.runway_min_refill_pct").unwrap_or(5.0) / 100.0;
    if let Some(cut) = points.windows(2).rposition(|w| w[1].1 > w[0].1 && w[1].1 >= w[0].1 + jump) {
        points.drain(..=cut);
    }
    json!(PACE_WINDOWS.iter().map(|(word, secs)| {
        let inside: Vec<&(f64, f64)> = points.iter().filter(|(t, _)| *t >= now - secs).collect();
        let span = match (inside.first(), inside.last()) { (Some(a), Some(b)) => b.0 - a.0, _ => 0.0 };
        let (spent, why) = if inside.len() < 2 || span < secs / 2.0 {
            (None, Some(format!("the meter's samples cover {:.1}h of {word}", span / 3600.0)))
        } else {
            (Some(((inside[0].1 - inside[inside.len() - 1].1) * 100.0).max(0.0)), None)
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
    let mut spent = 0.0;
    for login in logins(s, &doc) {
        let day = |name: &String| meter_pace(&doc["history"][name], now, s).as_array()?.iter()
            .find(|w| w["seconds"].as_f64() == Some(PACE_DAY_S))?["pct_per_h"].as_f64();
        spent += login.iter().find_map(day)? * (PACE_DAY_S / 3600.0) / 100.0;
    }
    (spent > 0.0).then_some(spent)
}

/// `doc` with the history it carries forward from `prev` (the record this pass replaces): every account's samples younger
/// than `autoswitch.agy_usage_history_s`, and each account's reading at its own read time when that is newer than its
/// last sample (an old Orca reading repeated by this pass is no new sample).
pub fn with_history(mut doc: Value, prev: Option<&Value>, s: &Settings, now: f64) -> Value {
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
                // A full, untouched login continually reports a week from the read, not a dated refill.
                if let (Some(last), Some(point), Some(reset)) = (old, samples.last(), row["resets_at"].as_f64()) {
                    let window = last.get("history_window").unwrap_or(last);
                    let tolerance = s.number("evenpace.reset_tolerance_s").unwrap_or(300.0);
                    if let (Some(prior_reset), Some(t)) = (window["resets_at"].as_f64(), newest) {
                        let rolling = point[1].as_f64() == Some(1.0) && prior_reset - t >= WEEK_MIN * 60.0 - tolerance;
                        if !rolling && reset > at && prior_reset > t && reset > prior_reset + tolerance {
                            samples.clear();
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

/// The agy usage pass on duty 5's clock (see the module doc).
pub struct Pass {
    root: PathBuf,
    exec: Exec,
    /// Optional Orca CLI exec seam (bound by the live front via [`Pass::with_orca`]); when present under
    /// `autoswitch.agy_source = "auto"`, Orca accounts are discovered automatically with legacy fallback.
    orca: Option<Exec>,
}

/// Both meter and switch obey explicit legacy, even if the configured Orca list was retained for later.
/// Otherwise return the configured IDs and whether Orca is required rather than discovered opportunistically.
pub(crate) fn orca_config(s: &Settings, can_discover: bool) -> Option<(Vec<String>, bool)> {
    let source = s.text("autoswitch.agy_source");
    if source == "legacy" {
        return None;
    }
    let ids = s.words("autoswitch.agy_orca_accounts");
    let required = source == "orca" || !ids.is_empty();
    (required || can_discover).then_some((ids, required))
}

impl Pass {
    pub fn new(root: &Path, exec: Exec) -> Pass {
        Pass { root: root.to_path_buf(), exec, orca: None }
    }

    /// Bind an Orca CLI exec seam for automatic Orca account discovery (`autoswitch.agy_source = "auto"`).
    pub fn with_orca(mut self, orca: Exec) -> Pass {
        self.orca = Some(orca);
        self
    }

    fn write_and_summarize(&self, s: &Settings, raw_doc: Value, now: f64) -> Result<Vec<String>, String> {
        let prev = load(&self.root, s).ok().flatten();
        let doc = with_history(raw_doc, prev.as_ref(), s, now);
        let path = record_path(&self.root, s);
        crate::orcaread::write_record(&path, &doc).map_err(|e| format!("agy usage record not written ({e})"))?;
        Ok(doc["accounts"].as_array().into_iter().flatten().map(|r| match r["remaining"].as_f64() {
            Some(f) => format!("{} {:.1}% weekly left", r["name"].as_str().unwrap_or("?"), 100.0 * f),
            None => format!("{} UNKNOWN ({})", r["name"].as_str().unwrap_or("?"), r["why"].as_str().unwrap_or("no reason")),
        }).collect())
    }

    /// One pass at `now`: what it wrote, or why it could not.
    pub fn tick(&self, now: f64) -> Result<Vec<String>, String> {
        let s = Settings::load(&self.root)?;
        if s.get("autoswitch.agy_enabled").as_bool() == Some(false) {
            return Ok(Vec::new());
        }
        let timeout = s.number("autoswitch.agy_usage_timeout_s").unwrap_or(60.0);
        if let Some((orca_cfg, force_orca)) = orca_config(&s, self.orca.is_some()) {
            let bucket = s.text("autoswitch.agy_weekly_bucket");
            let orca_exe = s.text("seats.orca_exe");
            let orca_exec = self.orca.as_ref().unwrap_or(&self.exec);
            match orca_list(&**orca_exec, &orca_exe, timeout, &orca_cfg, &bucket) {
                Ok(mut listing) if !listing.accounts.is_empty() => {
                    let notes = reread_old(&*self.exec, &s, &mut listing, now);
                    return self.write_and_summarize(&s, orca_record(&s, &listing, &notes, now), now);
                }
                Ok(_) if force_orca => return Ok(Vec::new()),
                Err(why) if force_orca => return Err(why),
                Ok(_) | Err(_) => {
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
        self.write_and_summarize(&s, record(&s, &accts, &seen, now), now)
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let poll = Settings::load(&self.root).ok().and_then(|s| s.number("autoswitch.agy_usage_poll_s")).unwrap_or(900.0);
        ctx.wake_in(safe_duration(poll, 1.0, 86_400.0, 900.0));
        match self.tick(now) {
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
    fn exec_bounded_does_not_panic_on_non_finite_or_huge_timeout() {
        let argv = vec!["/nonexistent-hardening-w2-agy-bin".to_owned()];
        let cwd = std::env::temp_dir();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
            let res = exec_bounded(&argv, &[], &cwd, bad);
            assert!(res.is_err(), "missing binary must error cleanly without panicking for {bad}");
        }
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
