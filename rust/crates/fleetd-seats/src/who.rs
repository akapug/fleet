//! `fleet who` — the held local census, as one printed listing or its JSON. Gen3 `fleetd/seats/verbs.py`
//! `census_rows` (1173-1205) over `procs.census_metadata` (547-553), ported against gen5's [`Census`].
//!
//! Owns: the [`ROW_FIELDS`] projection (`fleet who --json` prints these, gen3 verbs.py:31), the [`NODE_FIELDS`]
//! metadata-only projection (`--census-metadata`), the fixed-width text table and its `known with no process seen` line
//! ([`WHO_SEATS_SHOWN`] seats at most), the incomplete-scan note (a floor is never the fleet), and `unseen_seats`. It
//! reads only a [`Census`], the register's seat names, and (for the account cell) a home's `.claude.json`; it asks no
//! process for a credential.
//!
//! ## What this module does NOT cover (named, so a caller is not lied to)
//!
//! - **which registered seats the census cannot see**: gen3 asks `self.register.names()`, and the register is the
//!   caller's; [`report`] takes that name slice rather than reading it.
//! - **a Codex or vendor row's `session_candidates`**: empty here as in gen3 `_row` (procs.py:887-897); Codex's rollout
//!   session is the `sessions` module's word, and a vendor family's own-session word needs its record.
//! - **the account for a provider that names no home**: `account_of` answers `None` when `home` is absent.
//!
//! Read here, not on every census walk (gen3 read them in `_row` behind its walk memo, procs.py:887-916): a Claude row's
//! `session_candidates` (its project folder's newest transcripts), its `account` (a home's `.claude.json`, read once
//! per home per answer and bounded, as gen3's Rust lift bounded it), and a Codex row's config provider
//! (`config.toml`'s `model_provider`, tokensource.py:62-99). The walks the seat facts and the health tick run list no
//! project folder and open no credential home.

use crate::census::{claude_sessions, Census, Kind, ProcFs, Row, Source, SourceState, NODE_FIELDS};
use crate::duty::{as_help, asks_help, json_answer, not_served_flag};
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The usage line and the two flags `fleet who` takes; `--census-metadata` is valid only beside `--json`.
const USAGE: &str = "usage: fleet who [--json [--census-metadata]]";

/// Parse `fleet who`'s words as gen3's `parse(args, flags=("--json", "--census-metadata"))` reads them (verbs.py:129-151,
/// 1173-1175): `Ok((json, metadata))`, or the answer the call gets. A help word stops the parse with the usage (the
/// caller turns it into usage on stdout, exit 0, as gen3's cli.run `as_help` does); an unknown `--flag` is gen3's
/// NotMoved, `<flag> is not served here`, exit 2; a positional (a single-dash word too) and `--census-metadata` without
/// `--json` are the usage refusal, exit 2.
fn flags(rest: &[String]) -> Result<(bool, bool), CliAnswer> {
    let usage = || CliAnswer::refuse(2, USAGE.to_owned());
    let (mut json_mode, mut metadata, mut positional) = (false, false, false);
    for (at, word) in rest.iter().enumerate() {
        match word.as_str() {
            "--help" | "-h" => return Err(usage()),
            "--json" => json_mode = true,
            "--census-metadata" => metadata = true,
            flag if flag.starts_with("--") => {
                return Err(if asks_help(&rest[at..]) { usage() } else { not_served_flag(flag) });
            }
            _ => positional = true,
        }
    }
    if positional || (metadata && !json_mode) {
        return Err(usage());
    }
    Ok((json_mode, metadata))
}

/// The whole `fleet who` verb, over a duty's census and register (its `SeatsDuty::who`): parse the flags, walk once,
/// read the registered seat names and each seat's record, then [`report`]. Duty 1 owns the verb and returns this.
pub(crate) fn serve(duty: &crate::duty::SeatsDuty, rest: &[String]) -> CliAnswer {
    let (json_mode, metadata) = match flags(rest) {
        Ok(flags) => flags,
        Err(refusal) => return as_help(rest, refusal),
    };
    let census = duty.walk_census_cached();
    let seats: Vec<String> = match duty.register().names() {
        Ok(names) => names.into_iter().collect(),
        // An unreadable register names no seats; the census still answers, and its scan status carries whether it read.
        Err(_) => Vec::new(),
    };
    let identity = identity(duty);
    report(&census, &seats, &identity, json_mode, metadata)
}

