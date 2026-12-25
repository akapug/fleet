//! `rate_limits` asks every registered adapter that supplies the slot ([`PaneHost::rate_limits`]), in adapter order, and
//! answers the first reading; a host that keeps no rate-limit state (headless, tmux) is skipped, and none reporting is a
//! refusal, never an empty reading. Each Claude account row of the answer gains `login` ([`account_login`]): what its
//! home's own files name, because the host's own `email` for a profile is a label written at its first login.
//!
//! NO CREDENTIAL LEAVES HERE. The login file is read for its plan word and its `expiresAt` FIELD only; no token value is
//! kept, returned or printed.

use fleetd_infra::filecache::FileStamp;
use super::{registry, HostError, Settings};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Finite entry cap for the stat-stamped `.claude.json` / `oauth-account.json` identity cache.
const IDENTITY_CACHE_CAP: usize = 128;

type IdentityValue = Option<(String, Map<String, Value>)>;
type IdentityCacheEntry = (PathBuf, bool, FileStamp, IdentityValue);

fn identity_cache() -> &'static Mutex<Vec<IdentityCacheEntry>> {
    static CACHE: OnceLock<Mutex<Vec<IdentityCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn identity_value_bytes(val: &IdentityValue) -> usize {
    use fleetd_infra::heap::HeapSize;
    match val {
        None => 0,
        Some((email, block)) => {
            email.capacity()
                + block
                    .iter()
                    .map(|(k, v)| k.capacity() + v.heap_bytes() + std::mem::size_of::<(String, Value)>())
                    .sum::<usize>()
        }
    }
}

/// Heap census reading for the bounded stat-stamped Claude identity cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{peek, HeapSize, Reading};
    let reading = Reading::new(
        "seats.host.ratelimits.identity",
        "host/ratelimits.rs:IDENTITY_CACHE",
        "IDENTITY_CACHE_CAP",
    )
    .bound(IDENTITY_CACHE_CAP);
    match peek(identity_cache()) {
        Ok(held) => {
            let bytes: usize = held.capacity() * std::mem::size_of::<IdentityCacheEntry>()
                + held
                    .iter()
                    .map(|(p, _, _, v)| p.heap_bytes() + identity_value_bytes(v))
                    .sum::<usize>();
            vec![reading.entries(held.len()).bytes(bytes as u64)]
        }
        Err(why) => vec![reading.skipped(why)],
    }
}

pub const ACCOUNT_JSON: &str = "oauth-account.json";
pub const CLAUDE_JSON: &str = ".claude.json";
/// The Claude login file beside an account home's identity file; only its plan word and expiry field are read.
pub const LOGIN_JSON: &str = ".credentials.json";
/// The bound one identity or login file is read under: a `.claude.json` grows with its project history.
const FILE_MAX_BYTES: u64 = 64 << 20;

/// The live per-provider rate-limit state some pane host reports (its `account list` `result` block), or why none does.
/// Read-only against the host; `refresh` false asks for the held state with no usage refresh of its stale accounts.
pub fn rate_limits(settings: &dyn Settings, timeout: Option<f64>, refresh: bool) -> Result<Value, HostError> {
    let (mut refusal, mut unbuilt) = (None, None);
    for (name, build) in registry() {
        let host = match build(settings, None) {
            Ok(host) => host,
            Err(why) => {
                unbuilt.get_or_insert(HostError::unreadable(format!("{name}: {why}")));
                continue;
            }
        };
        match host.rate_limits(timeout, refresh) {
            None => continue,
            Some(Ok(reply)) => return Ok(reply),
            Some(Err(why)) => {
                refusal.get_or_insert(why);
            }
        }
    }
    Err(refusal.or(unbuilt).unwrap_or_else(|| HostError::refused("no pane host reports rate-limit state")))
}

/// [config dir]: every Claude config copy some pane host keeps, in adapter order (the native usage reader groups each by
/// its own identity file). A host that cannot be built or read keeps none.
pub fn kept_copies(settings: &dyn Settings, user_home: &Path) -> Vec<PathBuf> {
    registry().into_values().filter_map(|build| build(settings, None).ok()).flat_map(|h| h.kept_copies(user_home)).collect()
}

