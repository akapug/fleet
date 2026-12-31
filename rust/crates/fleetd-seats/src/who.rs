//! `fleet who` — the held local census, as one printed listing or its JSON.
//!
//! ## What this module does NOT cover (named, so a caller is not lied to)

use crate::census::{claude_sessions, Census, Kind, ProcFs, Row, Source, SourceState, NODE_FIELDS};
use crate::duty::{as_help, asks_help, json_answer, not_served_flag};
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The usage line and the flags `fleet who` takes; `--census-metadata` is valid only beside `--json`. `--now` walks the
/// process table for this call, never the held pass, for a caller that acts on the answer.
const USAGE: &str = "usage: fleet who [--json [--census-metadata]] [--now]
Lists the agent programs that run on this computer: process, account, home, session, folder.
example: fleet who";

fn flags(rest: &[String]) -> Result<(bool, bool, bool), CliAnswer> {
    let usage = || CliAnswer::refuse(2, USAGE.to_owned());
    let (mut json_mode, mut metadata, mut now, mut positional) = (false, false, false, false);
    for (at, word) in rest.iter().enumerate() {
        match word.as_str() {
            "--help" | "-h" => return Err(usage()),
            "--json" => json_mode = true,
            "--census-metadata" => metadata = true,
            "--now" => now = true,
            flag if flag.starts_with("--") => {
                return Err(if asks_help(&rest[at..]) { usage() } else { not_served_flag(flag) });
            }
            _ => positional = true,
        }
    }
    if positional || (metadata && !json_mode) {
        return Err(usage());
    }
    Ok((json_mode, metadata, now))
}

/// The whole `fleet who` verb, over a duty's census and register (its `SeatsDuty::who`): parse the flags, walk once,
/// read the registered seat names and each seat's record, then [`report`]. Duty 1 owns the verb and returns this.
pub(crate) fn serve(duty: &crate::duty::SeatsDuty, call: Option<&Call<'_>>, rest: &[String]) -> CliAnswer {
    let (json_mode, metadata, now) = match flags(rest) {
        Ok(flags) => flags,
        Err(refusal) => return as_help(rest, refusal),
    };
    if let Err(refusal) = crate::duty::allow_who(duty, call) { return refusal }
    let census = if now { duty.walk_census() } else { duty.walk_census_cached() };
    let seats: Vec<String> = match duty.register().names() {
        Ok(names) => names.into_iter().collect(),
        // An unreadable register names no seats; the census still answers, and its scan status carries whether it read.
        Err(_) => Vec::new(),
    };
    let identity = identity(duty);
    report(&census, &seats, &identity, json_mode, metadata)
}

fn environ(proc_root: &std::path::Path, pid: i32) -> Option<BTreeMap<String, String>> {
    let raw = crate::census::RealProc { root: proc_root.to_path_buf() }.file(pid, "environ").ok()?;
    (!raw.is_empty()).then(|| crate::wake::waiters::env_of(&raw))
}

pub(crate) fn identity(duty: &crate::duty::SeatsDuty) -> Identity {
    let (provider_families, native_family) = duty.capacity_fold();
    let native_family = native_family.or_else(|| Some("claude".to_owned()));
    Identity { records: duty.records_shared().unwrap_or_default(), provider_families, native_family, proc_root: Some(duty.proc_root().to_path_buf()) }
}

pub(crate) const WHO_SEATS_SHOWN: usize = 12;

pub(crate) const ROW_FIELDS: [&str; 16] = [
    "pid", "ppid", "child", "provider", "home", "attribution", "account", "cwd", "session", "session_candidates",
    "session_shared", "seat", "cli", "headless", "starttime", "session_via",
];

