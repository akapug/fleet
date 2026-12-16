//! The pane host's live rate-limit state and the Claude logins it keeps (gen3 fleetd/seats/hosts/__init__.py
//! `rate_limits`/`kept_copies` over orca.py `rate_limits`, `account_login`, `kept_copies`).
//!
//! `rate_limits` asks every registered adapter that supplies the slot ([`PaneHost::rate_limits`]), in adapter order, and
//! answers the first reading; a host that keeps no rate-limit state (headless, tmux) is skipped, and none reporting is a
//! refusal, never an empty reading. Each Claude account row of the answer gains `login` ([`account_login`]): what its
//! home's own files name, because the host's own `email` for a profile is a label written at its first login.
//!
//! NO CREDENTIAL LEAVES HERE. The login file is read for its plan word and its `expiresAt` FIELD only; no token value is
//! kept, returned or printed.

use super::{registry, HostError, Settings};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Finite entry cap for the stat-stamped `.claude.json` / `oauth-account.json` identity cache.
const IDENTITY_CACHE_CAP: usize = 128;
/// Racy-clean settle window (seconds), matching `duty/settings.rs`: files modified within this window are re-read.
const IDENTITY_RACY_S: f64 = 2.0;

type IdentityStamp = (u64, u64, u64, u32, i128, i128);
type IdentityValue = Option<(String, Map<String, Value>)>;
type IdentityCacheEntry = (PathBuf, bool, IdentityStamp, IdentityValue);

fn identity_cache() -> &'static Mutex<Vec<IdentityCacheEntry>> {
    static CACHE: OnceLock<Mutex<Vec<IdentityCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn identity_stat(path: &Path) -> Option<(IdentityStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now - changed >= IDENTITY_RACY_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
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

/// The identity file a pane host writes into an account home (gen3 orca.py `ACCOUNT_JSON`), read before `.claude.json`.
pub const ACCOUNT_JSON: &str = "oauth-account.json";
/// A Claude config's own file, whose `oauthAccount` block names its login (gen3 credhomes `CLAUDE_JSON`).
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

/// One Claude account a pane host manages, as its `account list` names it (gen3 orca.py `Orca.accounts`). `email` is the
/// address the account home's OWN files name, the host's label only when the home names none (11-21: the host listed a
/// profile as cto@ whose login had become another account's); `home` is the config dir the host names for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeAccount {
    pub id: String,
    pub email: Option<String>,
    pub home: Option<String>,
}

/// Every Claude account of an `account list` answer's `claude` block; a row with no id is skipped.
pub fn claude_accounts(reply: &Value) -> Vec<ClaudeAccount> {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    reply.pointer("/claude/accounts").and_then(Value::as_array).into_iter().flatten().filter_map(|row| {
        let (id, home) = (text(row.get("id"))?, text(row.get("home")));
        let login = home.as_deref().and_then(|h| account_login(Path::new(h)));
        let email = login.as_ref().and_then(|l| text(l.get("email"))).or_else(|| clean_email(row.get("email").unwrap_or(&Value::Null)));
        Some(ClaudeAccount { id, email, home })
    }).collect()
}

/// JSON from one plain regular file, never through a symlink, or None (gen3 credhomes `read_plain`).
fn read_plain(path: &Path) -> Option<Value> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, FILE_MAX_BYTES, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// A normalized login address, or None for anything that is not one (gen3 credhomes `clean_email`).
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
    let before = identity_stat(path)?;
    if before.1 {
        let mut held = identity_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held
            .iter()
            .position(|(p, n, s, _)| p == path && *n == nested && *s == before.0)
        {
            let value = held[pos].3.clone();
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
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
        if let Some((after_stamp, true)) = identity_stat(path) {
            if after_stamp == before.0 {
                let mut held = identity_cache().lock().unwrap_or_else(|e| e.into_inner());
                held.retain(|(p, n, _, _)| !(p == path && *n == nested));
                while held.len() >= IDENTITY_CACHE_CAP {
                    held.remove(0);
                }
                held.push((path.to_path_buf(), nested, before.0, result.clone()));
            }
        }
    }
    result
}

/// (address, identity block) a config dir's own identity file names: the host's `oauth-account.json` first (the document
/// itself), then `.claude.json` (its `oauthAccount`). gen3 usageread `_identity`.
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

/// {email, plan, tokenPlan, stale, expires_at} for one Claude account home, or None when it names no login (gen3 orca.py
/// `account_login`). `stale` is true when the identity file's plan and the login file's plan disagree: the identity file
/// is rewritten some time AFTER a new login, so such a home names no account yet. `expires_at` is the `expiresAt` FIELD
/// alone (epoch milliseconds over 1000); the token's value is never read out of the document.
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
}
