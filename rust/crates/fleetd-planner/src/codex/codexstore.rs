
use crate::credhomes::{self, PoolCensus, PoolKind};
use fleetd_infra::fs::HeldDirectory;
use fleetd_infra::settings_until::same_value;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const POLICY_NAME: &str = "eligibility-policy.json";
const STATE_NAME: &str = "state.json";
const POLICY_VERSION: i64 = 1;
const TOKENS: [&str; 3] = ["id_token", "access_token", "refresh_token"];
const OUTCOMES: [&str; 11] = [
    "reset", "nothing_to_reset", "no_credit", "already_redeemed", "unknown-code",
    "unauthorized", "rate-limited", "refused", "malformed", "UNKNOWN", "pending",
];
const STORE_MAX_BYTES: u64 = 16 << 20;

/// Why the store or its policy did not read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StoreError(String);

impl StoreError {
    fn msg(s: impl Into<String>) -> Self { Self(s.into()) }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
}

fn valid_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| !v.is_boolean() && x.is_finite() && *x >= 0.0)
}

fn exact_i64(v: &Value) -> Option<i64> { v.as_i64() }

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
        && Path::new(name).file_name().and_then(|s| s.to_str()) == Some(name)
}

fn ensure_safe_path(target: &Path, err_msg: &str) -> Result<(), StoreError> {
    if !target.is_absolute() || target.components().any(|c| matches!(c, Component::CurDir | Component::ParentDir)) {
        return Err(StoreError::msg(err_msg));
    }
    match HeldDirectory::open_parent_of(target).and_then(|(dir, leaf, _)| dir.stat_child(&leaf)) {
        Ok(st) if st.kind() == "symlink" => Err(StoreError::msg(err_msg)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(StoreError::msg(err_msg)),
    }
}

fn path_lexists(path: &Path) -> bool { fs::symlink_metadata(path).is_ok() }

fn read_private_regular(path: &Path, label: &str) -> Result<Option<Vec<u8>>, StoreError> {
    let read_err = || StoreError::msg(format!("{label} could not be read"));
    let file = match HeldDirectory::open_parent_of(path).and_then(|(dir, leaf, _)| dir.open_read(&leaf)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(read_err()),
    };
    let meta = file.metadata().map_err(|_| read_err())?;
    if !meta.is_file() || meta.nlink() != 1 || (meta.mode() & 0o077) != 0 {
        return Err(StoreError::msg(format!("{label} is not a private regular file")));
    }
    let mut out = Vec::new();
    file.take(STORE_MAX_BYTES + 1).read_to_end(&mut out).map_err(|_| read_err())?;
    if out.len() as u64 > STORE_MAX_BYTES { return Err(read_err()); }
    Ok(Some(out))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexIdentity {
    account_id: Option<String>,
    user_id: Option<String>,
    conflict: bool,
}

impl CodexIdentity {
    fn conflict(_why: impl Into<String>) -> Self {
        Self { account_id: None, user_id: None, conflict: true }
    }
}

fn resolve_codex_identity(auth: &Value) -> CodexIdentity {
    let Some(auth_obj) = auth.as_object() else {
        return CodexIdentity { account_id: None, user_id: None, conflict: false };
    };
    let src_obj = match auth_obj.get("tokens") {
        None | Some(Value::Null) => auth_obj,
        Some(Value::Object(t)) => t,
        Some(_) => return CodexIdentity::conflict("tokens block is not a dict"),
    };
    let (mut accounts, mut users) = (BTreeSet::new(), BTreeSet::new());
    let record = |target: &mut BTreeSet<String>, val: &Value, label: &str| -> Option<String> {
        if val.is_null() { return None; }
        let Some(s) = val.as_str() else { return Some(format!("invalid or whitespace-padded {label}")); };
        if s.is_empty() { return None; }
        if s != s.trim() { return Some(format!("invalid or whitespace-padded {label}")); }
        target.insert(s.to_owned());
        None
    };
    let blocks = if std::ptr::eq(src_obj, auth_obj) { vec![src_obj] } else { vec![auth_obj, src_obj] };
    for block in blocks {
        for key in ["account_id", "chatgpt_account_id"] {
            if let Some(err) = block.get(key).and_then(|v| record(&mut accounts, v, key)) {
                return CodexIdentity::conflict(err);
            }
        }
    }
    for token_name in ["id_token", "access_token"] {
        let Some(raw_tok) = src_obj.get(token_name) else { continue };
        if raw_tok.is_null() || raw_tok.as_str() == Some("") { continue; }
        let Some(tok_str) = raw_tok.as_str() else {
            return CodexIdentity::conflict(format!("{token_name} is not a string"));
        };
        let claims = credhomes::jwt_claims(tok_str);
        let Some(auth_val) = claims.get("https://api.openai.com/auth").filter(|v| !v.is_null()) else { continue };
        let Some(auth_block) = auth_val.as_object() else {
            return CodexIdentity::conflict(format!("{token_name} auth claims block is not a dict"));
        };
        if let Some(err) = auth_block.get("chatgpt_account_id")
            .and_then(|v| record(&mut accounts, v, &format!("{token_name} chatgpt_account_id")))
        {
            return CodexIdentity::conflict(err);
        }
        if let Some(err) = auth_block.get("chatgpt_user_id")
            .and_then(|v| record(&mut users, v, &format!("{token_name} chatgpt_user_id")))
        {
            return CodexIdentity::conflict(err);
        }
    }
    if accounts.len() > 1 { return CodexIdentity::conflict("conflicting account_id claims"); }
    if users.len() > 1 { return CodexIdentity::conflict("conflicting chatgpt_user_id claims"); }
    CodexIdentity {
        account_id: accounts.into_iter().next(),
        user_id: users.into_iter().next(),
        conflict: false,
    }
}

fn encode_member(record: &Value, updated_at: f64) -> Result<Value, StoreError> {
    let Some(obj) = record.as_object() else { return Err(StoreError::msg("not a Codex credential")); };
    if obj.get("type").and_then(Value::as_str) != Some("codex") {
        return Err(StoreError::msg("not a Codex credential"));
    }
    let wrapped = json!({ "tokens": record });
    let id_meta = credhomes::identity(&wrapped);
    let ident = resolve_codex_identity(&wrapped);
    if ident.conflict { return Err(StoreError::msg("credential identity claims conflict")); }
    let Some(account) = ident.account_id else {
        return Err(StoreError::msg("credential has no account or access token"));
    };
    if obj.get("access_token").and_then(Value::as_str).is_none_or(str::is_empty) {
        return Err(StoreError::msg("credential has no account or access token"));
    }
    let email = obj.get("email").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).or(id_meta.email);
    let mut oauth = Map::new();
    for key in TOKENS { oauth.insert(key.to_owned(), obj.get(key).cloned().unwrap_or(Value::Null)); }
    Ok(json!({
        "identity": { "account": account, "user": ident.user_id, "email": email, "plan": id_meta.plan },
        "oauth": oauth,
        "disabled": obj.get("disabled").and_then(Value::as_bool).unwrap_or(false),
        "updated_at": updated_at,
        "last_refresh": obj.get("last_refresh").cloned().unwrap_or(Value::Null),
        "expires": obj.get("expired").cloned().unwrap_or(Value::Null),
        "expires_epoch": id_meta.exp,
    }))
}


fn decode_member(member: &Value) -> Result<Value, StoreError> {
    let obj = member.as_object().ok_or_else(|| StoreError::msg("invalid native Codex member"))?;
    let identity = obj.get("identity").and_then(Value::as_object).ok_or_else(|| StoreError::msg("invalid native Codex identity"))?;
    let oauth = obj.get("oauth").and_then(Value::as_object).ok_or_else(|| StoreError::msg("invalid native Codex identity"))?;
    let disabled = obj.get("disabled").and_then(Value::as_bool).ok_or_else(|| StoreError::msg("invalid native Codex member"))?;
    let mut out = oauth.clone();
    out.insert("type".into(), Value::String("codex".into()));
    out.insert("account_id".into(), identity.get("account").cloned().unwrap_or(Value::Null));
    out.insert("email".into(), identity.get("email").cloned().unwrap_or(Value::Null));
    out.insert("disabled".into(), Value::Bool(disabled));
    out.insert("last_refresh".into(), obj.get("last_refresh").cloned().unwrap_or(Value::Null));
    out.insert("expired".into(), obj.get("expires").cloned().unwrap_or(Value::Null));
    Ok(Value::Object(out))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PolicyEntry { account_id: String, user_id: String }

#[derive(Clone, Debug, PartialEq)]
struct PolicyDoc { v: i64, revision: i64, updated_at: f64, withdrawn: Vec<PolicyEntry> }

fn withheld(policy: &BTreeMap<String, BTreeSet<String>>, account: Option<&str>, user: Option<&str>, conflict: bool) -> bool {
    if conflict
        || account.is_some_and(|a| !a.is_empty() && a != a.trim())
        || user.is_some_and(|u| !u.is_empty() && u != u.trim())
    {
        return true;
    }
    if policy.is_empty() { return false; }
    let Some(acct) = account.filter(|s| !s.is_empty()) else { return true };
    policy.get(acct).is_some_and(|users| !users.is_empty() && user.filter(|s| !s.is_empty()).is_none_or(|u| users.contains(u)))
}

fn withheld_auth(policy: &BTreeMap<String, BTreeSet<String>>, auth: &Value) -> bool {
    let ident = resolve_codex_identity(auth);
    withheld(policy, ident.account_id.as_deref(), ident.user_id.as_deref(), ident.conflict)
}

fn validate_policy_doc(doc: &PolicyDoc) -> Result<(), StoreError> {
    if doc.v != POLICY_VERSION || doc.revision < 0 || !doc.updated_at.is_finite() || doc.updated_at < 0.0 {
        return Err(StoreError::msg("invalid Codex eligibility policy shape"));
    }
    let mut seen = BTreeSet::new();
    for row in &doc.withdrawn {
        if row.account_id.is_empty() || row.account_id != row.account_id.trim()
            || row.user_id.is_empty() || row.user_id != row.user_id.trim()
        {
            return Err(StoreError::msg("invalid Codex eligibility policy entry"));
        }
        if !seen.insert((row.account_id.as_str(), row.user_id.as_str())) {
            return Err(StoreError::msg("duplicate Codex eligibility policy entry"));
        }
    }
    Ok(())
}

fn validate_eligibility_policy(val: &Value) -> Result<PolicyDoc, StoreError> {
    let Some(obj) = val.as_object().filter(|o| o.len() == 4) else {
        return Err(StoreError::msg("invalid Codex eligibility policy shape"));
    };
    let (Some(v), Some(rev), Some(updated), Some(arr)) = (
        obj.get("v").and_then(exact_i64),
        obj.get("revision").and_then(exact_i64),
        obj.get("updated_at").and_then(valid_number),
        obj.get("withdrawn").and_then(Value::as_array),
    ) else {
        return Err(StoreError::msg("invalid Codex eligibility policy shape"));
    };
    if v != POLICY_VERSION || rev < 0 { return Err(StoreError::msg("invalid Codex eligibility policy shape")); }
    let mut withdrawn = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(row) = item.as_object().filter(|r| r.len() == 2) else {
            return Err(StoreError::msg("invalid Codex eligibility policy entry"));
        };
        let (Some(a), Some(u)) = (row.get("account_id").and_then(Value::as_str), row.get("user_id").and_then(Value::as_str)) else {
            return Err(StoreError::msg("invalid Codex eligibility policy entry"));
        };
        withdrawn.push(PolicyEntry { account_id: a.to_owned(), user_id: u.to_owned() });
    }
    let doc = PolicyDoc { v, revision: rev, updated_at: updated, withdrawn };
    validate_policy_doc(&doc)?;
    Ok(doc)
}

fn parse_eligibility_policy(raw: &[u8]) -> Result<PolicyDoc, StoreError> {
    let val = fleetd_infra::json::decode_strict(raw)
        .map_err(|_| StoreError::msg("Codex eligibility policy could not be parsed"))?;
    validate_eligibility_policy(&val)
}
fn policy_map(doc: &PolicyDoc) -> Result<BTreeMap<String, BTreeSet<String>>, StoreError> {
    validate_policy_doc(doc)?;
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for row in &doc.withdrawn { out.entry(row.account_id.clone()).or_default().insert(row.user_id.clone()); }
    Ok(out)
}

fn read_eligibility_policy(path: &Path) -> Result<PolicyDoc, StoreError> {
    ensure_safe_path(path, "Codex eligibility policy path contains a link")?;
    let Some(raw) = read_private_regular(path, "Codex eligibility policy")? else {
        return Err(StoreError::msg("Codex eligibility policy could not be read"));
    };
    parse_eligibility_policy(&raw)
}

fn encode_attempt(row: &Value) -> Result<Value, StoreError> {
    let Some(obj) = row.as_object() else { return Err(StoreError::msg("invalid reset attempt")); };
    let (Some(v), Some(member), Some(req_id), Some(outcome), Some(ts)) = (
        obj.get("v").and_then(exact_i64),
        obj.get("member").and_then(Value::as_str).filter(|s| !s.is_empty()),
        obj.get("redeem_request_id").and_then(Value::as_str).filter(|s| !s.is_empty()),
        obj.get("outcome").and_then(Value::as_str),
        obj.get("ts").and_then(valid_number),
    ) else {
        return Err(StoreError::msg("invalid reset attempt"));
    };
    if v != 1 || !OUTCOMES.contains(&outcome) { return Err(StoreError::msg("invalid reset attempt")); }
    let keys: Vec<String> = match obj.get("members") {
        None => vec![member.to_owned()],
        Some(Value::Array(arr)) if !arr.is_empty() => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
                    return Err(StoreError::msg("invalid reset member keys"));
                };
                out.push(s.to_owned());
            }
            if !out.iter().any(|k| k == member) { return Err(StoreError::msg("invalid reset member keys")); }
            out
        }
        Some(_) => return Err(StoreError::msg("invalid reset member keys")),
    };
    Ok(json!({
        "member_keys": keys, "request_id": req_id, "status": outcome, "at": ts,
        "origin": obj.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("import"),
        "retry": obj.get("reused_key").and_then(Value::as_bool).unwrap_or(false),
        "label": obj.get("account").and_then(Value::as_str).unwrap_or(""),
        "note": obj.get("note").and_then(Value::as_str).unwrap_or(""),
    }))
}