/// Add `login` to each Claude account row of an `account list` answer that names a home whose files name a login.
pub fn with_logins(mut reply: Value) -> Value {
    if let Some(rows) = reply.pointer_mut("/claude/accounts").and_then(Value::as_array_mut) {
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            let login = row.get("home").and_then(Value::as_str).filter(|h| !h.is_empty()).and_then(|h| account_login(Path::new(h)));
            if let Some(login) = login {
                row.insert("login".into(), login);
            }
        }
    }
    reply
}

/// What the pane host's own `rateLimits` snapshot says about one managed Claude id (never opens a login file).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum MeterReading {
    /// The host's `accounts.list` answer carried no rate-limit reading for this id.
    #[default]
    Unread,
    /// The host's rate-limit read for this id answered ok (no error), with its `updatedAt` epoch seconds if stated.
    Ok { updated_at: Option<f64> },
    /// The host's rate-limit read for this id failed or was unavailable, with its own reason (e.g. `"Sign in again"`).
    Failed { why: String, updated_at: Option<f64> },
}

impl MeterReading {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    pub fn is_unread(&self) -> bool {
        matches!(self, Self::Unread)
    }

    pub fn updated_at(&self) -> Option<f64> {
        match self {
            Self::Unread => None,
            Self::Ok { updated_at } | Self::Failed { updated_at, .. } => *updated_at,
        }
    }