/// The seats a row's token `provider` is folded from: the register's records by name, and the settings words that map a
/// family to a provider (`capacity.provider_families`, `seats.native_family`).
#[derive(Default)]
pub(crate) struct Identity {
    /// Every registered seat's record, by name (duty 2's `SeatsDuty::records_shared`).
    pub records: std::collections::BTreeMap<String, std::sync::Arc<Map<String, Value>>>,
    /// `capacity.provider_families` words (`anthropic=claude`, ...); empty reads a family as its own word.
    pub provider_families: Vec<String>,
    pub native_family: Option<String>,
    /// The process table a Codex row's environment is re-read from (the duty's `/proc`); None reads no environment, so a
    /// Codex row whose seat names no family is `UNKNOWN`.
    pub proc_root: Option<std::path::PathBuf>,
}

const NATIVE_HARNESS: &str = "claude-native";
const TOKEN_UNKNOWN: &str = "UNKNOWN";

pub(crate) fn provider(row: &Row, identity: &Identity) -> String {
    if !matches!(row.kind, Kind::Anthropic | Kind::Codex) {
        return row.kind.as_word().unwrap_or(TOKEN_UNKNOWN).to_owned();
    }
    if row.attribution == "environ-unreadable" {
        return TOKEN_UNKNOWN.to_owned();
    }
    let record = row.seat.as_ref().and_then(|seat| identity.records.get(seat).map(std::sync::Arc::as_ref));
    let native = (row.kind == Kind::Anthropic)
        .then(|| record.and_then(|r| r.get("harness").and_then(Value::as_str)).filter(|h| *h == NATIVE_HARNESS))
        .flatten()
        .and(identity.native_family.clone());
    let family = record
        .and_then(|r| r.get("family").and_then(Value::as_str))
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
        .or(native)
        .or_else(|| row.family_env.clone());
    let named = provider_word(family.as_deref(), &identity.provider_families);
    if row.kind == Kind::Anthropic || named != TOKEN_UNKNOWN {
        return named;
    }
    let env = identity.proc_root.as_deref().and_then(|root| environ(root, row.pid));
    let config = codex_provider_id(row.home.as_deref(), env.as_ref());
    if config == TOKEN_UNKNOWN {
        return config;
    }
    let family = family_word(&config, &identity.provider_families);
    provider_word(Some(&family), &identity.provider_families)
}

const CODEX_DEFAULT_PROVIDER: &str = "openai";
const CODEX_BASE_URL_ENV: &str = "OPENAI_BASE_URL";
const CODEX_CONFIG_MAX_BYTES: u64 = 1 << 20;

fn codex_provider_id(home: Option<&str>, env: Option<&BTreeMap<String, String>>) -> String {
    let (Some(home), Some(env)) = (home.filter(|h| !h.is_empty()), env) else {
        return TOKEN_UNKNOWN.to_owned();
    };
    let target = match fleetd_infra::fs::shared_target(&std::path::Path::new(home).join("config.toml")) {
        Ok(target) => target,
        Err(_) => return TOKEN_UNKNOWN.to_owned(),
    };
    let raw = match fleetd_infra::fs::read_no_follow(&target, CODEX_CONFIG_MAX_BYTES, false) {
        Ok((bytes, _)) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return TOKEN_UNKNOWN.to_owned(),
    };
    let Some(doc) = std::str::from_utf8(&raw).ok().and_then(|text| text.parse::<toml::Table>().ok()) else {
        return TOKEN_UNKNOWN.to_owned();
    };
    let word = |table: Option<&toml::Table>| table.and_then(|t| t.get("model_provider")).and_then(toml::Value::as_str).map(str::to_owned);
    let profile = doc.get("profile").and_then(toml::Value::as_str);
    let chosen = profile.and_then(|p| doc.get("profiles").and_then(toml::Value::as_table)?.get(p)?.as_table());
    let provider = word(chosen).filter(|p| !p.is_empty()).or_else(|| word(Some(&doc)).filter(|p| !p.is_empty()));
    let provider = provider.unwrap_or_else(|| CODEX_DEFAULT_PROVIDER.to_owned());
    if !valid_family_word(&provider) || (provider == CODEX_DEFAULT_PROVIDER && env.get(CODEX_BASE_URL_ENV).is_some_and(|v| !v.is_empty())) {
        return TOKEN_UNKNOWN.to_owned();
    }
    provider
}