fn decode_attempt(row: &Value) -> Result<Value, StoreError> {
    let obj = row.as_object().ok_or_else(|| StoreError::msg("invalid native reset attempt"))?;
    let keys = obj.get("member_keys").and_then(Value::as_array).filter(|a| !a.is_empty())
        .ok_or_else(|| StoreError::msg("invalid native reset attempt"))?;
    let first = keys[0].as_str().ok_or_else(|| StoreError::msg("invalid native reset attempt"))?;
    let req_id = obj.get("request_id").and_then(Value::as_str).ok_or_else(|| StoreError::msg("invalid native reset attempt"))?;
    Ok(json!({
        "v": 1, "id": req_id, "member": first, "members": keys, "redeem_request_id": req_id,
        "outcome": obj.get("status").cloned().unwrap_or(Value::Null),
        "ts": obj.get("at").cloned().unwrap_or(Value::Null),
        "source": obj.get("origin").cloned().unwrap_or(Value::Null),
        "reused_key": obj.get("retry").cloned().unwrap_or(Value::Bool(false)),
        "account": obj.get("label").cloned().unwrap_or(Value::String(String::new())),
        "note": obj.get("note").cloned().unwrap_or(Value::String(String::new())),
    }))
}

/// The native store's files beneath `<state root>/codex`.
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
    policy_path: PathBuf,
}

