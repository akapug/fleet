//! Metadata readers open credential files through `fleetd_infra::fs::read_no_follow` / `read_regular`
//! (`O_NOFOLLOW | O_NONBLOCK` + regular-file check) to learn who a login names (address, plan, account id, expiry),
//! decode claims, and drop tokens. Nothing here writes a login or prints a token.

#![forbid(unsafe_code)]

use crate::settings::Settings;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{self, read_regular};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, io};

pub const CLAUDE_JSON: &str = ".claude.json";
pub const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";
pub const POOL_MEASURED: &str = "measured";
pub const POOL_EMPTY: &str = "empty";
pub const POOL_MISSING: &str = "missing";
pub const POOL_UNREAD: &str = "unread";
pub const BLOCKS_MAX: usize = 512;
pub const DEFAULT_STAT_RACY_NS: i128 = 2_000_000_000;
pub const DEFAULT_IDENTITY_MAX_BYTES: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State { Absent, Unread, NotDict, Ok }

impl State {
    pub fn as_str(self) -> &'static str {
        match self { Self::Absent => "absent", Self::Unread => "unread", Self::NotDict => "notdict", Self::Ok => "ok" }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IdentityRead { pub state: State, pub block: Option<Map<String, Value>> }

/// Every credential root a reader uses, bound explicitly so tests never read the environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths { pub codex_homes: PathBuf, pub codex_pool: PathBuf, pub claude_homes: PathBuf, pub user_home: PathBuf }

/// Decoded metadata from a Codex `auth.json` — tokens are decoded and dropped immediately.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexIdentity { pub email: Option<String>, pub plan: Option<String>, pub account_id: Option<String>, pub exp: Option<f64> }

/// Minimal member metadata compared by `serves_member`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemberHint<'a> { pub user_id: Option<&'a str>, pub email: Option<&'a str>, pub plan: Option<&'a str> }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PoolKind { Measured, Empty, Missing, Unread }

impl PoolKind {
    pub fn as_str(self) -> &'static str {
        match self { Self::Measured => POOL_MEASURED, Self::Empty => POOL_EMPTY, Self::Missing => POOL_MISSING, Self::Unread => POOL_UNREAD }
    }
}

/// The pool directory read once: MEASURED, EMPTY, MISSING, or UNREAD (never read as empty).
/// Custom `Debug` omits record JSON bodies so raw tokens never reach logs or assertions.
#[derive(Clone, PartialEq)]
pub struct PoolCensus { pub kind: PoolKind, pub records: Vec<(String, Option<Value>)>, pub error: Option<String> }

impl PoolCensus {
    pub fn unknown(&self) -> bool { self.kind == PoolKind::Unread }
}

