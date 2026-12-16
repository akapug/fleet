//! Gen3 `fleetd/seats/proxyconfig.py` (`815accfa92b0`) and its Rust twins (`seat_recipe.rs`,
//! `cli_seat_add.rs`): render a `claude-proxy` seat's `<seat_dir>/config.yaml` from the fleet
//! settings catalog (`SettingsEngine` over `SHIPPED_FLEET_JSON`), the seat record, its bearer
//! `token` file, and any carried keys in the existing `config.yaml`.

use crate::settings::catalog;
use crate::settings_catalog::SettingsCatalog;
use crate::settings_ops::SettingsEngine;
use fleetd_infra::fs::{read_regular, replace_atomic, HeldDirectory, ReplaceError, ReplaceOptions};
use serde_json::{Map, Value};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

const HEAD_KEYS: &[&str] = &[
    "host", "port", "api-keys", "debug", "usage-statistics-enabled",
    "redis-usage-queue-retention-seconds", "remote-management", "nonstream-keepalive-interval",
    "transient-error-cooldown-seconds", "streaming",
];
const RETRY_KEYS: &[&str] = &[
    "request-retry", "max-retry-interval", "disable-cooling", "per-minute-rate-limit-max-absorbs",
];
const OAUTH_KEYS: &[&str] = &["auth-dir", "oauth-model-alias", "claude-code"];
/// The top-level blocks that each name an upstream (gen3 `CREDENTIAL_BLOCKS` plus the OAuth channel map); a
/// rendered config holds at least one or is refused.
const UPSTREAM_KEYS: &[&str] = &[
    "openai-compatibility", "claude-api-key", "codex-api-key", "gemini-api-key", "vertex-api-key", "oauth-model-alias",
];
/// Gen3 `ANTHROPIC_SURFACE` (`fleetd/seats/proxyconfig.py`): a provider card declaring this surface is an
/// Anthropic-messages upstream (`claude-api-key`), never an `openai-compatibility` one.
const ANTHROPIC_SURFACE: &str = "anthropic-messages";

type YamlMap = Vec<(String, YamlVal)>;

#[derive(Clone, Debug, PartialEq)]
enum YamlVal {
    Null,
    Bool(bool),
    Int(i64),
    Float(String),
    Str(String),
    Seq(Vec<YamlVal>),
    Map(YamlMap),
}

impl YamlVal {
    fn get(&self, key: &str) -> Option<&YamlVal> {
        match self {
            YamlVal::Map(entries) => map_get(entries, key),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            YamlVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            YamlVal::Int(n) => Some(*n),
            _ => None,
        }
    }
}

fn kv(key: &str, val: YamlVal) -> (String, YamlVal) {
    (key.to_owned(), val)
}

fn map_get<'a>(entries: &'a [(String, YamlVal)], key: &str) -> Option<&'a YamlVal> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn map_set(map: &mut YamlMap, key: &str, val: YamlVal) {
    if let Some((_, slot)) = map.iter_mut().find(|(k, _)| k == key) {
        *slot = val;
    } else {
        map.push(kv(key, val));
    }
}

fn set_nested(out: &mut YamlMap, section: &str, key: &str, val: YamlVal) {
    let mut block = match map_get(out, section) {
        Some(YamlVal::Map(m)) => m.clone(),
        _ => Vec::new(),
    };
    map_set(&mut block, key, val);
    map_set(out, section, YamlVal::Map(block));
}

/// Ensure `<seat_dir>/config.yaml` is rendered from `record` and the layered fleet settings at
/// `global_dir`, writing atomically (mode 0600) when absent or changed.
pub fn ensure(record: &Map<String, Value>, global_dir: &Path) -> Result<PathBuf, String> {
    render_into(record, global_dir)
}

const IDENTITY_CONFIG_MAX_BYTES: u64 = 256 * 1024;

/// Gen3 `_config_upstream`: the unique upstream of a trusted seat record's own proxy, never a
/// Claude-facing alias. This reads only a bounded regular `config.yaml` beneath the held directory;
/// callers choose the trusted record and decide when to use this pair over other evidence.
pub fn owned_upstream_identity(record: &Value) -> Option<(String, String)> {
    if record.get("harness")?.as_str()? != "claude-proxy"
        || fleetd_infra::json::truthy_opt(record.get("proxy_dir"))
    {
        return None;
    }
    let path = Path::new(record.get("directory")?.as_str()?);
    path.file_name()?; // An own directory is not the filesystem root.
    let dir = HeldDirectory::open(path).ok()?; // Requires absolute, with no symlink in any component.
    let file = dir.open_read(OsStr::new("config.yaml")).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > IDENTITY_CONFIG_MAX_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(IDENTITY_CONFIG_MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > IDENTITY_CONFIG_MAX_BYTES {
        return None;
    }
    let config = parse_yaml_with(&text, true).ok()?;
    upstream_identity(&config, record.get("provider").and_then(Value::as_str))
}

/// Gen3 `_upstream_pairs`: the OpenAI entry or OAuth channel names its provider; a Claude API
/// entry names only its models and needs a provider from the record. No other fields are consulted.
fn upstream_identity(config: &YamlMap, recorded_provider: Option<&str>) -> Option<(String, String)> {
    let mut pair = None;
    let mut add = |provider: Option<&str>, rows: Option<&YamlVal>| {
        let rows = identity_rows(rows)?;
        for row in rows {
            if !matches!(row, YamlVal::Map(_)) {
                return None; // An unsupported row could hide another upstream.
            }
            let Some(provider) = provider.filter(|p| fleetd_infra::seat_name::valid_name(p)) else { continue };
            let Some(model) = row.get("name").and_then(YamlVal::as_str).filter(|m| upstream_model_shape(m)) else { continue };
            match &pair {
                None => pair = Some((provider.to_owned(), model.to_owned())),
                Some((p, m)) if p == provider && m == model => {},
                Some(_) => return None,
            }
        }
        Some(())
    };
    for (key, openai) in [("openai-compatibility", true), ("claude-api-key", false)] {
        for entry in identity_rows(map_get(config, key))? {
            if !matches!(entry, YamlVal::Map(_)) {
                return None;
            }
            let provider = if openai { entry.get("name").and_then(YamlVal::as_str) } else { recorded_provider };
            add(provider, entry.get("models"))?;
        }
    }
    match map_get(config, "oauth-model-alias") {
        Some(YamlVal::Map(channels)) => {
            for (channel, rows) in channels {
                add(Some(channel), Some(rows))?;
            }
        }
        None | Some(YamlVal::Null) => {},
        Some(_) => return None,
    }
    pair
}

fn identity_rows(value: Option<&YamlVal>) -> Option<&[YamlVal]> {
    match value {
        Some(YamlVal::Seq(rows)) => Some(rows),
        None | Some(YamlVal::Null) => Some(&[]),
        Some(_) => None,
    }
}

/// The Gen3 `patterns.MODEL` grammar, also used by commit provenance.
fn upstream_model_shape(model: &str) -> bool {
    let core = model.strip_suffix("[1m]").unwrap_or(model);
    core.len() <= 100
        && core.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && core.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-'))
}

/// One `fleet secrets render-proxy` request: the seat folder (already judged: `<global>/seats/<seat>`, private, holding
/// its bearer `token`), the provider card name, the one model every alias routes to, the port, and the outbound key.
pub struct ProxySpec<'a> {
    pub dir: &'a Path,
    pub provider: &'a str,
    pub model: &'a str,
    pub port: i64,
    pub key: &'a str,
}