fn family_word(provider: &str, words: &[String]) -> String {
    words
        .iter()
        .filter_map(|w| w.split_once('=').filter(|(p, f)| !p.is_empty() && !f.is_empty()))
        .rfind(|(p, _)| p.trim() == provider)
        .map(|(_, f)| f.trim().to_owned())
        .unwrap_or_else(|| provider.to_owned())
}

fn provider_word(family: Option<&str>, words: &[String]) -> String {
    let Some(family) = family.filter(|f| valid_family_word(f)) else {
        return TOKEN_UNKNOWN.to_owned();
    };
    let mut inverse: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for word in words {
        let (provider, fam) = match word.split_once('=') {
            Some((p, f)) if !p.is_empty() && !f.is_empty() => (p.trim(), f.trim()),
            _ => continue,
        };
        inverse.entry(fam).or_insert(provider);
    }
    inverse.get(family).map(|p| (*p).to_owned()).unwrap_or_else(|| family.to_owned())
}

fn valid_family_word(word: &str) -> bool {
    let mut chars = word.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && word.len() <= 32
        && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

const CLAUDE_JSON_MAX_BYTES: u64 = 32 << 20;
const ACCOUNT_CACHE_CAP: usize = 64;
const ACCOUNT_RACY_NS: i64 = 2_000_000_000;

#[derive(Clone, PartialEq, Eq)]
struct AccountStat {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

#[derive(Clone, PartialEq, Eq)]
enum AccountRead {
    Email(String),
    NoLogin,
    Unread,
    Corrupt,
}

type AccountCacheMap = std::collections::HashMap<std::path::PathBuf, (AccountStat, AccountRead)>;
static ACCOUNT_CACHE: std::sync::OnceLock<std::sync::Mutex<AccountCacheMap>> = std::sync::OnceLock::new();

/// own-stamp: a saturating ns fold, settled on the account's own clock reading
fn account_stat(path: &std::path::Path) -> Option<(AccountStat, bool)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let now_ns = fleetd_infra::time::unix_now_ns()
        .map_or(0, |ns| ns.clamp(0, i128::from(i64::MAX)) as i64);
    let settled = now_ns.saturating_sub(mtime_ns) >= ACCOUNT_RACY_NS
        && now_ns.saturating_sub(ctime_ns) >= ACCOUNT_RACY_NS;
    Some((AccountStat { dev: meta.dev(), ino: meta.ino(), size: meta.size(), mtime_ns, ctime_ns }, settled))
}

/// Streaming JSON extractor for `.claude.json`'s `oauthAccount.emailAddress` with zero DOM `Value`
/// allocations for the remaining 99.9% of the file (~368 KiB..32 MiB), while still validating full
/// JSON syntax so corrupt configs return `AccountRead::Corrupt` and non-object/non-string fields
/// return `AccountRead::NoLogin` (exact parity with `serde_json::from_slice::<Value>`).
fn parse_claude_account(bytes: &[u8]) -> AccountRead {
    use serde::de::{Deserialize, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

    struct MaybeString(Option<String>);
    impl<'de> Deserialize<'de> for MaybeString {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = MaybeString;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(MaybeString((!v.is_empty()).then(|| v.to_owned())))
                }
                fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                    Ok(MaybeString((!v.is_empty()).then_some(v)))
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
                fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
                fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(MaybeString(None))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(MaybeString(None))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct OauthAccount(Option<String>);
    impl<'de> Deserialize<'de> for OauthAccount {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = OauthAccount;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(OauthAccount(None)) }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(OauthAccount(None))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut email = None;
                    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                        if key == "emailAddress" {
                            email = map.next_value::<MaybeString>()?.0;
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(OauthAccount(email))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct RootSeed;
    impl<'de> DeserializeSeed<'de> for RootSeed {
        type Value = Option<String>;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Option<String>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
                fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
                fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
                fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
                fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
                fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(None) }
                fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(None) }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(None)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut email = None;
                    while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                        if key == "oauthAccount" {
                            email = map.next_value::<OauthAccount>()?.0;
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(email)
                }
            }
            d.deserialize_any(V)
        }
    }

    let mut de = serde_json::Deserializer::from_slice(bytes);
    match RootSeed.deserialize(&mut de).and_then(|email| de.end().map(|()| email)) {
        Ok(Some(email)) => AccountRead::Email(email),
        Ok(None) => AccountRead::NoLogin,
        Err(_) => AccountRead::Corrupt,
    }
}