    pub fn failed_why(&self) -> Option<&str> {
        match self {
            Self::Failed { why, .. } => Some(why.as_str()),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeAccount {
    pub id: String,
    pub email: Option<String>,
    pub home: Option<String>,
    pub reading: MeterReading,
    pub active: bool,
}

fn rate_limit_epoch_s(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite()).map(|at| if at > 1e11 { at / 1000.0 } else { at })
}

fn parse_meter_entry(rl: &Map<String, Value>) -> MeterReading {
    let updated_at = rate_limit_epoch_s(rl.get("updatedAt"));
    let error = match rl.get("error") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(other) if fleetd_infra::json::truthy_opt(Some(other)) => Some(other.to_string()),
        _ => None,
    };
    if let Some(why) = error {
        return MeterReading::Failed { why, updated_at };
    }
    let status = rl.get("status").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if status.is_some_and(|s| s.eq_ignore_ascii_case("ok")) {
        return MeterReading::Ok { updated_at };
    }
    if let Some(s) = status {
        let why = if s.eq_ignore_ascii_case("error") { "rate-limit status error".to_owned() } else { s.to_owned() };
        return MeterReading::Failed { why, updated_at };
    }
    let has_window = ["session", "weekly", "monthly"].iter().any(|k| {
        rl.get(*k)
            .and_then(Value::as_object)
            .and_then(|w| w.get("usedPercent"))
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
    });
    if has_window {
        return MeterReading::Ok { updated_at };
    }
    MeterReading::Unread
}

fn merge_meter_reading(prior: MeterReading, next: MeterReading) -> MeterReading {
    match (&prior, &next) {
        (MeterReading::Unread, _) => next,
        (_, MeterReading::Unread) => prior,
        _ => {
            let p_at = prior.updated_at().unwrap_or(f64::NEG_INFINITY);
            let n_at = next.updated_at().unwrap_or(f64::NEG_INFINITY);
            if n_at > p_at {
                next
            } else if p_at > n_at {
                prior
            } else if next.is_ok() && !prior.is_ok() {
                next
            } else {
                prior
            }
        }
    }
}

fn meter_reading_for(reply: &Value, id: &str, active: bool) -> MeterReading {
    let mut best = MeterReading::Unread;
    if active {
        if let Some(rl) = reply.pointer("/rateLimits/claude").and_then(Value::as_object) {
            best = merge_meter_reading(best, parse_meter_entry(rl));
        }
    }
    if let Some(rows) = reply.pointer("/rateLimits/inactiveClaudeAccounts").and_then(Value::as_array) {
        for row in rows.iter().filter_map(Value::as_object) {
            if row.get("accountId").and_then(Value::as_str) == Some(id) {
                if let Some(rl) = row.get("rateLimits").and_then(Value::as_object) {
                    best = merge_meter_reading(best, parse_meter_entry(rl));
                }
            }
        }
    }
    best
}

/// Every Claude account of an `account list` answer's `claude` block; a row with no id is skipped.
pub fn claude_accounts(reply: &Value) -> Vec<ClaudeAccount> {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let active_id = text(reply.pointer("/claude/activeAccountId"));
    reply.pointer("/claude/accounts").and_then(Value::as_array).into_iter().flatten().filter_map(|row| {
        let (id, home) = (text(row.get("id"))?, text(row.get("home")));
        let active = active_id.as_deref() == Some(id.as_str());
        let email = home
            .as_deref()
            .and_then(|h| identity(Path::new(h)).map(|(email, _)| email))
            .or_else(|| clean_email(row.get("email").unwrap_or(&Value::Null)));
        let reading = meter_reading_for(reply, &id, active);
        Some(ClaudeAccount { id, email, home, reading, active })
    }).collect()
}

/// Resolve one email address against the pane host's managed Claude accounts: pick the managed id that reads ok
/// (newest `updatedAt`, then active, then list order). When none reads ok, refuse and say why.
pub fn pick_claude_account_for_address(accounts: &[ClaudeAccount], address: &str) -> Result<ClaudeAccount, String> {
    let want = clean_email(&Value::String(address.to_owned()))
        .ok_or_else(|| format!("not a Claude account address: {address:?}"))?;
    let matches: Vec<&ClaudeAccount> = accounts
        .iter()
        .filter(|a| a.email.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&want)))
        .collect();
    if matches.is_empty() {
        return Err(format!("no managed Claude account for {want}"));
    }
    let best_ok = matches
        .iter()
        .copied()
        .filter(|a| a.reading.is_ok())
        .fold(None::<&ClaudeAccount>, |best, cur| match best {
            None => Some(cur),
            Some(prev) => {
                let prev_at = prev.reading.updated_at().unwrap_or(f64::NEG_INFINITY);
                let cur_at = cur.reading.updated_at().unwrap_or(f64::NEG_INFINITY);
                let better = cur_at > prev_at || (cur_at == prev_at && cur.active && !prev.active);
                Some(if better { cur } else { prev })
            }
        });
    if let Some(chosen) = best_ok {
        return Ok(chosen.clone());
    }
    let details: Vec<String> = matches
        .iter()
        .map(|a| match &a.reading {
            MeterReading::Failed { why, .. } => format!("{}: {why}", a.id),
            MeterReading::Unread => format!("{}: no rate-limit reading", a.id),
            MeterReading::Ok { .. } => unreachable!(),
        })
        .collect();
    Err(format!("no managed Claude id for {want} reads ok ({})", details.join("; ")))
}

fn read_plain(path: &Path) -> Option<Value> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, FILE_MAX_BYTES, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn clean_email(value: &Value) -> Option<String> {
    let email = value.as_str()?.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let valid_domain = domain.contains('.') && domain.split('.').all(|part| !part.is_empty());
    let clean_chars = !email.chars().any(|c| c.is_whitespace() || (c as u32) < 32 || c as u32 == 127);
    (!local.is_empty() && !domain.contains('@') && valid_domain && clean_chars && email.chars().any(char::is_alphanumeric))
        .then_some(email)
}