/// What a render-proxy came to. The rename of the temp file over `config.yaml` is the only commit point: before it nothing
/// is written (`Err` from [`render_proxy_held`]); after it the file IS written, and a failed directory sync after the rename is
/// said beside "written", never as "not written".
#[derive(Debug, PartialEq, Eq)]
pub enum Published {
    /// The rendered bytes equal the file's: nothing was written.
    Unchanged,
    /// The file was replaced; `Err` names a directory sync that failed after the rename.
    Written(Result<(), String>),
}

/// Publish only `config.yaml`, composing it in memory before the shared atomic replacement.
/// The caller validates `dir` and keeps any coordination lock held. `spec.dir` supplies the logical
/// seat name only; all seat-local reads and publication use the same held `dir`. An `Err` means the
/// replacement did not happen; a post-rename sync failure is `Published::Written(Err(_))`.
pub fn render_proxy_held(
    spec: &ProxySpec<'_>,
    global_dir: &Path,
    dir: &HeldDirectory,
) -> Result<Published, String> {
    let key = spec.key.trim();
    if key.is_empty() || key.contains(char::is_whitespace) || key.contains(['"', '\\']) {
        return Err("the outbound key is empty or holds whitespace, a quote or a backslash".to_owned());
    }
    let seat = spec.dir.file_name().and_then(|n| n.to_str()).ok_or("the seat folder has no name")?;
    let record: Map<String, Value> = [
        ("seat", Value::from(seat)),
        ("family", Value::from(seat)),
        ("harness", Value::from("claude-proxy")),
        ("provider", Value::from(spec.provider)),
        ("model", Value::from(spec.model)),
        ("upstream_model", Value::from(spec.model)),
        ("proxy_port", Value::from(spec.port)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    let token = read_held_regular(dir, "token")
        .map_err(|e| format!("the seat folder's bearer token did not read ({})", e.kind()))
        .and_then(read_token)?;
    let existing = config_text(read_held_regular(dir, "config.yaml"))?;
    let dumped = compose(&record, global_dir, &token, existing.as_deref(), Some(key), || {
        read_held_regular(dir, "spawn.json")
    })?;
    if existing.as_deref() == Some(dumped.as_str()) {
        return Ok(Published::Unchanged);
    }
    publish_config_with(&dumped, |name, data, options| dir.replace_atomic(name, data, options))
}

/// Keep the fault seam at the shared publisher's typed boundary, not at a path-based rename.
fn publish_config_with(
    dumped: &str,
    replace: impl FnOnce(&OsStr, &[u8], ReplaceOptions) -> Result<(), ReplaceError>,
) -> Result<Published, String> {
    match replace(OsStr::new("config.yaml"), dumped.as_bytes(), ReplaceOptions { mode: 0o600 }) {
        Ok(()) => Ok(Published::Written(Ok(()))),
        Err(ReplaceError::NotPublished(e)) => Err(format!("config.yaml was not published ({})", e.kind())),
        Err(ReplaceError::PublishedButNotSynced(e)) => Ok(Published::Written(Err(e.kind().to_string()))),
    }
}

fn read_held_regular(dir: &HeldDirectory, name: &str) -> io::Result<Vec<u8>> {
    let mut file = dir.open_read(OsStr::new(name))?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_token(bytes: Vec<u8>) -> Result<String, String> {
    let token = String::from_utf8(bytes).map_err(|_| "bearer token is not UTF-8".to_owned())?.trim().to_owned();
    if token.is_empty() {
        return Err("bearer token file is empty".to_owned());
    }
    Ok(token)
}

fn config_text(read: io::Result<Vec<u8>>) -> Result<Option<String>, String> {
    match read {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|e| {
            format!("config.yaml is not UTF-8 at byte offset {}", e.utf8_error().valid_up_to())
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("config.yaml did not read ({})", e.kind())),
    }
}

/// Compose in memory; `seed`, when given, becomes the provider's sole outbound key.
fn compose(
    record: &Map<String, Value>,
    global_dir: &Path,
    token: &str,
    existing: Option<&str>,
    seed: Option<&str>,
    read_spawn: impl FnOnce() -> io::Result<Vec<u8>>,
) -> Result<String, String> {
    let mut existing = existing.map_or_else(|| Ok(Vec::new()), parse_yaml)?;

    let mut cat = SettingsCatalog::new();
    cat.load_json_str("shipped_fleet.json", catalog::SHIPPED_FLEET_JSON)
        .map_err(|e| format!("shipped fleet catalog did not load: {e}"))?;
    let engine = SettingsEngine::new(global_dir, cat);
    let settings = Settings(&engine, crate::time::now());

    if let Some(key) = seed {
        seed_openai_key(record, global_dir, &settings, &mut existing, key)?;
    }
    let named = families(record, read_spawn);
    let out = render(record, global_dir, token, &existing, &settings, &named)?;
    // Gen3 `render`'s KIND_CARRIED refusal, at the one write door: a proxy config naming no upstream serves
    // nothing but "unknown provider" refusals, so it is never written.
    let has_rows = |value: &YamlVal| {
        matches!(value, YamlVal::Seq(rows) if rows.iter().any(|row| matches!(row, YamlVal::Map(fields) if !fields.is_empty())))
    };
    let has_upstream = UPSTREAM_KEYS.iter().any(|key| match map_get(&out, key) {
        Some(YamlVal::Map(channels)) if *key == "oauth-model-alias" => {
            channels.iter().any(|(channel, rows)| !channel.trim().is_empty() && has_rows(rows))
        }
        Some(value) if *key != "oauth-model-alias" => has_rows(value),
        _ => false,
    });
    if !has_upstream {
        return Err(format!(
            "{}: the rendered proxy config names no upstream ({}): its family has no OAuth channel, its provider \
             card names no base url, and the existing config.yaml carries none; it is left as it is",
            record.get("seat").and_then(Value::as_str).unwrap_or("?"),
            UPSTREAM_KEYS.join(", ")
        ));
    }
    Ok(dump_yaml(&out))
}

/// `ensure`'s half: the seat's bearer read from its folder, then the render written when it changed.
fn render_into(record: &Map<String, Value>, global_dir: &Path) -> Result<PathBuf, String> {
    let dir = record
        .get("directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Path::new)
        .ok_or_else(|| "seat record has no directory".to_owned())?;
    let token_bytes = read_regular(&dir.join("token"))
        .map_err(|e| format!("bearer token did not read: {e}"))?;
    let token = read_token(token_bytes)?;
    let path = dir.join("config.yaml");
    let existing = config_text(read_regular(&path))?;
    let dumped = compose(record, global_dir, &token, existing.as_deref(), None, || {
        read_regular(&dir.join("spawn.json"))
    })?;
    if existing.as_deref() != Some(dumped.as_str()) {
        replace_atomic(&path, dumped.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("config.yaml write failed: {e}"))?;
    }
    Ok(path)
}

/// The proxy kind the render takes (gen3 `_kind`): an OAuth family, a carried `claude-api-key` block, or an
/// openai-compatibility provider card (a base url and no Anthropic surface). The seed and the render read this one answer.
fn is_openai_kind(record: &Map<String, Value>, global_dir: &Path, existing: &[(String, YamlVal)], s: &Settings<'_>) -> Result<bool, String> {
    let family = record.get("family").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let oauth = oauth_match(&s.words("proxy.config_oauth")?, family);
    let provider = record.get("provider").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let card = provider_card(global_dir, provider);
    Ok(oauth.is_none()
        && !existing.iter().any(|(k, _)| k == "claude-api-key")
        && card.surface.as_deref() != Some(ANTHROPIC_SURFACE)
        && card.base.is_some())
}

/// render-proxy's seed: `key` becomes the one api-key of the provider's own openai-compatibility entry (one is made when
/// none is). Refused unless the record's provider card is the openai-compatibility kind, decided once ([`is_openai_kind`])
/// for the seed and the render alike.
fn seed_openai_key(
    record: &Map<String, Value>,
    global_dir: &Path,
    s: &Settings<'_>,
    existing: &mut YamlMap,
    key: &str,
) -> Result<(), String> {
    let provider = record.get("provider").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if provider.is_empty() {
        return Err("a rendered proxy names its --provider".to_owned());
    }
    if !is_openai_kind(record, global_dir, existing, s)? {
        return Err(format!(
            "provider {provider} is not an openai-compatibility card (providers/{provider}/config.json naming a base url \
             and no anthropic-messages surface, for a family with no OAuth channel); only that kind is rendered"
        ));
    }
    let mut rows: Vec<YamlVal> = match map_get(existing, "openai-compatibility") {
        Some(YamlVal::Seq(items)) => items.iter().filter(|i| matches!(i, YamlVal::Map(_))).cloned().collect(),
        _ => Vec::new(),
    };
    let mut keys = Some(YamlVal::Seq(vec![YamlVal::Map(vec![kv("api-key", YamlVal::Str(key.to_owned()))])]));
    // Keep the first own slot and all foreign rows in place. Later own rows must not
    // reach openai_entries, which otherwise collects their old keys into the new row.
    rows.retain_mut(|row| {
        if !entry_is_mine(row, provider) {
            return true;
        }
        if let (YamlVal::Map(entry), Some(keys)) = (row, keys.take()) {
            map_set(entry, "api-key-entries", keys);
            true
        } else {
            false
        }
    });
    if let Some(keys) = keys {
        rows.push(YamlVal::Map(vec![kv("name", YamlVal::Str(provider.to_owned())), kv("api-key-entries", keys)]));
    }
    map_set(existing, "openai-compatibility", YamlVal::Seq(rows));
    Ok(())
}

struct Settings<'a>(&'a SettingsEngine, f64);

impl Settings<'_> {
    fn raw(&self, key: &str) -> Result<Value, String> {
        self.0
            .get(key, None, self.1)
            .map(|r| r.value)
            .map_err(|e| format!("setting {key} did not read: {e:?}"))
    }

    fn bool(&self, key: &str) -> Result<bool, String> {
        self.raw(key)?.as_bool().ok_or_else(|| format!("setting {key} is not a bool"))
    }

    fn int(&self, key: &str) -> Result<i64, String> {
        self.raw(key)?.as_i64().ok_or_else(|| format!("setting {key} is not an int"))
    }

    fn str(&self, key: &str) -> Result<String, String> {
        self.raw(key)?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("setting {key} is not text"))
    }

    fn words(&self, key: &str) -> Result<Vec<String>, String> {
        let val = self.raw(key)?;
        val.as_array()
            .ok_or_else(|| format!("setting {key} is not words"))?
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("setting {key} has a non-string word"))
            })
            .collect()
    }
}