pub fn account_of(kind: &str, home: Option<&str>) -> Option<String> {
    let home = home.filter(|h| !h.is_empty())?;
    if kind == "codex" {
        return std::path::Path::new(home).file_name().map(|n| n.to_string_lossy().into_owned());
    }
    if kind != "anthropic" {
        return None;
    }
    let path = std::path::Path::new(home).join(".claude.json");
    let read = match fleetd_infra::fs::shared_target(&path) {
        // A config path that would not resolve (a chain through a missing directory, a loop) is unread, never the
        // login-less marker; only an absent name (shared_target's Ok) may reach the cache and the read below.
        Err(_) => AccountRead::Unread,
        Ok(_target) if std::fs::symlink_metadata(&path).is_err() => AccountRead::NoLogin,
        Ok(target) => {
            let stat = account_stat(&target);
            if let Some((ref key, true)) = stat {
                if let Ok(guard) = ACCOUNT_CACHE.get_or_init(Default::default).lock() {
                    if let Some((held, cached)) = guard.get(&target) {
                        if held == key {
                            let hit = cached.clone();
                            drop(guard);
                            return Some(account_mark(home, &hit));
                        }
                    }
                }
            }
            let outcome = match fleetd_infra::fs::read_no_follow(&target, CLAUDE_JSON_MAX_BYTES, false) {
                Ok((bytes, _)) => {
                    let outcome = parse_claude_account(&bytes);
                    if let Some((key, true)) = stat {
                        if let Ok(mut guard) = ACCOUNT_CACHE.get_or_init(Default::default).lock() {
                            if guard.len() >= ACCOUNT_CACHE_CAP && !guard.contains_key(&target) {
                                guard.clear();
                            }
                            guard.insert(target, (key, outcome.clone()));
                        }
                    }
                    outcome
                }
                // A config that would not read: re-read on the next answer, never cached (the old code cached nothing
                // on a failed read either).
                Err(_) => AccountRead::Unread,
            };
            outcome
        }
    };
    Some(account_mark(home, &read))
}

fn account_mark(home: &str, read: &AccountRead) -> String {
    let dir = std::path::Path::new(home)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match read {
        AccountRead::Email(email) => email.clone(),
        AccountRead::NoLogin => format!("unidentified#{dir}"),
        AccountRead::Unread => format!("unread#{dir}"),
        AccountRead::Corrupt => format!("corrupt#{dir}"),
    }
}

/// One row as the [`ROW_FIELDS`] JSON projection, over the folded `provider` and `account`.
pub(crate) fn row_view(row: &Row, provider: &str, account: Option<&str>, candidates: &[String]) -> Value {
    let mut out = Map::new();
    for field in ROW_FIELDS {
        out.insert(field.to_owned(), row_field(row, provider, account, candidates, field));
    }
    Value::Object(out)
}

fn row_field(row: &Row, provider: &str, account: Option<&str>, candidates: &[String], field: &str) -> Value {
    match field {
        "pid" => json!(row.pid),
        "ppid" => json!(row.ppid),
        "child" => json!(row.child),
        "provider" => json!(provider),
        "home" => json!(row.home),
        "attribution" => json!(row.attribution),
        "account" => json!(account),
        "cwd" => json!(row.cwd),
        "session" => json!(row.session),
        "session_candidates" => json!(candidates),
        "session_shared" => json!(row.session_shared),
        "seat" => json!(row.seat),
        "cli" => json!(row.cli),
        "headless" => json!(row.headless),
        "starttime" => json!(row.starttime),
        "session_via" => json!(row.session_via),
        _ => Value::Null,
    }
}