impl Store {
    pub fn new(state_root: &Path) -> Self {
        let directory = state_root.join("codex");
        Self { path: directory.join(STATE_NAME), policy_path: directory.join(POLICY_NAME) }
    }

    fn empty() -> Value { json!({ "version": 1, "members": {}, "attempts": [], "imports": {} }) }

    fn safe_check(&self) -> Result<(), StoreError> {
        for target in [&self.path, &self.policy_path] {
            ensure_safe_path(target, "native Codex store path contains a link")?;
        }
        Ok(())
    }

    fn read_policy(&self) -> Result<PolicyDoc, StoreError> {
        self.safe_check()?;
        if path_lexists(&self.policy_path) { return read_eligibility_policy(&self.policy_path); }
        let data = self.read_raw()?;
        if data.get("pool_decisions").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            return Err(StoreError::msg("Codex eligibility policy is missing for active pool decisions"));
        }
        Ok(PolicyDoc { v: POLICY_VERSION, revision: 0, updated_at: 0.0, withdrawn: Vec::new() })
    }

    fn read_raw(&self) -> Result<Value, StoreError> {
        self.safe_check()?;
        let Some(raw) = read_private_regular(&self.path, "native Codex store")? else { return Ok(Self::empty()) };
        let data: Value = fleetd_infra::json::decode(&raw).map_err(|_| StoreError::msg("native Codex store could not be read"))?;
        Self::validate(&data)?;
        Ok(data)
    }

    fn validate(data: &Value) -> Result<(), StoreError> {
        let Some(obj) = data.as_object() else { return Err(StoreError::msg("unknown native Codex store shape")); };
        if obj.get("version").and_then(exact_i64) != Some(1) { return Err(StoreError::msg("unknown native Codex store shape")); }
        let (Some(members), Some(attempts), Some(imports)) = (
            obj.get("members").and_then(Value::as_object),
            obj.get("attempts").and_then(Value::as_array),
            obj.get("imports").and_then(Value::as_object),
        ) else { return Err(StoreError::msg("unknown native Codex store shape")); };
        for (k, v) in imports {
            if (k != "pool" && k != "attempts") || v.as_bool() != Some(true) {
                return Err(StoreError::msg("unknown native Codex store shape"));
            }
        }
        for (name, member) in members {
            let Some(m_obj) = member.as_object() else { return Err(StoreError::msg("invalid native Codex member")); };
            let Some(updated_at) = m_obj.get("updated_at").and_then(valid_number) else {
                return Err(StoreError::msg("invalid native Codex member"));
            };
            if !valid_name(name) || m_obj.get("disabled").and_then(Value::as_bool).is_none() {
                return Err(StoreError::msg("invalid native Codex member"));
            }
            if !m_obj.get("identity").is_some_and(Value::is_object) || !m_obj.get("oauth").is_some_and(Value::is_object) {
                return Err(StoreError::msg("invalid native Codex identity"));
            }
            let encoded = encode_member(&decode_member(member)?, updated_at)?;
            if !matches!((encoded.get("identity"), m_obj.get("identity")), (Some(a), Some(b)) if same_value(a, b)) {
                return Err(StoreError::msg("native Codex identity disagrees with its credential"));
            }
        }
        if let Some(decisions_val) = obj.get("pool_decisions") {
            let Some(decisions) = decisions_val.as_array() else { return Err(StoreError::msg("invalid native Codex pool policy")); };
            for row in decisions {
                let Some(r) = row.as_object().filter(|r| r.len() == 6) else {
                    return Err(StoreError::msg("invalid native Codex pool decision"));
                };
                if r.get("pooled").and_then(Value::as_bool).is_none() || r.get("at").and_then(valid_number).is_none()
                    || ["account_id", "user_id", "actor", "because"].iter().any(|k| !r.get(*k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()))
                {
                    return Err(StoreError::msg("invalid native Codex pool decision"));
                }
            }
        }
        for row in attempts {
            if !same_value(&encode_attempt(&decode_attempt(row)?)?, row) {
                return Err(StoreError::msg("invalid native reset attempt"));
            }
        }
        Ok(())
    }

    pub fn legacy_census(&self, pool_dir: &Path) -> PoolCensus {
        let policy = match self.read_policy().and_then(|doc| policy_map(&doc)) {
            Ok(p) => p,
            Err(_) => return PoolCensus {
                kind: PoolKind::Unread, records: Vec::new(),
                error: Some("native Codex pool policy or member identity could not be read".into()),
            },
        };
        let census = credhomes::read_pool(pool_dir);
        if census.records.is_empty() || census.unknown() { return census; }
        let records: Vec<_> = census.records.into_iter().filter(|(_, rec_opt)| match rec_opt {
            Some(Value::Object(obj)) if obj.get("type").and_then(Value::as_str) == Some("codex") => {
                !withheld_auth(&policy, &json!({ "tokens": Value::Object(obj.clone()) }))
            }
            _ => true,
        }).collect();
        let kind = if records.is_empty() { PoolKind::Empty } else { census.kind };
        PoolCensus { kind, records, error: census.error }
    }
}

#[cfg(test)]
mod codex_pool_policy_compat_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn codexstore_accepts_policy_file_bootstrapped_by_infra() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleet-codexstore-policy-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let pool = root.join("pool");
        fs::create_dir_all(&pool).unwrap();
        let policy = fleetd_infra::codex_pool_policy::policy_path(&root);
        fleetd_infra::codex_pool_policy::ensure_valid(&policy).expect("bootstrap initial policy");
        let store = Store::new(&root);
        let doc = store.read_policy().expect("codexstore reads bootstrapped policy");
        assert_eq!(doc, PolicyDoc { v: 1, revision: 0, updated_at: 0.0, withdrawn: Vec::new() });
        assert!(!store.legacy_census(&pool).unknown());
        let _ = fs::remove_dir_all(&root);
    }
}