struct OAuthSpec {
    family: String,
    channel: String,
    model: String,
    compaction: Option<String>,
}

fn oauth_match(words: &[String], family: &str) -> Option<OAuthSpec> {
    if family.is_empty() {
        return None;
    }
    words.iter().find_map(|word| {
        let mut parts = word.splitn(4, ':');
        let (fam, channel, model) = (parts.next()?, parts.next()?, parts.next()?);
        (fam == family && !channel.is_empty() && !model.is_empty()).then(|| OAuthSpec {
            family: fam.to_owned(),
            channel: channel.to_owned(),
            model: model.to_owned(),
            compaction: parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        })
    })
}

/// The model an OAuth seat's alias rows route to: the seat's own switch, when `fleet seat model` recorded one
/// (`model_source` "launch": its `upstream_model`, else its `model`), else the family word's model. The record's switch is
/// what its start launches with (`--model`), so the rows the Claude-named requests take name the same model. Gen3 rendered
/// the family word alone (proxyconfig.py `render` over `_oauth`), so a switched seat relaunched on its own model while its
/// rows kept the family's: fleet-codex's ten rows named gpt-6.2-sol after it switched to gpt-6.3-astra (12-13, edited by
/// hand). Divergence `proxy-oauth-rows-follow-the-seats-switch`.
fn oauth_row_model<'a>(record: &'a Map<String, Value>, oa: &'a OAuthSpec) -> &'a str {
    let own = |key: &str| record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if own("model_source") != Some("launch") {
        return &oa.model;
    }
    own("upstream_model").or_else(|| own("model")).filter(|m| upstream_model_shape(m)).unwrap_or(&oa.model)
}

/// The names a per-family setting word may match, most specific first (gen3 `families`): the start's
/// `FLEET_MODEL_FAMILY` (the family the seat env overlay keys on), the record's `family`, and the old
/// record's (`spawn.json`) own `family`, deduplicated in order.
fn families(record: &Map<String, Value>, read_spawn: impl FnOnce() -> io::Result<Vec<u8>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |v: Option<&str>| {
        if let Some(s) = v.filter(|s| !s.trim().is_empty()) {
            let s = s.trim();
            if !out.iter().any(|e| e == s) {
                out.push(s.to_owned());
            }
        }
    };
    push(record
        .get("launch_env")
        .and_then(|e| e.get("FLEET_MODEL_FAMILY"))
        .and_then(Value::as_str));
    push(record.get("family").and_then(Value::as_str));
    if let Ok(bytes) = read_spawn() {
        if let Ok(old) = serde_json::from_slice::<Value>(&bytes) {
            push(old.get("family").and_then(Value::as_str));
        }
    }
    out
}

/// The three scalars of `providers/<name>/config.json` the openai-compatibility render reads (gen3 `_card`):
/// the base url (`base_url`, else the recorded `observed_proxy_base_url`), the `preferred_surface`, and the
/// per-conversation placement header (`cache.session_header`, else `session_header`). An absent, unreadable
/// or non-object card answers all-None; a name that could escape the providers dir answers all-None.
struct ProviderCard {
    base: Option<String>,
    surface: Option<String>,
    session_header: Option<String>,
}

fn provider_card(global_dir: &Path, name: &str) -> ProviderCard {
    let none = || ProviderCard { base: None, surface: None, session_header: None };
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return none();
    }
    let Ok(bytes) = read_regular(&global_dir.join("providers").join(name).join("config.json")) else {
        return none();
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return none();
    };
    let scalar = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    ProviderCard {
        base: scalar(doc.get("base_url")).or_else(|| scalar(doc.get("observed_proxy_base_url"))),
        surface: scalar(doc.get("preferred_surface")),
        session_header: scalar(doc.get("cache").and_then(|c| c.get("session_header")))
            .or_else(|| scalar(doc.get("session_header"))),
    }
}