/// A process's environment, re-read for the one fold that needs more of it than the walk kept: a Codex row whose seat
/// names no family, which reads `OPENAI_BASE_URL`'s presence (tokensource.py:93). None is gen3's unreadable environ.
fn environ(proc_root: &std::path::Path, pid: i32) -> Option<BTreeMap<String, String>> {
    let raw = crate::census::RealProc { root: proc_root.to_path_buf() }.file(pid, "environ").ok()?;
    (!raw.is_empty()).then(|| crate::wake::waiters::env_of(&raw))
}

/// The records and family words each row's `provider` folds from: the register's records and the two settings words gen3
/// reads (`capacity.provider_families`, `seats.native_family`), the native family defaulting to `claude` as the catalog
/// ships it. The family words come through the duty's settings fold (shipped default included), never a raw read alone.
pub(crate) fn identity(duty: &crate::duty::SeatsDuty) -> Identity {
    let (provider_families, native_family) = duty.capacity_fold();
    let native_family = native_family.or_else(|| Some("claude".to_owned()));
    Identity { records: duty.records().unwrap_or_default(), provider_families, native_family, proc_root: Some(duty.proc_root().to_path_buf()) }
}

/// How many seats `fleet who` names that it sees no process for; the rest are counted (gen3 verbs.py:30).
pub(crate) const WHO_SEATS_SHOWN: usize = 12;

/// The fields `fleet who --json` prints per row, in gen3's order (verbs.py:31-32). Each is real on a [`Row`], or folded
/// from one by [`provider`]/[`account_of`]; a field the census did not read is `null`, never fabricated.
pub(crate) const ROW_FIELDS: [&str; 16] = [
    "pid", "ppid", "child", "provider", "home", "attribution", "account", "cwd", "session", "session_candidates",
    "session_shared", "seat", "cli", "headless", "starttime", "session_via",
];

/// The seats a row's token `provider` is folded from: the register's records by name, and the settings words that map a
/// family to a provider (`capacity.provider_families`, `seats.native_family`).
#[derive(Default)]
pub(crate) struct Identity {
    /// Every registered seat's record, by name (duty 2's `SeatsDuty::records`).
    pub records: std::collections::BTreeMap<String, Map<String, Value>>,
    /// `capacity.provider_families` words (`anthropic=claude`, ...); empty reads a family as its own word.
    pub provider_families: Vec<String>,
    /// `seats.native_family` (a `claude-native` record with none spends this); `None` is gen3's absent.
    pub native_family: Option<String>,
    /// The process table a Codex row's environment is re-read from (the duty's `/proc`); None reads no environment, so a
    /// Codex row whose seat names no family is `UNKNOWN`.
    pub proc_root: Option<std::path::PathBuf>,
}

/// The harness word a native Claude seat's record carries (tokensource.py:11 `NATIVE_HARNESS`).
const NATIVE_HARNESS: &str = "claude-native";
/// Nothing named reads the word, and it is printed, never a blank (tokensource.py:9).
const TOKEN_UNKNOWN: &str = "UNKNOWN";