pub(crate) fn scan(census: &Census) -> Value {
    json!({
        "complete": census.complete(),
        "listing_failed": listing_failed(census),
        "unclassified": census.unclassified,
    })
}

fn listing_failed(census: &Census) -> bool {
    matches!(census.sources.get(&Source::ProcListing), Some(SourceState::Unreadable(_)))
}

pub(crate) fn incomplete_note(census: &Census) -> Option<String> {
    if census.complete() {
        return None;
    }
    let why = if listing_failed(census) {
        "THE PROCESS TABLE COULD NOT BE READ".to_owned()
    } else {
        format!(
            "{} pids could not be classified ({})",
            census.unclassified.len(),
            census.unclassified.iter().take(6).map(i32::to_string).collect::<Vec<_>>().join(", ")
        )
    };
    Some(format!("fleet who: SCAN INCOMPLETE - {why}: this listing is a FLOOR, not the fleet."))
}

fn unseen_line(unseen: &[String]) -> Option<String> {
    if unseen.is_empty() {
        return None;
    }
    let shown = unseen.iter().take(WHO_SEATS_SHOWN).cloned().collect::<Vec<_>>().join(", ");
    let more = if unseen.len() > WHO_SEATS_SHOWN {
        format!(" and {} more", unseen.len() - WHO_SEATS_SHOWN)
    } else {
        String::new()
    };
    Some(format!(
        "fleet who: {} seat{} known with no process seen on this host (another CLI or host may run it; `fleet seat list` \
says each one's state): {shown}{more}",
        unseen.len(),
        if unseen.len() == 1 { "" } else { "s" }
    ))
}

/// The whole `fleet who` answer: text lines (default) or a JSON document (`--json`), plus any incomplete-scan note.
/// `seats` is the register's names, so a seat the scan cannot see is still named. `metadata` renders the
/// `--census-metadata` projection instead (`--json` only, which the caller's usage enforces).
pub(crate) fn report(census: &Census, seats: &[String], identity: &Identity, json_mode: bool, metadata: bool) -> CliAnswer {
    let notes: Vec<String> = incomplete_note(census).into_iter().collect();
    let unseen: Vec<String> = seats
        .iter()
        .filter(|seat| census.by_seat.get(*seat).is_none_or(Vec::is_empty))
        .cloned()
        .collect();
    if metadata {
        let rows: Vec<Value> = census
            .rows
            .iter()
            .map(|row| {
                let mut clean = Map::new();
                for field in NODE_FIELDS {
                    clean.insert(field.to_owned(), node_field(row, field));
                }
                Value::Object(clean)
            })
            .collect();
        let mut answer = json_answer(&json!({"rows": rows, "scan": scan(census)}));
        answer.notes = notes;
        return answer;
    }
    let mut accounts: BTreeMap<(&str, Option<&str>), Option<String>> = BTreeMap::new();
    let folded: Vec<(&Row, String, Option<String>, Vec<String>)> = census
        .rows
        .iter()
        .map(|row| {
            let provider = provider(row, identity);
            let kind = row.kind.as_word().unwrap_or_default();
            let account = accounts.entry((kind, row.home.as_deref())).or_insert_with(|| account_of(kind, row.home.as_deref())).clone();
            (row, provider, account, candidates(row))
        })
        .collect();
    let known = unseen_line(&unseen);
    if json_mode {
        let rows: Vec<Value> = folded
            .iter()
            .map(|(row, provider, account, candidates)| row_view(row, provider, account.as_deref(), candidates))
            .collect();
        let doc = json!({"rows": rows, "scan": scan(census), "unseen_seats": unseen});
        let lines = fleetd_infra::pyjson::dumps_value(&doc, Some(2), false).split('\n').map(str::to_owned).collect();
        return CliAnswer { lines, notes, rc: 0 };
    }
    if folded.is_empty() {
        let mut lines = vec!["fleet who: no live claude/codex agent processes.".to_owned()];
        lines.extend(known);
        return CliAnswer { lines, notes, rc: 0 };
    }
    let mut lines = vec![
        format!(
            "fleet who: {} agent process{} (pid -> cred)",
            folded.len(),
            if folded.len() == 1 { "" } else { "es" }
        ),
        format!(
            "  {:<8} {:<9} {:<28} {:<26} {:<40} {}",
            "pid", "provider", "account", "home", "session", "cwd"
        ),
    ];
    for (row, provider, account, candidates) in &folded {
        let account = account.clone().unwrap_or_else(|| "-".to_owned());
        let home = row.home.clone().unwrap_or_else(|| "-".to_owned());
        let session = session_cell(row, candidates);
        let cwd = row.cwd.clone().unwrap_or_else(|| "-".to_owned());
        lines.push(format!(
            "  {:<8} {:<9} {:<28} {:<26} {:<40} {}{}",
            row.pid,
            provider,
            truncate(&account, 28),
            truncate(&home, 26),
            truncate(&session, 40),
            cwd,
            marks(row),
        ));
    }
    lines.extend(known);
    CliAnswer { lines, notes, rc: 0 }
}