/// `fnmatch.fnmatchcase(name, pattern)` — `*`, `?`, `[seq]`, `[!seq]` (case-sensitive) (gen3
/// `fleetd/seats/namedmodel.py`, carried by `fleetd-seats` `recipe::fnmatch_case` for `c8a7a4f038f5`).
fn fnmatch_case(name: &str, pattern: &str) -> bool {
    fn go(name: &[char], pat: &[char]) -> bool {
        if pat.is_empty() {
            return name.is_empty();
        }
        match pat[0] {
            '*' => {
                if go(name, &pat[1..]) {
                    return true;
                }
                !name.is_empty() && go(&name[1..], pat)
            }
            '?' => !name.is_empty() && go(&name[1..], &pat[1..]),
            '[' => {
                if name.is_empty() {
                    return false;
                }
                let (matched, consumed) = match_class(name[0], &pat[1..]);
                match consumed {
                    Some(rest) => matched && go(&name[1..], rest),
                    None => name[0] == '[' && go(&name[1..], &pat[1..]),
                }
            }
            other => !name.is_empty() && name[0] == other && go(&name[1..], &pat[1..]),
        }
    }
    let name: Vec<char> = name.chars().collect();
    let pat: Vec<char> = pattern.chars().collect();
    go(&name, &pat)
}

/// Match one char against a `[...]` class; returns (matched, remaining pattern after `]`), or (false, None)
/// when the class is unterminated (fnmatch treats a lone `[` literally).
fn match_class(c: char, pat: &[char]) -> (bool, Option<&[char]>) {
    let negate = matches!(pat.first(), Some('!') | Some('^'));
    let mut i = if negate { 1 } else { 0 };
    let mut matched = false;
    let mut first = true;
    while i < pat.len() {
        if pat[i] == ']' && !first {
            let ok = if negate { !matched } else { matched };
            return (ok, Some(&pat[i + 1..]));
        }
        first = false;
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            if pat[i] <= c && c <= pat[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if pat[i] == c {
                matched = true;
            }
            i += 1;
        }
    }
    (false, None)
}

/// Extra-model `(name, alias)` rows for `named` families whose glob matches via [`fnmatch_case`]
/// (gen3 `extra_model_rows`, hotfix `dd9472881eb2` + `c8a7a4f038f5`): one proxy serving several upstream
/// ids of ONE provider account. An id `taken` already routes (the seat's own model, upstream and
/// aliases) is not repeated, and an id named twice is one row.
fn extra_model_rows(words: &[String], named: &[String], taken: &[String]) -> Vec<(String, String)> {
    let mut seen: std::collections::BTreeSet<String> = taken.iter().cloned().collect();
    let mut rows = Vec::new();
    for word in words {
        let Some((glob, ids)) = word.split_once('=') else {
            continue;
        };
        let glob = glob.trim();
        if glob.is_empty() || !named.iter().any(|n| fnmatch_case(n, glob)) {
            continue;
        }
        for id in ids.split(',').map(str::trim) {
            if !id.is_empty() && seen.insert(id.to_owned()) {
                rows.push((id.to_owned(), id.to_owned()));
            }
        }
    }
    rows
}

fn model_row(name: &str, alias: &str) -> YamlVal {
    YamlVal::Map(vec![
        ("name".to_owned(), YamlVal::Str(name.to_owned())),
        ("alias".to_owned(), YamlVal::Str(alias.to_owned())),
    ])
}

/// Whether a carried `openai-compatibility` entry is this seat's own: its `name` is absent, null, or the
/// record's provider (gen3 `_openai_entries`: `entry.get("name") in (None, provider)`).
fn entry_is_mine(entry: &YamlVal, provider: &str) -> bool {
    let YamlVal::Map(m) = entry else {
        return false;
    };
    match m.iter().find(|(k, _)| k == "name").map(|(_, v)| v) {
        None | Some(YamlVal::Null) => true,
        Some(YamlVal::Str(s)) => s == provider,
        Some(_) => false,
    }
}