/// One row's token `provider`: whose tokens it spends, from its seat's token source, never its binary (procs.py:906-916
/// `_source`, tokensource.py:46-55 `provider_of` and 102-114 `codex_provider_of`). An environment the walk could not read is
/// `UNKNOWN`. A Claude process folds its record's family, else the box's native family for a `claude-native` record, else
/// its launch's `FLEET_MODEL_FAMILY`, through `capacity.provider_families`; a Codex process the same without the native
/// family, and when nothing is named, the provider its `config.toml` points at. A family the map does not name is its
/// own word; nothing named is `UNKNOWN`, never a guess. A vendor process keeps its own word.
pub(crate) fn provider(row: &Row, identity: &Identity) -> String {
    if !matches!(row.kind, Kind::Anthropic | Kind::Codex) {
        return row.kind.as_word().unwrap_or(TOKEN_UNKNOWN).to_owned();
    }
    if row.attribution == "environ-unreadable" {
        return TOKEN_UNKNOWN.to_owned();
    }
    let record = row.seat.as_ref().and_then(|seat| identity.records.get(seat));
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

/// Codex's own provider id when its config names none, and the environment name that moves that provider's endpoint
/// elsewhere; only the key's presence is read (tokensource.py:58-63).
const CODEX_DEFAULT_PROVIDER: &str = "openai";
const CODEX_BASE_URL_ENV: &str = "OPENAI_BASE_URL";
const CODEX_CONFIG_MAX_BYTES: u64 = 1 << 20;

/// tokensource.py:66-99 `codex_provider_id`: the provider id a Codex home's `config.toml` points at (its active
/// profile's `model_provider`, else the root's, else Codex's default), or `UNKNOWN`: no environment or home, a config that
/// will not read or parse or is past 1 MiB, a provider that is not a plain word, or the default provider with its endpoint
/// moved by the launch. A missing config is Codex's default. Nothing of the file is returned or printed.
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

/// tokensource.py:31-33 `family_word`: the family a provider's pool is named for (`anthropic` -> `claude`), else the
/// provider's own word; the LAST pair naming the provider wins, as a dict built from the words does.
fn family_word(provider: &str, words: &[String]) -> String {
    words
        .iter()
        .filter_map(|w| w.split_once('=').filter(|(p, f)| !p.is_empty() && !f.is_empty()))
        .rfind(|(p, _)| p.trim() == provider)
        .map(|(_, f)| f.trim().to_owned())
        .unwrap_or_else(|| provider.to_owned())
}

/// tokensource.py:33-43 `_provider_word`: the FIRST pair naming `family` wins (`codex=codex` before `openai=codex`), a
/// family the map does not name stays itself, and no family (or one that is not a plain word) reads `UNKNOWN`.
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

/// tokensource.py:13-15 `valid_family`: a plain lowercase word, `[a-z][a-z0-9_-]{0,31}`.
fn valid_family_word(word: &str) -> bool {
    let mut chars = word.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && word.len() <= 32
        && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// A Claude config is a whole harness config (gen3 measured 19.4 MB, procs.py:193-194): past this it names the directory.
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

type AccountCacheMap = std::collections::HashMap<std::path::PathBuf, (AccountStat, Option<String>)>;
static ACCOUNT_CACHE: std::sync::OnceLock<std::sync::Mutex<AccountCacheMap>> = std::sync::OnceLock::new();

pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let r = Reading::new("seats.who.account_cache", "who.rs:ACCOUNT_CACHE", "claude.json account stat cache")
        .bound(ACCOUNT_CACHE_CAP)
        .bound_bytes((ACCOUNT_CACHE_CAP as u64) * 256);
    vec![match ACCOUNT_CACHE.get() {
        Some(m) => r.read(m, |rd, c| rd.entries(c.len()).bytes((c.len() as u64) * 192).estimate()),
        None => r.entries(0).bytes(0),
    }]
}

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

/// A home's name, as the old account table has it (procs.py:189-208 `account_of`), by the process's HARNESS word (gen3
/// `_row` passes its `provider` kind, procs.py:902, never the folded token provider, so a proxy seat on Claude Code still
/// names its home's login): a Codex home is its directory's name, a Claude home is whoever its `.claude.json` says
/// (`oauthAccount.emailAddress`), else `unidentified#<dir>`, and a vendor names none. gen3 follows a symlinked config
/// here (its "older way", procs.py:199-205) so this reads through one; a document that will not read names the directory,
/// never a blank.
pub(crate) fn account_of(kind: &str, home: Option<&str>) -> Option<String> {
    let home = home.filter(|h| !h.is_empty())?;
    if kind == "codex" {
        return std::path::Path::new(home).file_name().map(|n| n.to_string_lossy().into_owned());
    }
    if kind != "anthropic" {
        return None;
    }
    let path = std::path::Path::new(home).join(".claude.json");
    let email = match fleetd_infra::fs::shared_target(&path) {
        Ok(target) => {
            let stat = account_stat(&target);
            if let Some((ref key, true)) = stat {
                if let Ok(guard) = ACCOUNT_CACHE.get_or_init(Default::default).lock() {
                    if let Some((held, cached)) = guard.get(&target) {
                        if held == key {
                            let hit = cached.clone();
                            drop(guard);
                            return Some(hit.unwrap_or_else(|| {
                                let dir = std::path::Path::new(home).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                format!("unidentified#{dir}")
                            }));
                        }
                    }
                }
            }
            let read_res = fleetd_infra::fs::read_no_follow(&target, CLAUDE_JSON_MAX_BYTES, false);
            let parsed = match read_res {
                Ok((bytes, _)) => {
                    let email = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|doc| doc.get("oauthAccount").cloned())
                        .and_then(|oa| oa.get("emailAddress").and_then(Value::as_str).map(str::to_owned))
                        .filter(|e| !e.is_empty());
                    if let Some((key, true)) = stat {
                        if let Ok(mut guard) = ACCOUNT_CACHE.get_or_init(Default::default).lock() {
                            if guard.len() >= ACCOUNT_CACHE_CAP && !guard.contains_key(&target) {
                                guard.clear();
                            }
                            guard.insert(target, (key, email.clone()));
                        }
                    }
                    email
                }
                Err(_) => None,
            };
            parsed
        }
        Err(_) => None,
    };
    Some(email.unwrap_or_else(|| {
        let dir = std::path::Path::new(home)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("unidentified#{dir}")
    }))
}