fn candidates(row: &Row) -> Vec<String> {
    match (&row.kind, &row.home, &row.cwd) {
        (Kind::Anthropic, Some(home), Some(cwd)) => claude_sessions(home, cwd),
        _ => Vec::new(),
    }
}

fn session_cell(row: &Row, candidates: &[String]) -> String {
    match &row.session {
        Some(session) if !session.is_empty() => session.clone(),
        _ if !candidates.is_empty() => format!("{}?", candidates.iter().take(2).cloned().collect::<Vec<_>>().join(", ")),
        _ => "-".to_owned(),
    }
}

fn marks(row: &Row) -> String {
    let mut marks = String::new();
    if row.child {
        marks.push_str(" [child]");
    }
    if row.session_shared {
        marks.push_str(" [SHARED]");
    }
    if row.attribution == "environ-unreadable" {
        marks.push_str(" [ENVIRON-UNREADABLE]");
    }
    marks
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn node_field(row: &Row, field: &str) -> Value {
    match field {
        "seat" => json!(row.seat),
        "pid" => json!(row.pid),
        "starttime" => json!(row.starttime),
        "session" => json!(row.session),
        "home" => json!(row.home),
        "session_via" => json!(row.session_via),
        "child" => json!(row.child),
        "headless" => json!(row.headless),
        _ => Value::Null,
    }
}

const SEAT_USAGE: &str = "usage: fleet seat who <seat> [--json]
Says whether a message can go straight into the agent's program, or only by a chat row.
example: fleet seat who my-agent";

pub(crate) const SEAT_WHO_ENV: [&str; 2] = ["CLAUDE_CONFIG_DIR", "HOME"];

pub(crate) fn seat_serve(duty: &crate::duty::SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let json_mode = rest.iter().any(|w| w == "--json");
    let words: Vec<&String> = rest.iter().filter(|w| *w != "--json").collect();
    let [seat] = words[..] else { return CliAnswer::refuse(2, SEAT_USAGE.to_owned()) };
    if seat.starts_with('-') {
        return CliAnswer::refuse(2, SEAT_USAGE.to_owned());
    }
    if let Err(refusal) = crate::duty::allow_who(duty, Some(call)) { return refusal }
    let env: std::collections::BTreeMap<String, String> = call.request.get("env").and_then(Value::as_object)
        .map(|env| env.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect())
        .unwrap_or_default();
    let sender = crate::census::resolve_home("anthropic", &env).0;
    let doc = native_target(duty, seat, sender.as_deref());
    let rc = i32::from(doc["state"] != "same-home");
    CliAnswer::out(rc, vec![if json_mode { Value::Object(doc).to_string() } else { target_line(&doc) }])
}

fn native_target(duty: &crate::duty::SeatsDuty, seat: &str, sender: Option<&str>) -> Map<String, Value> {
    let now = duty.current_name_of()(seat).and_then(Result::ok);
    let seat = now.as_deref().unwrap_or(seat);
    let record = duty.register().get_map(seat).ok().flatten();
    let census = duty.walk_census_cached();
    let (pane, pane_error) = duty.pane_of(seat, record.as_ref(), &census);
    let pane_live = pane.as_ref().is_some_and(|p| p.alive || p.orphaned);
    let pane_handle = pane.as_ref().map(|p| p.handle.clone()).filter(|h| !h.is_empty());
    let handle = pane_handle.clone().map(Value::String).or_else(|| record.as_ref().and_then(|r| r.get("handle").cloned()));
    let rows: Vec<&Row> = census.by_seat.get(seat).map(|pids| pids.iter().filter_map(|pid| census.rows.iter().find(|r| r.pid == *pid)).collect()).unwrap_or_default();
    let alive = if pane_live || !rows.is_empty() { json!(true) } else if pane_error.is_some() || census.absence(seat).is_err() { Value::Null } else { json!(false) };
    let base = json!({"seat": seat, "state": "UNKNOWN", "name": null, "status": null, "pid": null, "home": null,
                      "sender_home": sender, "alive": alive, "handle": handle, "why": null});
    let with = |pairs: Vec<(&str, Value)>| {
        let mut doc = base.as_object().cloned().unwrap_or_default();
        doc.extend(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)));
        doc
    };
    if let (true, Some(h)) = (rows.is_empty(), pane_handle.as_deref().filter(|_| pane_live)) {
        let host = record.as_ref().and_then(|r| r.get("pane_host")).and_then(Value::as_str).filter(|h| !h.is_empty()).unwrap_or("its pane host");
        return with(vec![("state", json!("not-claude")), ("why", json!(format!("its live pane {h} on {host} writes no Claude Code session record")))]);
    }
    let Some(sender) = sender.filter(|h| !h.is_empty()) else {
        return with(vec![("why", json!("this process's own config home could not be read"))]);
    };
    let Some(row) = rows.first() else {
        if !census.complete() {
            return with(vec![("why", json!("the process census did not complete, so no live process of this seat is unproven"))]);
        }
        if let Some(why) = census.unproven(seat) { return with(vec![("why", json!(why))]); }
        return with(vec![("state", json!("not-live")), ("why", json!("no live process of this seat"))]);
    };
    let pid = row.pid;
    let Some(home) = row.home.as_deref() else {
        return with(vec![("pid", json!(pid)), ("why", json!(format!("its live process (pid {pid}) names no config home")))]);
    };
    let read = match fleetd_infra::fs::read_regular(&std::path::Path::new(home).join("sessions").join(format!("{pid}.json"))) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return with(vec![("state", json!("not-claude")), ("pid", json!(pid)), ("home", json!(home)),
                             ("why", json!(format!("its live pane (pid {pid}) writes no Claude Code session record")))]);
        }
        Err(e) => Err(if e.kind() == std::io::ErrorKind::PermissionDenied { "PermissionError" } else { "OSError" }),
        Ok(bytes) => match String::from_utf8(bytes) {
            Err(_) => Err("UnicodeDecodeError"),
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(session)) => Ok(session),
                Ok(_) => Err("not a JSON object"),
                Err(_) => Err("JSONDecodeError"),
            },
        },
    };
    let session = match read {
        Ok(session) => session,
        Err(class) => return with(vec![("pid", json!(pid)), ("home", json!(home)), ("why", json!(format!("its session record could not be read ({class})")))]),
    };
    let same = realpath(std::path::Path::new(home)) == realpath(std::path::Path::new(sender));
    let why = if same { format!("same config home ({home})") } else { format!("on another config home ({home}); this process is on {sender}") };
    with(vec![("state", json!(if same { "same-home" } else { "cross-home" })), ("name", session.get("name").cloned().unwrap_or(Value::Null)),
              ("status", session.get("status").cloned().unwrap_or(Value::Null)), ("pid", json!(pid)), ("home", json!(home)), ("why", json!(why))])
}