/// The `openai-compatibility` list for a provider card that names a base url and is not an
/// Anthropic-messages one (gen3 `_openai_entries`, hotfix `dd9472881eb2`): the card's base url and
/// session header, the record's `upstream_model`/`model`, the alias setting and `proxy.config_extra_models`
/// rows, and the keys the file carries. A carried entry under another name is kept as it stands, in its
/// place. The key is never invented: a render that finds none refuses naming the door a provider key uses.
fn openai_entries(
    record: &Map<String, Value>,
    provider: &str,
    card: &ProviderCard,
    existing: &[(String, YamlVal)],
    aliases: &[String],
    extra_words: &[String],
    named: &[String],
) -> Result<Vec<YamlVal>, String> {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("");
    let named_provider = if provider.is_empty() { "?" } else { provider };
    let upstream = record
        .get("upstream_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let model = record
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(upstream), Some(model)) = (upstream, model) else {
        return Err(format!(
            "{seat}: an openai-compatibility proxy needs upstream_model and model on its record"
        ));
    };
    let Some(base) = card.base.clone() else {
        return Err(format!(
            "{seat}: provider {named_provider} names no base url and no config.yaml carries one"
        ));
    };
    let carried: Vec<YamlVal> = match existing.iter().find(|(k, _)| k == "openai-compatibility") {
        Some((_, YamlVal::Seq(items))) => items
            .iter()
            .filter(|i| matches!(i, YamlVal::Map(_)))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let mut keys: Vec<String> = Vec::new();
    for entry in carried.iter().filter(|e| entry_is_mine(e, provider)) {
        if let Some(YamlVal::Seq(rows)) = entry.get("api-key-entries") {
            for row in rows {
                if let Some(key) = row
                    .get("api-key")
                    .and_then(YamlVal::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    keys.push(key.to_owned());
                }
            }
        }
    }
    if keys.is_empty() {
        return Err(format!(
            "{seat}: the outbound key for provider {named_provider} has no holder: no config.yaml of this seat carries \
             openai-compatibility.api-key-entries.api-key, and it is never invented. A provider key's door is \
             `fleet secrets render-proxy <seat dir> --provider P --model M --upstream-key-ref REF`, the key stored first by \
             `fleet secrets put REF --from-file PATH (--json-path A.B | --env-key NAME)` (never a key on argv)"
        ));
    }
    let mut models = vec![model_row(upstream, model)];
    for alias in aliases.iter().filter(|a| a.as_str() != model) {
        models.push(model_row(upstream, alias));
    }
    let mut taken = vec![model.to_owned(), upstream.to_owned()];
    taken.extend(aliases.iter().cloned());
    for (name, alias) in extra_model_rows(extra_words, named, &taken) {
        models.push(model_row(&name, &alias));
    }
    let mut entry = vec![
        ("name".to_owned(), YamlVal::Str(provider.to_owned())),
        ("base-url".to_owned(), YamlVal::Str(base)),
    ];
    if let Some(header) = &card.session_header {
        entry.push(("session-header".to_owned(), YamlVal::Str(header.clone())));
    }
    entry.push((
        "api-key-entries".to_owned(),
        YamlVal::Seq(
            keys.iter()
                .map(|k| {
                    YamlVal::Map(vec![("api-key".to_owned(), YamlVal::Str(k.clone()))])
                })
                .collect(),
        ),
    ));
    entry.push(("models".to_owned(), YamlVal::Seq(models)));
    let rendered = YamlVal::Map(entry);
    // The seat's own provider entry is rendered; a hand-set entry under another name is carried as it stands,
    // in its place (the first own-name slot takes the render, later own-name entries drop).
    let mut out: Vec<YamlVal> = Vec::new();
    let mut placed = false;
    for other in &carried {
        if entry_is_mine(other, provider) {
            if !placed {
                out.push(rendered.clone());
                placed = true;
            }
        } else {
            out.push(other.clone());
        }
    }
    if !placed {
        let mut all = vec![rendered];
        all.extend(carried);
        Ok(all)
    } else {
        Ok(out)
    }
}

fn render(
    record: &Map<String, Value>,
    global_dir: &Path,
    token: &str,
    existing: &[(String, YamlVal)],
    s: &Settings<'_>,
    named: &[String],
) -> Result<YamlMap, String> {
    let family = record.get("family").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let port = record
        .get("proxy_port")
        .and_then(Value::as_i64)
        .or_else(|| map_get(existing, "port").and_then(YamlVal::as_i64))
        .ok_or_else(|| "proxy_port missing from record and existing config.yaml".to_owned())?;

    let oauth_words = s.words("proxy.config_oauth")?;
    let oauth = oauth_match(&oauth_words, family);

    // Gen3 `_kind`'s openai-compatibility arm (hotfix `dd9472881eb2`): not an OAuth family, no carried
    // `claude-api-key` block (that kind keeps its carry until its own port lands), a provider card that
    // names a base url and no Anthropic surface. `claude-api-key` itself is still carried, never rendered.
    let provider = record
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let card = provider_card(global_dir, provider);
    let is_openai = is_openai_kind(record, global_dir, existing, s)?;
    let aliases = if oauth.is_some() || is_openai {
        s.words("proxy.config_frontmatter_aliases")?
    } else {
        Vec::new()
    };

    let carried_secret = map_get(existing, "remote-management")
        .and_then(|v| v.get("secret-key"))
        .and_then(YamlVal::as_str)
        .unwrap_or("")
        .to_owned();

    let mut out = vec![
        kv("host", YamlVal::Str(s.str("proxy.config_host")?)),
        kv("port", YamlVal::Int(port)),
    ];
    if let Some(ref oa) = oauth {
        let auth_dir = global_dir.join("seats").join(&oa.family).join("auth");
        out.push(kv("auth-dir", YamlVal::Str(auth_dir.display().to_string())));
    }
    out.extend([
        kv("api-keys", YamlVal::Seq(vec![YamlVal::Str(token.to_owned())])),
        kv("debug", YamlVal::Bool(s.bool("proxy.config_debug")?)),
        kv("usage-statistics-enabled", YamlVal::Bool(s.bool("proxy.config_usage_statistics")?)),
        kv("redis-usage-queue-retention-seconds", YamlVal::Int(s.int("proxy.config_usage_retention_s")?)),
        kv("remote-management", YamlVal::Map(vec![
            // Gen3 `openai_surface`: an openai-compatibility seat's management door is local-only.
            kv("allow-remote", YamlVal::Bool(s.bool("proxy.config_remote_allow")? && !is_openai)),
            kv("secret-key", YamlVal::Str(carried_secret)),
            kv("disable-control-panel", YamlVal::Bool(s.bool("proxy.config_control_panel_disabled")?)),
        ])),
        kv("nonstream-keepalive-interval", YamlVal::Int(s.int("proxy.config_nonstream_keepalive_s")?)),
        kv("transient-error-cooldown-seconds", YamlVal::Int(s.int("proxy.config_transient_cooldown_s")?)),
        kv("streaming", YamlVal::Map(vec![
            kv("keepalive-seconds", YamlVal::Int(s.int("proxy.config_stream_keepalive_s")?)),
            kv("bootstrap-retries", YamlVal::Int(s.int("proxy.config_stream_bootstrap_retries")?)),
        ])),
    ]);

    if let Some(ref oa) = oauth {
        let routed = oauth_row_model(record, oa);
        let rows: Vec<YamlVal> = aliases
            .iter()
            .map(|alias| {
                YamlVal::Map(vec![
                    kv("name", YamlVal::Str(routed.to_owned())),
                    kv("alias", YamlVal::Str(alias.clone())),
                    kv("fork", YamlVal::Bool(true)),
                ])
            })
            .collect();
        out.push(kv("oauth-model-alias", YamlVal::Map(vec![(oa.channel.clone(), YamlVal::Seq(rows))])));
        if let Some(ref comp) = oa.compaction {
            out.push(kv(
                "claude-code",
                YamlVal::Map(vec![kv("compaction", YamlVal::Map(vec![kv("model", YamlVal::Str(comp.clone()))]))]),
            ));
        }
    }

    if is_openai {
        let extra = s.words("proxy.config_extra_models")?;
        let entries = openai_entries(record, provider, &card, existing, &aliases, &extra, named)?;
        map_set(&mut out, "openai-compatibility", YamlVal::Seq(entries));
    }

    // Carry every unowned top-level key from the existing file.
    for (k, v) in existing {
        let owned = HEAD_KEYS.contains(&k.as_str())
            || RETRY_KEYS.contains(&k.as_str())
            || (oauth.is_some() && OAUTH_KEYS.contains(&k.as_str()));
        if !owned && map_get(&out, k).is_none() {
            out.push((k.clone(), v.clone()));
        }
    }

    pool_routing(&mut out, s, named)?;

    let has_alias = |out: &[(String, YamlVal)], name: &str| {
        map_get(out, "oauth-model-alias").and_then(|v| v.get(name)).is_some()
    };
    // Devin upstream: `devin.stream-idle-timeout`.
    if has_alias(&out, "devin") {
        let idle = s.int("proxy.devin_stream_idle_timeout_s")?;
        let val = if idle > 0 { format!("{idle}s") } else { "0".to_owned() };
        set_nested(&mut out, "devin", "stream-idle-timeout", YamlVal::Str(val));
    }
    // Gen3 815accfa92b0 (`fleetd/seats/proxyconfig.py` `_codex_upstream`): a codex upstream
    // (`oauth-model-alias` naming `codex` OR a carried `codex-api-key` block) renders
    // `codex.stream-bootstrap-buffering` from `proxy.config_codex_stream_bootstrap_buffering`,
    // keeping every other carried key of its `codex` block. Non-codex seats get no `codex` block.
    if has_alias(&out, "codex") || map_get(&out, "codex-api-key").is_some() {
        let buffering = s.bool("proxy.config_codex_stream_bootstrap_buffering")?;
        set_nested(&mut out, "codex", "stream-bootstrap-buffering", YamlVal::Bool(buffering));
    }

    // gen3 `render` (proxyconfig.py:659-666): the retry knobs render only for a family
    // `proxy.retry_families` names. They are owned keys, so another family's config carries none of
    // them, a value its old file held included; `none` is the words settings' empty sentinel.
    let retry_families: Vec<String> = s
        .words("proxy.retry_families")?
        .into_iter()
        .filter(|w| w != "none")
        .collect();
    if named.iter().any(|family| retry_families.iter().any(|word| word == family)) {
        for (key, val) in [
            ("request-retry", YamlVal::Int(s.int("proxy.request_retry")?)),
            ("max-retry-interval", YamlVal::Int(s.int("proxy.max_retry_interval_s")?)),
            ("disable-cooling", YamlVal::Bool(s.bool("proxy.disable_cooling")?)),
            ("per-minute-rate-limit-max-absorbs", YamlVal::Int(s.int("proxy.per_minute_max_absorbs")?)),
        ] {
            map_set(&mut out, key, val);
        }
    }

    Ok(out)
}

/// The `routing` keys this renderer owns for a pooled family (gen3 `_session_affinity`, fleetd/seats/proxyconfig.py:671,
/// a5affa86ba and 9549a44fbf, plus the 12-12 pool keys). A family `proxy.session_affinity_families` names renders:
/// - `session-affinity: true`: each conversation stays on one credential and its prompt cache;
/// - `session-affinity-rebind-on` from `proxy.session_affinity_rebind_on`;
/// - `session-affinity-subagents` from `proxy.session_affinity_subagents`: false, so a seat's subagents are not all
///   bound to the main session's credential (12-12: every subagent of fleet-codex inherited one account);
/// - `strategy` from `proxy.routing_strategy`, and `plan-weights` from `proxy.routing_plan_weights` and `weighting`
///   from `proxy.routing_weighting` when that strategy is `quota-weighted` (a proxy that does not know it reads
///   round-robin and ignores the weights).
///
/// Any other family has the affinity keys, `plan-weights` and `weighting` taken out of a carried `routing`, and its `strategy` too
/// when it is the renderer's `quota-weighted`, so emptying the family list rolls all of it back at the next render.
/// Every other `routing` key (a hand-set strategy or ttl) is kept as it stands; a block left empty is dropped.
fn pool_routing(out: &mut YamlMap, s: &Settings<'_>, named: &[String]) -> Result<(), String> {
    const AFFINITY: &str = "session-affinity";
    const REBIND: &str = "session-affinity-rebind-on";
    const SUBAGENTS: &str = "session-affinity-subagents";
    const STRATEGY: &str = "strategy";
    const PLAN_WEIGHTS: &str = "plan-weights";
    const WEIGHTING: &str = "weighting";
    const QUOTA_WEIGHTED: &str = "quota-weighted";
    let mut block = match map_get(out, "routing") {
        None => Vec::new(),
        Some(YamlVal::Map(entries)) => entries.clone(),
        Some(_) => return Err("routing: the existing block is not a mapping".to_owned()),
    };
    let families = s.words("proxy.session_affinity_families")?;
    let drop_key = |block: &mut YamlMap, key: &str| block.retain(|(k, _)| k != key);
    if named.iter().any(|family| families.contains(family)) {
        map_set(&mut block, AFFINITY, YamlVal::Bool(true));
        map_set(&mut block, REBIND, YamlVal::Str(s.str("proxy.session_affinity_rebind_on")?));
        map_set(&mut block, SUBAGENTS, YamlVal::Bool(s.bool("proxy.session_affinity_subagents")?));
        let strategy = s.str("proxy.routing_strategy")?;
        map_set(&mut block, STRATEGY, YamlVal::Str(strategy.clone()));
        if strategy == QUOTA_WEIGHTED {
            let mut weights = Vec::new();
            for word in s.words("proxy.routing_plan_weights")? {
                let parsed = word
                    .split_once('=')
                    .map(|(plan, weight)| (plan.trim().to_ascii_lowercase(), weight.trim().parse::<i64>()))
                    .filter(|(plan, _)| !plan.is_empty());
                match parsed {
                    Some((plan, Ok(weight))) => weights.push(kv(&plan, YamlVal::Int(weight))),
                    _ => return Err(format!("setting proxy.routing_plan_weights: {word:?} is not <plan>=<integer weight>")),
                }
            }
            map_set(&mut block, PLAN_WEIGHTS, YamlVal::Map(weights));
            map_set(&mut block, WEIGHTING, YamlVal::Str(s.str("proxy.routing_weighting")?));
        } else {
            drop_key(&mut block, PLAN_WEIGHTS);
            drop_key(&mut block, WEIGHTING);
        }
    } else {
        for key in [AFFINITY, REBIND, SUBAGENTS, PLAN_WEIGHTS, WEIGHTING] {
            drop_key(&mut block, key);
        }
        if map_get(&block, STRATEGY).and_then(YamlVal::as_str) == Some(QUOTA_WEIGHTED) {
            drop_key(&mut block, STRATEGY);
        }
    }
    if block.is_empty() {
        out.retain(|(k, _)| k != "routing");
    } else {
        map_set(out, "routing", YamlVal::Map(block));
    }
    Ok(())
}

// ---- Block-YAML parser and dumper (subset used by CLIProxyAPI config.yaml) ----

struct YamlLine<'a> {
    number: usize,
    indent: usize,
    text: &'a str,
}