impl fmt::Debug for PoolCensus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let files: Vec<&str> = self.records.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("PoolCensus").field("kind", &self.kind).field("files", &files).field("error", &self.error).finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodexHomeRow {
    pub name: String, pub path: PathBuf, pub aliases: Vec<String>, pub authed: bool,
    pub email: Option<String>, pub plan: Option<String>, pub tier: Option<String>,
    pub account_id: Option<String>, pub user_id: Option<String>, pub access_exp: Option<f64>,
    pub pooled: Option<String>, pub member_unproven: bool, pub pool_unread: bool, pub pool_error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PooledRow {
    pub file: String, pub kind: Option<String>, pub email: Option<String>, pub account_id: Option<String>,
    pub user_id: Option<String>, pub plan: Option<String>, pub tier: Option<String>,
    pub disabled: bool, pub expired: Option<String>, pub error: Option<String>,
}

impl PooledRow {
    pub fn member_key(&self) -> (Option<String>, bool) {
        pool_member_key(&PoolMemberInput {
            account_id: self.account_id.as_deref(), user_id: self.user_id.as_deref(),
            plan: self.plan.as_deref(), file: Some(self.file.as_str()), files: &[],
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MeasuredLogin { pub name: String, pub provider: String, pub email: Option<String> }

#[derive(Clone, Copy, Debug, Default)]
pub struct PoolMemberInput<'a> {
    pub account_id: Option<&'a str>, pub user_id: Option<&'a str>, pub plan: Option<&'a str>,
    pub file: Option<&'a str>, pub files: &'a [String],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanDecision { pub state: String, pub seats: Option<i64>, pub why: Option<String> }

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapacityCred { pub email: Option<String>, pub tier: String, pub seats: Option<i64> }

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapacityReport { pub creds: Vec<CapacityCred>, pub total: i64, pub unknown: bool, pub error: Option<String> }

/// Resolve credential roots from `quota.codex_homes`, `quota.claude_homes`, `seats_root`, and `user_home`.
pub fn paths(settings: &Settings, seats_root: &Path, user_home: Option<&Path>) -> Paths {
    let home = user_home.map(Path::to_path_buf).unwrap_or_else(default_user_home);
    Paths {
        codex_homes: expand_user_root(&non_empty_setting(settings, "quota.codex_homes", "~/.codex-homes"), &home),
        codex_pool: seats_root.join("codex").join("auth"),
        claude_homes: expand_user_root(&non_empty_setting(settings, "quota.claude_homes", "~/.claude-homes"), &home),
        user_home: home,
    }
}

pub fn expand_user_root(spelled: &str, user_home: &Path) -> PathBuf {
    let joined = if spelled == "~" {
        user_home.to_path_buf()
    } else if let Some(rest) = spelled.strip_prefix("~/") {
        user_home.join(rest)
    } else if let Some(rest) = spelled.strip_prefix('~') {
        let mut raw = OsString::from(user_home.as_os_str());
        raw.push(rest);
        PathBuf::from(raw)
    } else {
        PathBuf::from(spelled)
    };
    realpath_or_lexical(&joined)
}

/// Canonicalize `path` if it exists; otherwise canonicalize the deepest existing ancestor and normalize the tail.
pub fn realpath_or_lexical(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let abs = if path.is_absolute() { path.to_path_buf() } else {
        std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Ok(mut real) = std::fs::canonicalize(cur) {
            while let Some(part) = tail.pop() { real.push(part); }
            return normalize_lexical(&real);
        }
        if let Some(name) = cur.file_name() { tail.push(name.to_os_string()); }
        if parent == cur { break; }
        cur = parent;
    }
    normalize_lexical(&abs)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn default_user_home() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) { return PathBuf::from(home); }
    #[cfg(unix)]
    if let Ok(Some(home)) = fleetd_infra::account::home(fleetd_infra::account::Account::Uid(fleetd_infra::peer::effective_uid())) {
        return PathBuf::from(home);
    }
    PathBuf::new()
}

fn non_empty_setting(settings: &Settings, key: &str, fallback: &str) -> String {
    let v = settings.text(key);
    if v.is_empty() { fallback.to_owned() } else { v }
}

/// Unverified JWT payload claims, or an empty object: a label for who and until when, never authentication.
pub fn jwt_claims(token: &str) -> Map<String, Value> {
    let Some(payload) = token.split('.').nth(1) else { return Map::new(); };
    let Some(bytes) = decode_base64url(payload) else { return Map::new(); };
    let Ok(text) = std::str::from_utf8(&bytes) else { return Map::new(); };
    match fleetd_infra::json::decode::<Value>(text.as_bytes()) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    if !input.is_ascii() || input.is_empty() { return None; }
    let bytes = input.as_bytes();
    let trimmed = if bytes.contains(&b'=') {
        if !bytes.len().is_multiple_of(4) { return None; }
        let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
        let body = &bytes[..bytes.len() - pad];
        if pad > 2 || body.contains(&b'=') { return None; }
        body
    } else if bytes.len() % 4 == 1 {
        return None;
    } else {
        bytes
    };
    let mut vals = Vec::with_capacity(trimmed.len());
    for &b in trimmed {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    let (chunks, rem) = vals.as_chunks::<4>();
    for &[a, b, c, d] in chunks {
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }
    match rem {
        [] => {}
        [a, b] => out.push((a << 2) | (b >> 4)),
        [a, b, c] => { out.push((a << 2) | (b >> 4)); out.push((b << 4) | (c >> 2)); }
        _ => return None,
    }
    Some(out)
}

/// Map `chatgpt_plan_type` to the fleet tier word (`"pro"`, `"team"`, else plan or `"?"`).
pub fn tier(plan: Option<&str>) -> &str {
    match plan { Some("pro") => "pro", Some("team") => "team", Some(s) if !s.is_empty() => s, _ => "?" }
}

/// Whether `plan` is a known single-person tier (`PLAN_TIER.get(plan, "team") != "team"`).
pub fn personal_plan(plan: Option<&str>) -> bool { matches!(plan, Some("pro")) }

enum JsonFileRead { Absent, Unread, Ok(Value) }

fn read_json_state(path: &Path) -> JsonFileRead {
    match read_regular(path) {
        Ok(bytes) => fleetd_infra::json::decode::<Value>(&bytes).map_or(JsonFileRead::Unread, JsonFileRead::Ok),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => JsonFileRead::Absent,
        Err(_) => JsonFileRead::Unread,
    }
}

/// Read JSON from one plain regular file without following symlinks (`O_NOFOLLOW | O_NONBLOCK` + regular check).
pub fn read_json(path: &Path) -> Option<Value> {
    match read_json_state(path) { JsonFileRead::Ok(v) => Some(v), _ => None }
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> { value.and_then(Value::as_str).filter(|s| !s.is_empty()) }

/// Extract `(email, plan, account_id, exp)` from a Codex `auth.json` object; tokens are decoded and dropped.
pub fn identity(auth: &Value) -> CodexIdentity {
    auth.get("tokens").and_then(Value::as_object).map_or_else(CodexIdentity::default, identity_from_tokens)
}

fn identity_from_tokens(tokens: &Map<String, Value>) -> CodexIdentity {
    let idc = jwt_claims(tokens.get("id_token").and_then(Value::as_str).unwrap_or(""));
    let acc = jwt_claims(tokens.get("access_token").and_then(Value::as_str).unwrap_or(""));
    let id_auth = idc.get(OPENAI_AUTH_CLAIM).and_then(Value::as_object);
    let acc_auth = acc.get(OPENAI_AUTH_CLAIM).and_then(Value::as_object);
    CodexIdentity {
        email: non_empty_str(idc.get("email")).or_else(|| non_empty_str(acc.get("email"))).map(str::to_owned),
        plan: acc_auth.and_then(|b| non_empty_str(b.get("chatgpt_plan_type")))
            .or_else(|| id_auth.and_then(|b| non_empty_str(b.get("chatgpt_plan_type")))).map(str::to_owned),
        account_id: non_empty_str(tokens.get("account_id"))
            .or_else(|| id_auth.and_then(|b| non_empty_str(b.get("chatgpt_account_id"))))
            .or_else(|| acc_auth.and_then(|b| non_empty_str(b.get("chatgpt_account_id")))).map(str::to_owned),
        exp: acc.get("exp").and_then(Value::as_f64).filter(|n| n.is_finite()),
    }
}

/// Extract `chatgpt_user_id` from a Codex `auth.json` object, or `None`.
pub fn user_id(auth: &Value) -> Option<String> {
    user_id_from_tokens(auth.get("tokens").and_then(Value::as_object)?)
}

fn user_id_from_tokens(tokens: &Map<String, Value>) -> Option<String> {
    for key in ["id_token", "access_token"] {
        let claims = jwt_claims(tokens.get(key).and_then(Value::as_str).unwrap_or(""));
        if let Some(uid) = claims.get(OPENAI_AUTH_CLAIM).and_then(Value::as_object)
            .and_then(|b| non_empty_str(b.get("chatgpt_user_id")))
        {
            return Some(uid.to_owned());
        }
    }
    None
}

/// `(account_id, user_id)`: on a Team plan the account id is the workspace's, so user id names the member.
pub fn member_key(auth: &Value) -> (Option<String>, Option<String>) { (identity(auth).account_id, user_id(auth)) }

pub fn address(value: &str) -> Option<String> {
    let spelled = value.trim().to_lowercase();
    spelled.contains('@').then_some(spelled)
}

/// Case-insensitive email address equality (requires both sides to contain `@`).
pub fn same_address(a: Option<&str>, b: Option<&str>) -> bool {
    matches!((a.and_then(address), b.and_then(address)), (Some(l), Some(r)) if l == r)
}

/// `Some(true)`: `row` serves this member; `Some(false)`: proven another's; `None`: unproven.
pub fn serves_member(row: &MemberHint<'_>, uid: Option<&str>, email: Option<&str>, shared: bool) -> Option<bool> {
    if let (Some(u), Some(ru)) = (uid.filter(|s| !s.is_empty()), row.user_id.filter(|s| !s.is_empty())) {
        return Some(ru == u);
    }
    if same_address(email, row.email) || (!shared && personal_plan(row.plan)) {
        return Some(true);
    }
    (email.and_then(address).is_some() && row.email.and_then(address).is_some()).then_some(false)
}

/// Sorted entry names in a directory (propagates IO errors as `read_dir` does).
pub fn entries(root: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(root)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// Read the Codex credential pool directory once: `Measured`, `Empty`, `Missing`, or `Unread`.
pub fn read_pool(pool_dir: &Path) -> PoolCensus {
    match entries(pool_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => PoolCensus {
            kind: PoolKind::Missing, records: Vec::new(),
            error: Some(format!("no codex credential pool at {} — nothing is pooled (`fleet codex pool <name>` feeds the proxy)", pool_dir.display())),
        },
        Err(e) => PoolCensus {
            kind: PoolKind::Unread, records: Vec::new(),
            error: Some(format!("the codex credential pool {} would not enumerate ({e})", pool_dir.display())),
        },
        Ok(names) => {
            let records: Vec<(String, Option<Value>)> = names.into_iter()
                .filter(|n| !n.starts_with('.') && n.ends_with(".json"))
                .map(|n| { let parsed = read_json(&pool_dir.join(&n)); (n, parsed) })
                .collect();
            let kind = if records.is_empty() { PoolKind::Empty } else { PoolKind::Measured };
            PoolCensus { kind, records, error: None }
        }
    }
}

struct PooledMemberMeta { fname: String, account_id: String, user_id: Option<String>, plan: Option<String>, email: Option<String> }

fn pooled_members(census: &PoolCensus) -> Vec<PooledMemberMeta> {
    census.records.iter().filter_map(|(fname, rec)| {
        let obj = rec.as_ref()?.as_object()?;
        if obj.get("type").and_then(Value::as_str) != Some("codex") || non_empty_str(obj.get("account_id")).is_none() {
            return None;
        }
        let id = identity_from_tokens(obj);
        Some(PooledMemberMeta {
            fname: fname.clone(), account_id: id.account_id?, user_id: user_id_from_tokens(obj),
            plan: id.plan, email: non_empty_str(obj.get("email")).map(str::to_owned).or(id.email),
        })
    }).collect()
}

/// Enumerate Codex homes: real dirs claim rows, symlink aliases and duplicate-member dirs fold onto the first.
pub fn codex_list(p: &Paths, census: Option<&PoolCensus>) -> Vec<CodexHomeRow> {
    let owned;
    let census = match census { Some(c) => c, None => { owned = read_pool(&p.codex_pool); &owned } };
    let members = pooled_members(census);
    let (mut dirs, mut links) = (Vec::new(), Vec::new());
    if let Ok(names) = entries(&p.codex_homes) {
        for name in names.into_iter().filter(|n| !n.starts_with('.')) {
            let path = p.codex_homes.join(&name);
            let Ok(lm) = std::fs::symlink_metadata(&path) else { continue; };
            if lm.file_type().is_symlink() {
                if std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) { links.push(path); }
            } else if lm.is_dir() {
                dirs.push(path);
            }
        }
    }
    let mut rows: Vec<CodexHomeRow> = Vec::new();
    let mut by_real: HashMap<PathBuf, usize> = HashMap::new();
    let mut by_member: Vec<(String, usize)> = Vec::new();
    for path in dirs.into_iter().chain(links) {
        let real = realpath_or_lexical(&path);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(&idx) = by_real.get(&real) { rows[idx].aliases.push(name); continue; }
        let (authed, auth_val) = match read_json_state(&real.join("auth.json")) {
            JsonFileRead::Ok(v) => (true, Some(v)),
            JsonFileRead::Unread => (true, None),
            JsonFileRead::Absent => (false, None),
        };
        let (id, uid) = auth_val.as_ref().map_or((CodexIdentity::default(), None), |v| (identity(v), user_id(v)));
        if let Some(acct) = id.account_id.as_deref() {
            let twin = by_member.iter().find_map(|(ma, idx)| {
                if ma != acct { return None; }
                let r = &rows[*idx];
                let h = MemberHint { user_id: r.user_id.as_deref(), email: r.email.as_deref(), plan: r.plan.as_deref() };
                (serves_member(&h, uid.as_deref(), id.email.as_deref(), false) == Some(true)).then_some(*idx)
            });
            if let Some(idx) = twin { rows[idx].aliases.push(name); by_real.insert(real, idx); continue; }
        }
        let mine: Vec<&PooledMemberMeta> = id.account_id.as_deref()
            .map(|acct| members.iter().filter(|m| m.account_id == acct).collect()).unwrap_or_default();
        let pooled = mine.iter().find_map(|m| {
            let h = MemberHint { user_id: m.user_id.as_deref(), email: m.email.as_deref(), plan: m.plan.as_deref() };
            (serves_member(&h, uid.as_deref(), id.email.as_deref(), mine.len() > 1) == Some(true)).then(|| m.fname.clone())
        });
        let row_tier = id.plan.as_deref().map(|pl| tier(Some(pl)).to_owned());
        let member_unproven = id.account_id.is_some() && uid.is_none() && !personal_plan(id.plan.as_deref());
        let idx = rows.len();
        if let Some(acct) = id.account_id.clone() { by_member.push((acct, idx)); }
        by_real.insert(real.clone(), idx);
        rows.push(CodexHomeRow {
            name, path: real, aliases: Vec::new(), authed, email: id.email, plan: id.plan, tier: row_tier,
            account_id: id.account_id, user_id: uid, access_exp: id.exp, pooled, member_unproven,
            pool_unread: census.unknown(), pool_error: census.unknown().then(|| census.error.clone()).flatten(),
        });
    }
    rows
}

/// Project metadata-only rows for every file in a `PoolCensus` (tokens decoded and dropped).
pub fn pooled_rows(census: &PoolCensus) -> Vec<PooledRow> {
    census.records.iter().map(|(fname, rec)| {
        let Some(obj) = rec.as_ref().and_then(Value::as_object) else {
            return PooledRow {
                file: fname.clone(), kind: None, email: None, account_id: None, user_id: None,
                plan: None, tier: None, disabled: false, expired: None, error: Some("unparseable".to_owned()),
            };
        };
        let id = identity_from_tokens(obj);
        let row_tier = id.plan.as_deref().map(|pl| tier(Some(pl)).to_owned());
        PooledRow {
            file: fname.clone(),
            kind: obj.get("type").and_then(Value::as_str).map(str::to_owned),
            email: obj.get("email").and_then(Value::as_str).map(str::to_owned),
            account_id: obj.get("account_id").and_then(Value::as_str).map(str::to_owned),
            user_id: user_id_from_tokens(obj), plan: id.plan, tier: row_tier,
            disabled: obj.get("disabled").and_then(Value::as_bool).unwrap_or(false),
            expired: obj.get("expired").and_then(Value::as_str).map(str::to_owned), error: None,
        }
    }).collect()
}

/// Abbreviate an account id past 9 chars to 8 chars + `"…"`, or `"-"` when absent/empty.
pub fn short(account_id: Option<&str>) -> String {
    match account_id {
        Some(id) if !id.is_empty() && id.chars().count() > 9 => {
            let mut out: String = id.chars().take(8).collect();
            out.push('…');
            out
        }
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => "-".to_owned(),
    }
}

// -- identity memo (statkey racy-clean rule) & measured inventory --------------------------------------

type StatIdentity = (u64, u64, u64, i128, i128);
type BlockCache = HashMap<(PathBuf, String, u64), (StatIdentity, IdentityRead)>;

fn block_cache() -> &'static Mutex<BlockCache> {
    static CACHE: OnceLock<Mutex<BlockCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stat_identity(meta: &std::fs::Metadata) -> StatIdentity {
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    (meta.dev(), meta.ino(), meta.size(), ns(meta.mtime(), meta.mtime_nsec()), ns(meta.ctime(), meta.ctime_nsec()))
}

fn stat_settled(id: StatIdentity, window_ns: i128) -> bool {
    SystemTime::now().duration_since(UNIX_EPOCH).is_ok_and(|now| (now.as_nanos() as i128).saturating_sub(id.3.max(id.4)) > window_ns)
}

pub fn identity_block(doc: &Value, source: &str) -> Option<Map<String, Value>> {
    let picked = if source == "cfg" { doc.as_object()?.get("oauthAccount")? } else { doc };
    picked.as_object().cloned()
}

pub fn identity_read(path: &Path, source: &str, max_bytes: u64) -> IdentityRead {
    identity_read_with_window(path, source, max_bytes, DEFAULT_STAT_RACY_NS)
}

/// Like `identity_read`, with an explicit racy-clean window in nanoseconds (`0` always settled; large never).
pub fn identity_read_with_window(path: &Path, source: &str, max_bytes: u64, window_ns: i128) -> IdentityRead {
    let stat_key = std::fs::symlink_metadata(path).ok().map(|m| stat_identity(&m)).filter(|&id| stat_settled(id, window_ns));
    let cache_key = (path.to_path_buf(), source.to_owned(), max_bytes);
    if let (Some(key), Ok(guard)) = (stat_key, block_cache().lock()) {
        if let Some((hk, hv)) = guard.get(&cache_key) { if *hk == key { return hv.clone(); } }
    }
    let got = match fs::read_no_follow(path, max_bytes, false) {
        Ok((_, true)) => IdentityRead { state: State::Unread, block: None },
        Ok((bytes, false)) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Err(_) => IdentityRead { state: State::Unread, block: None },
            Ok(doc) if !doc.is_object() => IdentityRead { state: State::NotDict, block: None },
            Ok(doc) => IdentityRead { state: State::Ok, block: identity_block(&doc, source) },
        },
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            IdentityRead { state: State::Absent, block: None }
        }
        Err(_) => IdentityRead { state: State::Unread, block: None },
    };
    if let (Some(key), Ok(mut guard)) = (stat_key, block_cache().lock()) {
        if guard.len() >= BLOCKS_MAX { guard.clear(); }
        guard.insert(cache_key, (key, got.clone()));
    }
    got
}

/// Human plan tier from a Claude `oauthAccount` block (`Team`, `Max 20x`, `Max 5x`, `Max`, `Pro`, `Enterprise`).
pub fn plan_tier(oa: &Map<String, Value>) -> Option<&'static str> {
    let org = oa.get("organizationType").and_then(Value::as_str).unwrap_or("");
    let rl = non_empty_str(oa.get("organizationRateLimitTier")).or_else(|| non_empty_str(oa.get("userRateLimitTier"))).unwrap_or("");
    if org == "claude_team" || oa.get("seatTier").and_then(Value::as_str).unwrap_or("").starts_with("team") { return Some("Team"); }
    if rl.contains("max_20x") { return Some("Max 20x"); }
    if rl.contains("max_5x") { return Some("Max 5x"); }
    if org == "claude_max" { return Some("Max"); }
    if org == "claude_pro" || rl.contains("pro") { return Some("Pro"); }
    (org == "claude_enterprise").then_some("Enterprise")
}

pub fn clean_email(v: Option<&Value>) -> Option<String> { clean_email_str(v?.as_str()?) }

/// String-typed variant of `clean_email`.
pub fn clean_email_str(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    let (_, domain) = email.rsplit_once('@')?;
    if email.matches('@').count() != 1 || !domain.contains('.')
        || email.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        || !email.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    Some(email)
}

/// The login address named by a Claude config dir's `.claude.json` (content only, never dir name).
pub fn claude_email(config_dir: &Path) -> Option<String> {
    let read = identity_read(&realpath_or_lexical(config_dir).join(CLAUDE_JSON), "cfg", DEFAULT_IDENTITY_MAX_BYTES);
    clean_email(read.block.as_ref().and_then(|m| m.get("emailAddress")))
}

/// The `id_token` email claim from a Codex home's `auth.json`, or `None`.
pub fn codex_email(home: &Path) -> Option<String> {
    let auth = read_json(&home.join("auth.json"))?;
    let tokens = auth.as_object()?.get("tokens")?.as_object()?;
    let claims = jwt_claims(tokens.get("id_token").and_then(Value::as_str).unwrap_or(""));
    non_empty_str(claims.get("email")).map(str::to_owned)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PathState { Absent, Present, Unreadable }

fn path_state(path: &Path) -> PathState {
    match std::fs::metadata(path) {
        Ok(_) => PathState::Present,
        Err(e) if e.kind() == io::ErrorKind::NotFound => PathState::Absent,
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => PathState::Present,
        Err(_) => PathState::Unreadable,
    }
}

fn dedup_dirs(root: &Path, seen: &mut HashSet<(u64, u64)>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(names) = entries(root) else { return out; };
    for name in names.into_iter().filter(|n| !n.starts_with('.')) {
        let candidate = root.join(&name);
        if !std::fs::metadata(&candidate).is_ok_and(|m| m.is_dir()) { continue; }
        let real = realpath_or_lexical(&candidate);
        if let Ok(st) = std::fs::metadata(&real) {
            if seen.insert((st.dev(), st.ino())) { out.push(real); }
        }
    }
    out
}

/// Map of canonical Claude config directories to their metadata email address (never reads token files).
pub fn native_identities(p: &Paths) -> BTreeMap<PathBuf, Option<String>> {
    let mut seen = HashSet::new();
    let mut homes = dedup_dirs(&p.claude_homes, &mut seen);
    let default = realpath_or_lexical(&p.user_home.join(".claude"));
    if let Ok(st) = std::fs::metadata(&default) {
        if !seen.contains(&(st.dev(), st.ino())) && path_state(&default.join(".credentials.json")) != PathState::Absent {
            homes.push(default);
        }
    }
    homes.into_iter().map(|path| { let email = claude_email(&path); (path, email) }).collect()
}

fn push_measured(rows: &mut Vec<MeasuredLogin>, names: &mut HashSet<String>, name: String, provider: &str, home: Option<&Path>, email: Option<String>, host: Option<&str>) {
    let final_name = if names.contains(&name) {
        let suffix = home.and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| host.unwrap_or_default().to_owned());
        format!("{name}#{suffix}")
    } else {
        name
    };
    names.insert(final_name.clone());
    rows.push(MeasuredLogin { name: final_name, provider: provider.to_owned(), email });
}

/// Measured login inventory: Claude homes, Codex homes, default `~/.claude` and `~/.codex`, and host-kept logins.
pub fn measured(p: &Paths, kept: &[(String, String)]) -> Vec<MeasuredLogin> {
    let (mut seen, mut rows, mut names) = (HashSet::new(), Vec::new(), HashSet::new());
    for home in dedup_dirs(&p.claude_homes, &mut seen) {
        let email = claude_email(&home);
        let base = home.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let row_name = email.clone().unwrap_or_else(|| format!("unidentified#{base}"));
        push_measured(&mut rows, &mut names, row_name, "anthropic", Some(&home), email, None);
    }
    for home in dedup_dirs(&p.codex_homes, &mut seen) {
        let base = home.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let email = codex_email(&home);
        push_measured(&mut rows, &mut names, base, "codex", Some(&home), email, None);
    }
    for (rel, name, provider, authfile) in [
        (".claude", "(default-claude)", "anthropic", ".credentials.json"),
        (".codex", "(default-codex)", "codex", "auth.json"),
    ] {
        let real = realpath_or_lexical(&p.user_home.join(rel));
        let Ok(st) = std::fs::metadata(&real) else { continue; };
        let state = path_state(&real.join(authfile));
        if seen.contains(&(st.dev(), st.ino())) || state == PathState::Absent { continue; }
        seen.insert((st.dev(), st.ino()));
        let email = if state == PathState::Unreadable { None } else if provider == "anthropic" { claude_email(&real) } else { codex_email(&real) };
        push_measured(&mut rows, &mut names, name.to_owned(), provider, Some(&real), email, None);
    }
    let held: HashSet<String> = rows.iter().filter(|r| r.provider == "anthropic")
        .map(|r| r.email.as_deref().unwrap_or("").to_lowercase()).collect();
    for (email, host) in kept {
        if !held.contains(&email.to_lowercase()) {
            push_measured(&mut rows, &mut names, email.clone(), "anthropic", None, Some(email.clone()), Some(host.as_str()));
        }
    }
    rows
}

// -- codex seat capacity -------------------------------------------------------------------------------

/// Stable 16-hex SHA-256 digest of a pooled credential (`account\0<acct>\0user\0<uid>`, else `file\0<file>`).
pub fn member_id(account_id: Option<&str>, user_id: Option<&str>, file: Option<&str>) -> String {
    let raw = match account_id.filter(|s| !s.is_empty()) {
        Some(acct) => format!("account\0{acct}\0user\0{}", user_id.unwrap_or("")),
        None => format!("file\0{}", file.unwrap_or("")),
    };
    sha256_hex(raw.as_bytes())[..16].to_owned()
}

/// One-way 16-hex digest of a member login (an email) for published login -> member-key maps: account emails are
/// private (quoted only hashed), so the map's keys are this digest, never the login. modes.rs hashes a promised
/// reset's account the same way before the lookup.
pub fn login_digest(login: &str) -> String {
    sha256_hex(login.trim().to_lowercase().as_bytes())[..16].to_owned()
}

/// `(key, proven)` for one pooled row: personal plan -> account, team seat -> account+user, else file handle.
pub fn pool_member_key(input: &PoolMemberInput<'_>) -> (Option<String>, bool) {
    if let Some(a) = input.account_id.filter(|s| !s.is_empty()) {
        if personal_plan(input.plan) { return (Some(member_id(Some(a), None, None)), true); }
        if let Some(u) = input.user_id.filter(|s| !s.is_empty()) { return (Some(member_id(Some(a), Some(u), None)), true); }
    }
    let handle = match input.file.filter(|s| !s.is_empty()) {
        Some(f) => f.to_owned(),
        None => { let mut s = input.files.to_vec(); s.sort(); s.join("|") }
    };
    if handle.is_empty() { (None, false) } else { (Some(member_id(None, None, Some(&handle))), false) }
}

/// Named concurrency baseline for a member with no authored plan policy (`codexhomes.baseline_*_seats`).
pub fn seat_capacity(settings: &Settings, tier_word: &str) -> i64 {
    if tier_word == tier(Some("pro")) {
        (settings.number("codexhomes.baseline_pro_seats").unwrap_or(3.0) as i64).max(1)
    } else {
        settings.number("codexhomes.baseline_other_seats").unwrap_or(1.0) as i64
    }
}

/// Aggregate fleet Codex seat capacity over a `PoolCensus`, counting each proven member once.
pub fn codex_capacity<F>(settings: &Settings, census: &PoolCensus, policies_error: Option<&str>, mut resolve_plan: F) -> CapacityReport
where
    F: FnMut(&str, bool, i64, &str) -> PlanDecision,
{
    let (mut creds, mut seen, mut problems, mut total) = (Vec::new(), HashSet::new(), Vec::new(), 0i64);
    for r in pooled_rows(census) {
        if r.disabled || !matches!(r.kind.as_deref(), Some("codex") | None) { continue; }
        let (key, proven) = r.member_key();
        if proven && key.as_ref().is_some_and(|k| !seen.insert(k.clone())) { continue; }
        let t = r.tier.as_deref().unwrap_or("?");
        let plan = resolve_plan(&format!("codex:{}", key.as_deref().unwrap_or("None")), proven, seat_capacity(settings, t), t);
        let n = ((proven || plan.state == "baseline") && r.error.is_none()).then_some(plan.seats).flatten();
        if n.is_none() || !proven {
            let reason = if r.error.is_some() { "pooled file malformed or unreadable".to_owned() }
                else if !proven { "canonical member unproven".to_owned() }
                else { plan.why.unwrap_or_else(|| "plan policy UNKNOWN".to_owned()) };
            problems.push(format!("member capacity UNKNOWN: {reason}"));
        }
        if proven { if let Some(seats) = n { total = total.saturating_add(seats); } }
        creds.push(CapacityCred { email: r.email, tier: t.to_owned(), seats: n });
    }
    let unknown = census.unknown() || !problems.is_empty() || policies_error.is_some();
    let error = if census.unknown() { census.error.clone() }
        else if !problems.is_empty() { Some(problems.join("; ")) }
        else { policies_error.map(|_| "plan policy inventory UNKNOWN".to_owned()) };
    CapacityReport { creds, total, unknown, error }
}

/// Trailing bytes per source Codex rollout inspected by the native launch-headroom gate (`codexhomes.tail_bytes`).
pub(crate) fn codex_tail_bytes(settings: &Settings) -> u64 {
    settings
        .number("codexhomes.tail_bytes")
        .filter(|v| v.is_finite())
        .unwrap_or(65_536.0)
        .clamp(1.0, 16_777_216.0) as u64
}

pub(crate) fn latest_codex_rate_limits(real_home: &Path, settings: &Settings) -> Option<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let tail_bytes = codex_tail_bytes(settings);
    let root = real_home.join("sessions");
    let mut stack = vec![root];
    let mut rollouts: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.file_type().is_symlink() { continue; }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    rollouts.push((mtime, path));
                }
            }
        }
    }
    rollouts.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, path) in rollouts.into_iter().take(3) {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        let mut f = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let Ok(len) = f.metadata().map(|m| m.len()) else { continue };
        let start = len.saturating_sub(tail_bytes);
        if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut buf = Vec::new();
        if f.read_to_end(&mut buf).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        for line in text.lines().rev() {
            if !line.contains("rate_limits") { continue; }
            if let Ok(val) = serde_json::from_str::<Value>(line) {
                if let Some(rl) = val.get("rate_limits").or_else(|| val.get("payload").and_then(|p| p.get("rate_limits"))) {
                    if rl.is_object() {
                        return Some(rl.clone());
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod wave3_hardening_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wave3_codex_capacity_and_stat_settled_saturate_without_overflow() {
        let pro_tok = "a.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9wbGFuX3R5cGUiOiJwcm8ifX0.s";
        let census = PoolCensus {
            kind: PoolKind::Measured,
            records: vec![
                (
                    "a.json".to_owned(),
                    Some(json!({
                        "type": "codex",
                        "account_id": "acct-1",
                        "access_token": pro_tok,
                    })),
                ),
                (
                    "b.json".to_owned(),
                    Some(json!({
                        "type": "codex",
                        "account_id": "acct-2",
                        "access_token": pro_tok,
                    })),
                ),
            ],
            error: None,
        };
        let report = codex_capacity(&Settings::empty(), &census, None, |_, _, _, _| PlanDecision {
            state: "baseline".to_owned(),
            seats: Some(i64::MAX),
            why: None,
        });
        assert_eq!(report.total, i64::MAX);
        assert!(stat_settled((0, 0, 0, i128::MIN, i128::MIN), DEFAULT_STAT_RACY_NS));
    }

    #[test]
    fn latest_codex_rate_limits_respects_codexhomes_tail_bytes() {
        let dir = std::env::temp_dir().join(format!("g5-codexhomes-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sess = dir.join("sessions/2026");
        std::fs::create_dir_all(&sess).unwrap();
        let rl_line = json!({"rate_limits": {"primary": {"used_percent": 42}}}).to_string();
        let pad_line = json!({"note": "x".repeat(400)}).to_string();
        let content = format!("{rl_line}\n{pad_line}\n");
        std::fs::write(sess.join("rollout-001.jsonl"), content).unwrap();

        // Small tail_bytes cuts off the earlier rate_limits line -> None (UNKNOWN)
        let mut small = serde_json::Map::new();
        small.insert("codexhomes.tail_bytes".into(), json!(128));
        assert!(latest_codex_rate_limits(&dir, &Settings::from_doc(small)).is_none());

        // Larger tail_bytes reaches the rate_limits line -> Some(...)
        let mut big = serde_json::Map::new();
        big.insert("codexhomes.tail_bytes".into(), json!(4096));
        let got = latest_codex_rate_limits(&dir, &Settings::from_doc(big)).expect("should read rate_limits");
        assert_eq!(got["primary"]["used_percent"], json!(42));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