/// Read and extract `(email, identity block)` from one plain regular identity file, using the bounded
/// racy-clean stat-stamped cache for settled files so unchanged ~200-300 KiB `.claude.json` files are not
/// re-read and re-parsed on every tick.
fn read_identity_file(path: &Path, nested: bool) -> IdentityValue {
    let before = fleetd_infra::filecache::settled_file(path)?;
    if before.1 {
        let mut held = identity_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held
            .iter()
            .position(|(p, n, s, _)| p == path && *n == nested && *s == before.0)
        {
            let value = held[pos].3.clone();
            fleetd_infra::filecache::touch(&mut held, pos);
            return value;
        }
    }
    let doc = read_plain(path);
    let block = doc.and_then(|d| if nested { d.get("oauthAccount").cloned() } else { Some(d) });
    let result = match block {
        Some(Value::Object(block)) => {
            clean_email(block.get("emailAddress").unwrap_or(&Value::Null)).map(|email| (email, block))
        }
        _ => None,
    };
    if before.1 {
        if let Some((after_stamp, true)) = fleetd_infra::filecache::settled_file(path) {
            if after_stamp == before.0 {
                let mut held = identity_cache().lock().unwrap_or_else(|e| e.into_inner());
                let entry = (path.to_path_buf(), nested, before.0, result.clone());
                fleetd_infra::filecache::hold_newest(&mut held, IDENTITY_CACHE_CAP, entry, |a, b| a.0 == b.0 && a.1 == b.1);
            }
        }
    }
    result
}

/// (address, identity block) a config dir's own identity file names: the host's `oauth-account.json` first (the document itself), then `.claude.json` (its `oauthAccount`).
pub fn identity(config: &Path) -> Option<(String, Map<String, Value>)> {
    for (name, nested) in [(ACCOUNT_JSON, false), (CLAUDE_JSON, true)] {
        if let Some(found) = read_identity_file(&config.join(name), nested) {
            return Some(found);
        }
    }
    None
}

/// A plausible OAuth expiry in epoch seconds. These broad calendar bounds reject sentinels and
/// mis-scaled timestamps without guessing units or requiring that an expiry be in the future.
pub fn expiry_epoch_s(seconds: f64) -> Option<f64> {
    // 2000-01-01 through the start of 2100, exclusive at the upper end.
    (946_684_800.0..4_102_444_800.0).contains(&seconds).then_some(seconds)
}

pub fn account_login(config: &Path) -> Option<Value> {
    let (email, block) = identity(config)?;
    let kind = block.get("organizationType").and_then(Value::as_str).unwrap_or_default().to_lowercase();
    let plan = kind.strip_prefix("claude_").filter(|p| !p.is_empty()).map(str::to_owned);
    let oauth = read_plain(&config.join(LOGIN_JSON)).and_then(|d| d.get("claudeAiOauth").filter(|o| o.is_object()).map(|o| {
        (o.get("subscriptionType").cloned(), o.get("expiresAt").cloned())
    }));
    let (token_plan, exp) = oauth.unwrap_or((None, None));
    let token_plan = token_plan.as_ref().and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_lowercase);
    let exp = exp.as_ref().and_then(Value::as_f64).and_then(|ms| expiry_epoch_s(ms / 1000.0));
    let stale = matches!((&plan, &token_plan), (Some(p), Some(t)) if !(p.starts_with(t.as_str()) || t.starts_with(p.as_str())));
    Some(json!({"email": email, "plan": plan, "tokenPlan": token_plan, "stale": stale, "expires_at": exp}))
}

#[cfg(test)]
mod hardening_audit_tests {
    use super::*;

    #[test]
    fn clean_email_rejects_empty_local_whitespace_and_empty_domain_labels() {
        assert_eq!(clean_email(&json!(" User@Example.com ")), Some("user@example.com".to_owned()));
        for bad in ["@example.com", "a b@example.com", "a\tb@example.com", "a@.example.com", "a@example.com.", "a@b..example.com"] {
            assert_eq!(clean_email(&json!(bad)), None, "{bad:?}");
        }
    }