fn parse_yaml(text: &str) -> Result<YamlMap, String> {
    parse_yaml_with(text, false)
}

// One reader for the renderer and provenance. Both admit a block sequence at its key's indent (PyYAML's
// `safe_dump` style, which gen3 writers left on disk) and both refuse a root mapping that stops before the
// last line: a partial read once rendered a seat's config.yaml from its first three keys and dropped its
// upstream (12-10 22:07Z, two opencode-go seats). Strict mode adds only provenance's
// syntax, comment and bound checks.
fn parse_yaml_with(text: &str, strict: bool) -> Result<YamlMap, String> {
    let mut lines = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = if strict { strip_yaml_comment(raw) } else { raw };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if strict && (indent > 64 || lines.len() >= 4096 || line[indent..].starts_with('\t')) {
            return Err("config.yaml is outside the supported indentation or line bounds".to_owned());
        }
        lines.push(YamlLine { number: index + 1, indent, text: &line[indent..] });
    }
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let mut pos = 0;
    match parse_map(&lines, &mut pos, lines[0].indent, strict)? {
        YamlVal::Map(m) if pos == lines.len() => Ok(m),
        _ => Err("config.yaml root must be a complete mapping".to_owned()),
    }
}

fn strip_yaml_comment(line: &str) -> &str {
    let (mut quote, mut escaped, mut whitespace) = (None, false, true);
    for (at, b) in line.bytes().enumerate() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(b'"') if b == b'\\' => escaped = true,
            Some(q) if q == b => quote = None,
            Some(_) => {},
            None if matches!(b, b'\'' | b'"') => quote = Some(b),
            None if b == b'#' && whitespace => return &line[..at],
            None => {},
        }
        whitespace = b.is_ascii_whitespace();
    }
    line
}

fn split_kv(line: &str) -> Option<(String, &str)> {
    let (raw_key, rest) = if let Some(after_q) = line.strip_prefix('"') {
        let bytes = after_q.as_bytes();
        let (mut end, mut esc) = (0, false);
        while end < bytes.len() {
            if esc {
                esc = false;
            } else if bytes[end] == b'\\' {
                esc = true;
            } else if bytes[end] == b'"' {
                break;
            }
            end += 1;
        }
        if end >= bytes.len() {
            return None;
        }
        let tail = line[end + 2..].strip_prefix(':')?;
        let key: String = serde_json::from_str(&line[..end + 2]).ok()?;
        (key, tail)
    } else {
        let (key, rest) = line.split_once(':')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        (key.to_owned(), rest)
    };
    (rest.is_empty() || rest.starts_with(' ')).then(|| (raw_key, rest.trim()))
}