/// One row as the [`ROW_FIELDS`] JSON projection, over the folded `provider` and `account`. Every value is real. The
/// field list is the one const: the loop emits exactly `ROW_FIELDS`, so a field added there (or to `row_field`) is the
/// only place it lives. (serde_json's `Map` is a `BTreeMap` without `preserve_order`, so the JSON keys sort; the const
/// still fixes the set, as gen3 verbs.py:31's `ROW_FIELDS` does.)
pub(crate) fn row_view(row: &Row, provider: &str, account: Option<&str>, candidates: &[String]) -> Value {
    let mut out = Map::new();
    for field in ROW_FIELDS {
        out.insert(field.to_owned(), row_field(row, provider, account, candidates, field));
    }
    Value::Object(out)
}

/// One [`ROW_FIELDS`] member of a row (gen3 verbs.py `_row`, procs.py:887-897): the walk's own fields, the folded
/// `provider`, and the `account` cell this module read.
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

/// The scan status every answer carries (procs.py:548-552): complete, whether the listing failed, and the pids left
/// unclassified. `complete` is [`Census::complete`], the one predicate a "whole" seat set may trust.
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

/// The note a scan that did not complete earns (verbs.py:1189-1192): a floor, never the fleet.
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

/// The `known with no process seen on this host` line, or none when every registered seat is seen (verbs.py:1183-1187).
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
        // gen3 `json_answer`: `json.dumps(indent=2, sort_keys=True)` (verbs.py:125-126).
        let mut answer = json_answer(&json!({"rows": rows, "scan": scan(census)}));
        answer.notes = notes;
        return answer;
    }
    // Fold each row once, so the text and JSON answers never disagree about a value. A home's login is read once per
    // answer however many rows share the home (gen3 parsed it once per version of the file, procs.py:192-194).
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
        // gen3 `json.dumps(..., indent=2)` (verbs.py:1194-1195), one answer line per printed line.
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

/// A Claude row's session candidates, its project folder's newest transcripts (procs.py:887-890), read when the row has
/// a home and a cwd; none for Codex or a vendor row, as gen3's `_row` leaves them.
fn candidates(row: &Row) -> Vec<String> {
    match (&row.kind, &row.home, &row.cwd) {
        (Kind::Anthropic, Some(home), Some(cwd)) => claude_sessions(home, cwd),
        _ => Vec::new(),
    }
}

/// The session cell: the row's own session, else the first two candidates with a `?`, else `-` (verbs.py:1200).
fn session_cell(row: &Row, candidates: &[String]) -> String {
    match &row.session {
        Some(session) if !session.is_empty() => session.clone(),
        _ if !candidates.is_empty() => format!("{}?", candidates.iter().take(2).cloned().collect::<Vec<_>>().join(", ")),
        _ => "-".to_owned(),
    }
}