    // danger: login: duplicate Orca ids for one address must resolve to the working sign-in and refuse when none reads ok.
    #[test]
    fn claude_accounts_and_pick_take_the_id_that_reads_ok_and_refuse_when_none_does() {
        let reply = json!({
            "rateLimits": {
                "claude": {"status": "ok", "updatedAt": 1796000000000_u64, "weekly": {"usedPercent": 90, "windowMinutes": 10080}},
                "inactiveClaudeAccounts": [
                    {"accountId": "alice-dead", "rateLimits": {"status": "error", "error": "Sign in again", "updatedAt": 1796000010000_u64}},
                    {"accountId": "alice-good", "rateLimits": {"status": "ok", "updatedAt": 1796000005000_u64, "weekly": {"usedPercent": 0, "windowMinutes": 10080}}},
                    {"accountId": "bob-good", "rateLimits": {"status": "ok", "updatedAt": 1796000005000_u64, "weekly": {"usedPercent": 0, "windowMinutes": 10080}}},
                    {"accountId": "bob-dead", "rateLimits": {"status": "error", "error": "Sign in again", "updatedAt": 1796000010000_u64}},
                    {"accountId": "duo-old", "rateLimits": {"status": "ok", "updatedAt": 1796000001000_u64}},
                    {"accountId": "duo-new", "rateLimits": {"status": "ok", "updatedAt": 1796000009000_u64}},
                    {"accountId": "both-1", "rateLimits": {"status": "error", "error": "Sign in again", "updatedAt": 1796000002000_u64}},
                    {"accountId": "both-2", "rateLimits": {"status": "error", "error": "Sign in again", "updatedAt": 1796000003000_u64}},
                    {"accountId": "bad-1", "rateLimits": {"status": "error", "error": "Sign in again", "updatedAt": 1796000002000_u64}}
                ]
            },
            "claude": {
                "activeAccountId": "act-1",
                "accounts": [
                    {"id": "act-1", "email": "active@example.org"},
                    {"id": "alice-dead", "email": "alice@example.org"},
                    {"id": "alice-good", "email": "alice@example.org"},
                    {"id": "bob-good", "email": "bob@example.org"},
                    {"id": "bob-dead", "email": "bob@example.org"},
                    {"id": "duo-old", "email": "duo@example.org"},
                    {"id": "duo-new", "email": "duo@example.org"},
                    {"id": "both-1", "email": "both@example.org"},
                    {"id": "both-2", "email": "both@example.org"},
                    {"id": "bad-1", "email": "bad@example.org"},
                    {"id": "bad-2", "email": "bad@example.org"}
                ]
            }
        });
        let accounts = claude_accounts(&reply);
        // Both orders: [broken, ok] and [ok, broken] pick the copy that reads ok.
        assert_eq!(pick_claude_account_for_address(&accounts, "Alice@Example.org").unwrap().id, "alice-good");
        assert_eq!(pick_claude_account_for_address(&accounts, "bob@example.org").unwrap().id, "bob-good");
        assert_eq!(pick_claude_account_for_address(&accounts, "duo@example.org").unwrap().id, "duo-new");
        assert_eq!(pick_claude_account_for_address(&accounts, "active@example.org").unwrap().id, "act-1");

        // Both Sign in again: refused naming both.
        let both_err = pick_claude_account_for_address(&accounts, "both@example.org").unwrap_err();
        assert!(both_err.contains("both-1: Sign in again") && both_err.contains("both-2: Sign in again"), "{both_err}");

        // One Sign in again + one unread: neither reads ok, so refuse naming both.
        let err = pick_claude_account_for_address(&accounts, "bad@example.org").unwrap_err();
        assert!(err.contains("bad-1: Sign in again") && err.contains("bad-2: no rate-limit reading"), "{err}");

        // Same managed id: newer reading supersedes an older stale reading.
        let merged = merge_meter_reading(
            MeterReading::Ok { updated_at: Some(100.0) },
            MeterReading::Failed { why: "Sign in again".into(), updated_at: Some(200.0) },
        );
        assert_eq!(merged.failed_why(), Some("Sign in again"));

        // Unknown address: refused.
        let miss = pick_claude_account_for_address(&accounts, "none@example.org").unwrap_err();
        assert!(miss.contains("no managed Claude account"), "{miss}");
    }
}