fn parse_scalar(text: &str, number: usize) -> Result<YamlVal, String> {
    let t = text.trim();
    if t.starts_with('"') {
        return serde_json::from_str(t).map(YamlVal::Str).map_err(|e| {
            use serde_json::error::Category;
            // Config can carry credentials. Report an error category, never decoder text.
            let reason = match e.classify() {
                Category::Eof => "unterminated quoted YAML string",
                Category::Syntax => "invalid quoted YAML string syntax",
                Category::Data => "invalid quoted YAML string value",
                Category::Io => "quoted YAML string decoder I/O error",
            };
            format!("config.yaml line {number}: {reason}")
        });
    }
    if let Some(inner) = t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(YamlVal::Str(inner.replace("''", "'")));
    }
    Ok(match t {
        "true" | "True" => YamlVal::Bool(true),
        "false" | "False" => YamlVal::Bool(false),
        "null" | "~" => YamlVal::Null,
        "[]" => YamlVal::Seq(Vec::new()),
        "{}" => YamlVal::Map(Vec::new()),
        _ => {
            if let Ok(n) = t.parse::<i64>() {
                YamlVal::Int(n)
            } else if t.contains('.') && t.parse::<f64>().is_ok() {
                YamlVal::Float(t.to_owned())
            } else {
                YamlVal::Str(t.to_owned())
            }
        }
    })
}

fn is_seq_line(line: &str) -> bool {
    line.starts_with("- ") || line == "-"
}

fn identity_yaml_syntax(text: &str, key: bool) -> bool {
    // These are not plain scalars/keys in YAML. The renderer parser does not resolve
    // them as tags, anchors, merges, flow collections or block scalars.
    if key && text.starts_with(['\'', '?', '[', '{']) {
        return false;
    }
    !text.starts_with(['&', '*', '!', '|', '>', '%', '@', '`'])
}