/// The `[child]`/`[SHARED]`/`[ENVIRON-UNREADABLE]` marks a text row carries (verbs.py:1203).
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

/// Cut a cell to `max` chars, char-boundary safe (gen3's `[:28]` etc.).
fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// One [`NODE_FIELDS`] member of a row, for the metadata projection (procs.py:547-553, whose row is the walk's own JSON).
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

const SEAT_USAGE: &str = "usage: fleet seat who <seat> [--json]";

/// The caller-environment names `fleet seat who` asks the front for: the two `procs.resolve_home("anthropic", env)`
/// reads the caller's own config home from (`census::resolve_home`), and no other (gen3 ops.py `peer_facts`).
pub(crate) const SEAT_WHO_ENV: [&str; 2] = ["CLAUDE_CONFIG_DIR", "HOME"];

/// `fleet seat who <seat> [--json]` (gen3 verbs.py:934-941): the native target line, or its document; exit 0 only for a
/// same-home target, the one a native DM reaches.
pub(crate) fn seat_serve(duty: &crate::duty::SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let json_mode = rest.iter().any(|w| w == "--json");
    let words: Vec<&String> = rest.iter().filter(|w| *w != "--json").collect();
    let [seat] = words[..] else { return CliAnswer::refuse(2, SEAT_USAGE.to_owned()) };
    if seat.starts_with('-') {
        return CliAnswer::refuse(2, SEAT_USAGE.to_owned());
    }
    let env: std::collections::BTreeMap<String, String> = call.request.get("env").and_then(Value::as_object)
        .map(|env| env.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect())
        .unwrap_or_default();
    let sender = crate::census::resolve_home("anthropic", &env).0;
    let doc = native_target(duty, seat, sender.as_deref());
    let rc = i32::from(doc["state"] != "same-home");
    CliAnswer::out(rc, vec![if json_mode { Value::Object(doc).to_string() } else { target_line(&doc) }])
}

/// gen3 verbs.py:943-976 `_native_target`: the seat's pane and first live process, and the session record that process
/// filed. One divergence, named: a census that did not complete never says `not-live` (no process is unproven), it says
/// UNKNOWN, as gen3's own status rows do (verbs.py `_status_rows`).
fn native_target(duty: &crate::duty::SeatsDuty, seat: &str, sender: Option<&str>) -> Map<String, Value> {
    let record = duty.register().get_map(seat).ok().flatten();
    let census = duty.walk_census_cached();
    let (pane, pane_error) = duty.pane_of(seat, record.as_ref(), &census);
    let pane_live = pane.as_ref().is_some_and(|p| p.alive || p.orphaned);
    let pane_handle = pane.as_ref().map(|p| p.handle.clone()).filter(|h| !h.is_empty());
    let handle = pane_handle.clone().map(Value::String).or_else(|| record.as_ref().and_then(|r| r.get("handle").cloned()));
    let rows: Vec<&Row> = census.by_seat.get(seat).map(|pids| pids.iter().filter_map(|pid| census.rows.iter().find(|r| r.pid == *pid)).collect()).unwrap_or_default();
    let alive = if pane_live || !rows.is_empty() { json!(true) } else if pane_error.is_some() || !census.complete() { Value::Null } else { json!(false) };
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

/// gen3 verbs.py:4931-4939 `_target_line`. A value is printed as Python's `%s` prints it.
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
        // A family the map does not name is its own word (tokensource.py:42).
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
        assert!(acct.as_deref().is_some_and(|s| s.starts_with("unidentified#")));
        let link_home = dir.join("link-home");
        std::fs::create_dir_all(&link_home).unwrap();
        let real_json = dir.join("real.json");
        std::fs::write(&real_json, json!({"oauthAccount": {"emailAddress": "alice@example.com"}}).to_string()).unwrap();
        std::os::unix::fs::symlink(&real_json, link_home.join(".claude.json")).unwrap();
        assert_eq!(account_of("anthropic", Some(&link_home.to_string_lossy())), Some("alice@example.com".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