/// `os.path.realpath` (not strict): the longest part that exists is resolved, the rest is kept as written.
fn realpath(path: &std::path::Path) -> std::path::PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => realpath(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn target_line(doc: &Map<String, Value>) -> String {
    let text = |key: &str| match doc.get(key) {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True".to_owned() } else { "False".to_owned() },
        Some(other) => other.to_string(),
    };
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    };
    let (seat, name, why) = (text("seat"), text("name"), text("why"));
    let status = if truthy(doc.get("status")) { format!(" ({})", text("status")) } else { String::new() };
    match doc.get("state").and_then(Value::as_str) {
        Some("same-home") => format!("{seat}: native target {name}{status} - {why}, so a native DM reaches it: SendMessage to {name}. The chat row stays the durable record."),
        Some("cross-home") => format!("{seat}: native target {name}{status} is {why}. A native DM cannot reach it from here; the chat row is the only transport."),
        Some("not-live" | "not-claude") => format!("{seat}: no native target - {why}. The chat row is the only transport."),
        _ => format!("{seat}: native target UNKNOWN - {why}. Nothing was verified about native delivery, so the chat row is the only transport."),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_word_folds_family_through_the_map_first_pair_wins() {
        let words = ["codex=codex".to_owned(), "openai=codex".to_owned()];
        assert_eq!(provider_word(Some("codex"), &words), "codex");
        assert_eq!(provider_word(Some("ds4pro"), &words), "ds4pro");
        // Nothing named is UNKNOWN, never a guess.
        assert_eq!(provider_word(None, &words), "UNKNOWN");
    }

    #[test]
    fn an_unseen_seat_is_named_and_capped() {
        let unseen: Vec<String> = (0..14).map(|i| format!("seat-{i:02}")).collect();
        let line = unseen_line(&unseen).expect("unseen");
        assert!(line.contains("14 seats known with no process seen"), "{line}");
        assert!(line.ends_with("and 2 more"), "{line}");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn run_no_hang<T: Send + 'static>(fifo: std::path::PathBuf, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(v) => {
                let _ = handle.join();
                v
            }
            Err(_) => {
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("blocked on FIFO {}", fifo.display());
            }
        }
    }

    #[test]
    fn codex_provider_id_and_account_of_do_not_block_on_fifo() {
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-who-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        let claude = dir.join(".claude.json");
        assert!(std::process::Command::new("mkfifo").arg(&cfg).status().unwrap().success());
        assert!(std::process::Command::new("mkfifo").arg(&claude).status().unwrap().success());
        let home_s = dir.to_string_lossy().into_owned();
        let h1 = home_s.clone();
        let prov = run_no_hang(cfg, move || codex_provider_id(Some(&h1), Some(&BTreeMap::new())));
        assert_eq!(prov, TOKEN_UNKNOWN);
        let h2 = home_s.clone();
        let acct = run_no_hang(claude, move || account_of("anthropic", Some(&h2)));
        assert!(acct.as_deref().is_some_and(|s| s.starts_with("unread#")), "FIFO .claude.json must be unread#: {acct:?}");
        let link_home = dir.join("link-home");
        std::fs::create_dir_all(&link_home).unwrap();
        let real_json = dir.join("real.json");
        std::fs::write(&real_json, json!({"oauthAccount": {"emailAddress": "alice@example.com"}}).to_string()).unwrap();
        std::os::unix::fs::symlink(&real_json, link_home.join(".claude.json")).unwrap();
        assert_eq!(account_of("anthropic", Some(&link_home.to_string_lossy())), Some("alice@example.com".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod help_tests {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_who_says_what_it_lists() {
        for (page, first, example) in [
            (USAGE, "usage: fleet who [--json [--census-metadata]] [--now]", "example: fleet who"),
            (SEAT_USAGE, "usage: fleet seat who <seat> [--json]", "example: fleet seat who "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