fn parse_val(lines: &[YamlLine<'_>], pos: &mut usize, rest: &str, min_indent: usize, number: usize, strict: bool) -> Result<YamlVal, String> {
    if !rest.is_empty() {
        if strict && !identity_yaml_syntax(rest, false) {
            return Err(format!("config.yaml line {number}: unsupported YAML scalar"));
        }
        parse_scalar(rest, number)
    } else if *pos < lines.len() && lines[*pos].indent >= min_indent {
        parse_block(lines, pos, min_indent, strict)
    } else {
        Ok(YamlVal::Null)
    }
}

fn parse_map_value(lines: &[YamlLine<'_>], pos: &mut usize, rest: &str, indent: usize, number: usize, strict: bool) -> Result<YamlVal, String> {
    // The archived reader also admitted a block sequence at the indent of its key.
    let indentless_seq = lines.get(*pos).is_some_and(|l| l.indent == indent && is_seq_line(l.text));
    parse_val(lines, pos, rest, indent + usize::from(!indentless_seq), number, strict)
}

fn parse_block(lines: &[YamlLine<'_>], pos: &mut usize, min_indent: usize, strict: bool) -> Result<YamlVal, String> {
    if *pos >= lines.len() || lines[*pos].indent < min_indent {
        return Ok(YamlVal::Null);
    }
    let indent = lines[*pos].indent;
    if is_seq_line(lines[*pos].text) {
        parse_seq(lines, pos, indent, strict)
    } else {
        parse_map(lines, pos, indent, strict)
    }
}

fn add_parsed_entry(entries: &mut YamlMap, key: String, value: YamlVal, strict: bool) -> Result<(), String> {
    if strict {
        if key == "<<" || map_get(entries, &key).is_some() {
            return Err("config.yaml contains a merge or duplicate mapping key".to_owned());
        }
        entries.push((key, value));
    } else {
        map_set(entries, &key, value);
    }
    Ok(())
}

fn parse_map(lines: &[YamlLine<'_>], pos: &mut usize, indent: usize, strict: bool) -> Result<YamlVal, String> {
    let mut entries = Vec::new();
    while let Some(line) = lines.get(*pos).filter(|line| line.indent == indent) {
        if is_seq_line(line.text) {
            break;
        }
        let (key, rest) = split_kv(line.text)
            .filter(|_| !strict || identity_yaml_syntax(line.text, true))
            .ok_or_else(|| format!("config.yaml line {}: malformed YAML mapping", line.number))?;
        *pos += 1;
        let val = parse_map_value(lines, pos, rest, indent, line.number, strict)?;
        add_parsed_entry(&mut entries, key, val, strict)?;
    }
    Ok(YamlVal::Map(entries))
}

fn parse_seq(lines: &[YamlLine<'_>], pos: &mut usize, indent: usize, strict: bool) -> Result<YamlVal, String> {
    let mut items = Vec::new();
    while let Some(line) = lines.get(*pos).filter(|line| line.indent == indent) {
        let rest = if let Some(r) = line.text.strip_prefix("- ") {
            r.trim()
        } else if line.text == "-" {
            ""
        } else {
            break;
        };
        *pos += 1;
        if rest.is_empty() {
            items.push(parse_val(lines, pos, "", indent + 1, line.number, strict)?);
        } else if let Some((k, vrest)) = split_kv(rest).filter(|_| !strict || identity_yaml_syntax(rest, true)) {
            let mut entries = vec![(k, parse_map_value(lines, pos, vrest, indent + 2, line.number, strict)?)];
            if *pos < lines.len() && lines[*pos].indent == indent + 2 {
                if let YamlVal::Map(more) = parse_map(lines, pos, indent + 2, strict)? {
                    for (mk, mv) in more {
                        add_parsed_entry(&mut entries, mk, mv, strict)?;
                    }
                }
            }
            items.push(YamlVal::Map(entries));
        } else {
            items.push(parse_val(lines, pos, rest, indent + 1, line.number, strict)?);
        }
    }
    Ok(YamlVal::Seq(items))
}

fn dump_yaml(entries: &[(String, YamlVal)]) -> String {
    let mut out = String::new();
    dump_map(entries, 0, &mut out);
    out
}

fn dump_key(key: &str) -> String {
    if key.is_empty() || key.contains([':', '"']) || key.starts_with(' ') || key.ends_with(' ') {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    } else {
        key.to_owned()
    }
}

fn dump_scalar(val: &YamlVal) -> String {
    match val {
        YamlVal::Null => "null".to_owned(),
        YamlVal::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        YamlVal::Int(n) => n.to_string(),
        YamlVal::Float(s) => s.clone(),
        YamlVal::Str(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")),
        YamlVal::Seq(xs) if xs.is_empty() => "[]".to_owned(),
        YamlVal::Map(m) if m.is_empty() => "{}".to_owned(),
        _ => String::new(),
    }
}

fn dump_entry(prefix: &str, key: &str, val: &YamlVal, child_indent: usize, out: &mut String) {
    let dk = dump_key(key);
    match val {
        YamlVal::Map(sub) if !sub.is_empty() => {
            let _ = writeln!(out, "{prefix}{dk}:");
            dump_map(sub, child_indent, out);
        }
        YamlVal::Seq(items) if !items.is_empty() => {
            let _ = writeln!(out, "{prefix}{dk}:");
            dump_seq(items, child_indent, out);
        }
        scalar => {
            let _ = writeln!(out, "{prefix}{dk}: {}", dump_scalar(scalar));
        }
    }
}

fn dump_map(entries: &[(String, YamlVal)], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (k, v) in entries {
        dump_entry(&pad, k, v, indent + 2, out);
    }
}

fn dump_seq(items: &[YamlVal], indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    let item_prefix = format!("{pad}- ");
    for item in items {
        match item {
            YamlVal::Map(sub) if !sub.is_empty() => {
                dump_entry(&item_prefix, &sub[0].0, &sub[0].1, indent + 4, out);
                if sub.len() > 1 {
                    dump_map(&sub[1..], indent + 2, out);
                }
            }
            YamlVal::Seq(nested) if !nested.is_empty() => {
                let _ = writeln!(out, "{pad}-");
                dump_seq(nested, indent + 2, out);
            }
            scalar => {
                let _ = writeln!(out, "{item_prefix}{}", dump_scalar(scalar));
            }
        }
    }
}

#[cfg(test)]
mod upstream_identity_tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    const OPENAI: &str = "openai-compatibility:\n  - name: demo-provider\n    models:\n      - name: org/demo:v1@west+test[1m]\n        alias: local-sonnet\n      - name: org/demo:v1@west+test[1m]\n        alias: local-opus\n";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let base = fs::canonicalize(std::env::temp_dir()).unwrap();
            let dir = base.join(format!("fleetd-proxy-identity-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir(&dir).unwrap();
            fs::create_dir(dir.join("seat")).unwrap();
            Self(dir)
        }

        fn config(&self) -> PathBuf {
            self.0.join("seat/config.yaml")
        }

        fn record(&self) -> Value {
            json!({"harness": "claude-proxy", "directory": self.0.join("seat")})
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pair(provider: &str, model: &str) -> Option<(String, String)> {
        Some((provider.to_owned(), model.to_owned()))
    }

    #[test]
    fn reads_only_upstream_names_in_all_three_proxy_formats() {
        let home = Fixture::new();
        let mut record = home.record();
        fs::write(home.config(), format!("api-keys: [\"dummy\"]\nremote-management:\n  secret-key: \"dummy # text\"\n{OPENAI}")).unwrap();
        assert_eq!(owned_upstream_identity(&record), pair("demo-provider", "org/demo:v1@west+test[1m]"));

        fs::write(home.config(), "oauth-model-alias:\n  \"demo-oauth\":\n  - name: 'demo-model' # not part of the name\n    alias: local-opus\n").unwrap();
        assert_eq!(owned_upstream_identity(&record), pair("demo-oauth", "demo-model"));

        fs::write(home.config(), "claude-api-key:\n- models:\n  - name: \"actual-anthropic-model\"\n    alias: local-opus\n  api-key: dummy\n  name: not-the-provider\n").unwrap();
        assert_eq!(owned_upstream_identity(&record), None);
        record["provider"] = json!("demo-anthropic");
        assert_eq!(owned_upstream_identity(&record), pair("demo-anthropic", "actual-anthropic-model"));
    }

    #[test]
    fn requires_one_distinct_valid_pair_without_parser_ambiguity() {
        let home = Fixture::new();
        let record = home.record();
        let repeated = format!("{OPENAI}oauth-model-alias:\n  demo-provider:\n    - name: org/demo:v1@west+test[1m]\n      alias: third-alias\n");
        fs::write(home.config(), repeated).unwrap();
        assert_eq!(owned_upstream_identity(&record), pair("demo-provider", "org/demo:v1@west+test[1m]"));
        for config in [
            format!("{OPENAI}oauth-model-alias:\n  other-provider:\n    - name: org/demo:v1@west+test[1m]\n"),
            format!("{OPENAI}      - name: distinct-model\n        alias: local-sonnet\n"),
            format!("{OPENAI}openai-compatibility: []\n"),
            format!("{OPENAI}oauth-model-alias: {{other: [{{name: distinct-model}}]}}\n"),
            format!("{OPENAI}  dangling: ignored-by-render-parser\n"),
            "openai-compatibility:\n  - name: synthetic\n    models:\n      - name: first\n        name: second\n".to_owned(),
            "oauth-model-alias:\n  invalid/provider:\n    - name: upstream\n  valid-provider:\n    - alias: not-evidence\n    - name: bad model\n    - name: '[1m]'\n".to_owned(),
        ] {
            fs::write(home.config(), config).unwrap();
            assert_eq!(owned_upstream_identity(&record), None);
        }
    }

    #[test]
    fn requires_exact_harness_and_an_owned_absolute_directory() {
        let home = Fixture::new();
        fs::write(home.config(), OPENAI).unwrap();
        let own = home.0.join("seat");
        for record in [
            json!({"harness": "claude-native", "directory": own}),
            json!({"harness": "claude-proxy ", "directory": own}),
            json!({"harness": "claude-proxy", "directory": own, "proxy_dir": own}),
            json!({"harness": "claude-proxy", "proxy_dir": own}),
            json!({"harness": "claude-proxy", "directory": "seat"}),
            json!({"harness": "claude-proxy", "directory": home.0.join("seat/../seat")}),
        ] {
            assert_eq!(owned_upstream_identity(&record), None);
        }
        let mut record = home.record();
        record["proxy_dir"] = json!("");
        assert_eq!(owned_upstream_identity(&record), pair("demo-provider", "org/demo:v1@west+test[1m]"));
    }

    #[test]
    fn refuses_linked_nonregular_oversized_or_non_utf8_configs() {
        let home = Fixture::new();
        let mut record = home.record();
        assert_eq!(owned_upstream_identity(&record), None);
        fs::write(home.config(), OPENAI).unwrap();
        let link = home.0.join("linked-seat");
        symlink(home.0.join("seat"), &link).unwrap();
        record["directory"] = json!(link);
        assert_eq!(owned_upstream_identity(&record), None);
        let parent_link = home.0.join("linked-parent");
        symlink(&home.0, &parent_link).unwrap();
        record["directory"] = json!(parent_link.join("seat"));
        assert_eq!(owned_upstream_identity(&record), None);

        let record = home.record();
        fs::rename(home.config(), home.0.join("foreign.yaml")).unwrap();
        symlink(home.0.join("foreign.yaml"), home.config()).unwrap();
        assert_eq!(owned_upstream_identity(&record), None);
        fs::remove_file(home.config()).unwrap();
        fs::create_dir(home.config()).unwrap();
        assert_eq!(owned_upstream_identity(&record), None);
        fs::remove_dir(home.config()).unwrap();
        fs::write(home.config(), format!("{OPENAI}#{}", "x".repeat(IDENTITY_CONFIG_MAX_BYTES as usize))).unwrap();
        assert_eq!(owned_upstream_identity(&record), None);
        fs::write(home.config(), [0xff]).unwrap();
        assert_eq!(owned_upstream_identity(&record), None);
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    #[test]
    fn replacement_faults_are_redacted_on_the_correct_side_of_rename() {
        let error = || io::Error::new(io::ErrorKind::PermissionDenied, "made-up-private-detail");
        let dumped = "synthetic: true\n";
        let refused = publish_config_with(dumped, |name, data, options| {
            assert_eq!(name, OsStr::new("config.yaml"));
            assert_eq!(data, dumped.as_bytes());
            assert_eq!(options.mode, 0o600);
            Err(ReplaceError::NotPublished(error()))
        });
        assert_eq!(refused, Err(format!("config.yaml was not published ({})", error().kind())));

        let unsynced = publish_config_with(dumped, |_, _, _| Err(ReplaceError::PublishedButNotSynced(error())));
        assert_eq!(unsynced, Ok(Published::Written(Err(error().kind().to_string()))));
    }
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_unterminated_quoted_yaml_key_returns_err() {
        assert!(split_kv("\"unterminated").is_none());
        assert_eq!(
            parse_yaml("# comment\n\n\"unterminated").unwrap_err(),
            "config.yaml line 3: malformed YAML mapping",
        );
    }

    #[test]
    fn quoted_scalar_errors_name_the_source_line_and_safe_reason() {
        assert_eq!(
            parse_yaml("demo:\n  - \"unfinished").unwrap_err(),
            "config.yaml line 2: unterminated quoted YAML string",
        );
    }
}
