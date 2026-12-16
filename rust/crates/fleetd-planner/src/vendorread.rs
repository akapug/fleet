//! The vendor-meter headroom reader (gen3 fleetd/vendorread.py): the probe that asks each vendor's own meter with the
//! credential the fleet's seats draw, the record it writes, and the OpenCode Go walls it reads, stated on the usage-stated
//! ledger every wall reader reads (gen3 757223d19590).
//!
//! WHAT THIS PORT OWNS. The record (`<state root>/.state/<vendorread.record_name>`, read here for meters.rs's
//! `provider_meters` too) and its one writer (`read_once`, `write_record`), the proxy configs' provider blocks
//! (`provider_blocks` for `openai-compatibility`, `claude_key_blocks` for `claude-api-key`, zero-indent lists read whole),
//! the credentials a seat proxy's config and a provider's key card hold, with the seats they serve (`credentials`), the
//! probe of each one (`probe`: OpenCode Go's `usage`, Z.ai's quota meter), the seat walls (`state_walls`), and the pass
//! duty 5's clock runs (`Pass`). The record's pools (gen3 `_pool`, best account, 1528412be719) are pools.rs's `vendor_pool`.
//!
//! THE PROBE. One bounded GET per credential through an `Opener` (gen3's `opener` seam; tests pass recorded answers):
//! OpenCode Go asks the fixed `GO_API` `/usage` endpoint with `Bearer <key>` and an EMPTY User-Agent (the vendor's edge
//! refuses a client's default signature with a 403 that reads like an auth wall); Z.ai asks `ZAI_QUOTA` with the bare Authorization
//! header (no Bearer: zai-org/zai-coding-plugins glm-plan-usage). The pass's opener is `Curl`, the workspace's HTTP client
//! (`curl -q`, as offpeak.rs and fleetd-housekeeping upstream_watch.rs use it), its whole request on stdin so a key never
//! reaches a process's argv. A key never enters the record, a log line or a reason: accounts are keyed by a masked label
//! and `Secret`'s Debug prints the mask. Each credential's failure is its own account's `why`; none sinks the pass.
//!
//! ANTIGRAVITY IS DROPPED (owner policy 2026-12-02, meta bd7fac5b and a0a9f831): a gemini seat's auth file is discovered
//! (type and email only; its token is never taken) and its account reads UNKNOWN with `ANTIGRAVITY_OFF`, always. Direct
//! OAuth `retrieveUserQuota` calls are deliberately dropped in gen5 and gen3's `vendorread.antigravity_quota` switch is
//! retired with them (no setting turns the request on); sanctioned AGY quota readings come from `agymeter.rs`. No request
//! is ever made with an antigravity credential.
//!
//! THE WALLS: a seat EVERY key of whose proxy reads a window at `usagestated.wall_pct` with its reset ahead is stated
//! walled (source programmatic, by vendorread) until its first key frees; a wall the meter stated lifts when the meter
//! reads one of the seat's keys below the wall. `vendorread.state_walls` off is the rollback.
//!
//! THE PASS (`Pass`, mounted on duty 5's clock as `timer:pass:vendor-usage`): gen3's `Owner.tick`. Its first run is
//! `vendorread.first_s` after mount and then every `vendorread.poll_s`: it finds each seat proxy's directory from the seat
//! register (`proxy_dirs`), probes every credential, writes the record atomically (0600) and states the walls, all on one
//! worker thread it starts, never on the clock's own thread (a probe is vendor HTTP; see `Pass`).
//!
//! OWED HERE, each named so it is a plan and not a stub: the sidecar rule's live arm (gen3 proxyusagepass `_answers`: a
//! folder whose proxy answers on its port now, whatever the seat's harness), the daily lows (gen3 `write_daily_lows`),
//! the hard-reserve cadence that shortens the poll (gen3 `next_poll`), and the OpenCode Go model list riding the same
//! tick (gen3 golimits).

use crate::settings::Settings;
use crate::stated;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::json::truthy;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// gen3 RECORD_V: the record's version.
pub const RECORD_V: u64 = 1;
/// The bound a proxy config is read under: a text config naming keys and an auth dir, never a large document. Gen3
/// reads these with a plain `open`; gen5's no-follow open adds the regular-file check and this byte bound.
const CONFIG_MAX_BYTES: u64 = 1 << 20;
/// gen3 GO_API: the OpenCode Go endpoint a proxy's `openai-compatibility` block names.
pub const GO_API: &str = "https://opencode.ai/zen/go/v1";
/// gen3 GO_WINDOWS labels: the three windows a complete Go reading carries.
pub const GO_WINDOWS: [&str; 3] = ["5h", "weekly", "monthly"];
/// gen3 WALL_BY: who the meter's stated walls name.
pub const WALL_BY: &str = "vendorread";
/// The provider the walls read (gen3 `_go_seat_readings`: other providers feed the meter, never a seat wall).
const GO: &str = "opencode-go";
/// gen3 GO_WINDOWS: the Go meter's own window names, beside `GO_WINDOWS`'s labels, and each window's minutes.
const GO_METER: [(&str, u64); 3] = [("rolling", 300), ("weekly", 10080), ("monthly", 43200)];
/// gen3 ZAI_API: the base url a seat proxy's `claude-api-key` entry names for the GLM Coding Plan.
pub const ZAI_API: &str = "https://api.z.ai/api/anthropic";
/// gen3 ZAI_QUOTA: Z.ai's quota meter. gen3 holds it as a constant, not a setting, and so does this port.
pub const ZAI_QUOTA: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const ZAI: &str = "zai";
/// gen3 DEFAULT_ENDPOINT and the antigravity provider's endpoints: an auth file is an antigravity credential when its
/// endpoint (its own `antigravity_capability_hints.endpoint`, else the default) names one of them.
const AGY_DEFAULT_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
const AGY_ENDPOINTS: [&str; 3] = ["daily-cloudcode-pa.googleapis.com", "cloudcode-pa.googleapis.com", "daily-cloudcode-pa.sandbox.googleapis.com"];
const AGY: &str = "antigravity";
/// gen3 ANTIGRAVITY_OFF, byte for byte (gen3 parity pins it): why every antigravity account reads UNKNOWN, the owner's
/// 2026-12-02 policy, never a refusal or a measured wall. gen3's switch it names is retired in gen5 (meta a0a9f831).
pub const ANTIGRAVITY_OFF: &str = "not read: AGY quota is only sanctioned through agy itself (vendorread.antigravity_quota off, owner policy 2026-12-02)";
const API_KEY: &str = "api-key";
const OAUTH: &str = "oauth";
/// gen3 PROVIDERS: (provider, the pool word its pool is named for, kind).
pub const PROVIDERS: [(&str, &str, &str); 3] = [(GO, "opencodeGo", API_KEY), (ZAI, "zai", API_KEY), (AGY, "gemini", OAUTH)];
/// gen3 PROVIDER_KEY: an api-key provider's own key card, `<root>/providers/<provider>/key` (0600, the key alone).
pub const PROVIDER_KEY: &str = "key";
/// The bound a key card or an auth file is read under: one key, one small login record.
const CARD_MAX_BYTES: u64 = 1 << 16;
/// The bound one meter's answer is read under: a few windows of JSON, never a large document.
const REPLY_MAX_BYTES: usize = 1 << 20;
const REPLY_TOO_LARGE: &str = "the answer exceeds its byte bound";

fn num(v: &Value) -> Option<f64> { v.as_f64().filter(|f| f.is_finite()) }

// -- the record ------------------------------------------------------------------------------------------------------------
/// The record's path (gen3 `record_path`).
pub fn record_path(root: &Path, s: &Settings) -> PathBuf { root.join(".state").join(s.text("vendorread.record_name")) }

/// The meter's record, `Ok(None)` when absent, or why it did not read (gen3 `load_record`, which reads a malformed
/// record as absent; this names it).
pub fn load(root: &Path, s: &Settings) -> Result<Option<Value>, String> {
    crate::meters::load_record(&record_path(root, s), "the vendor meter record", RECORD_V, |doc| {
        doc["providers"].is_object().then_some(()).ok_or("expected a providers object")
    })
}

// -- the proxy configs (gen3 _scalar, _provider_blocks, credentials, _mask) -------------------------------------------------
/// One `openai-compatibility:` provider block: its name, base url and api keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_keys: Vec<String>,
}

/// A YAML scalar as the proxy config renders it: quoted, or bare up to a ` #` comment (gen3 `_scalar`).
fn scalar(text: &str) -> Option<String> {
    let text = text.trim();
    let first = text.chars().next()?;
    if text.len() >= 2 && (first == '"' || first == '\'') {
        return text[1..].find(first).map(|end| text[1..1 + end].to_owned());
    }
    let cut = text.find(" #").map_or(text, |c| &text[..c]).trim();
    (!cut.is_empty()).then(|| cut.to_owned())
}

/// The `openai-compatibility:` list's provider blocks (gen3 `_provider_blocks`). A block starts at a `- ` item at the
/// list's own item indent; deeper `- name:`/`- api-key:` rows belong to the open block. A column-0 `- ` row is the list's
/// own item, a zero-indent YAML sequence (the ocgo-* seats' configs, live 12-04): the list ends at the next top-level key.
pub fn provider_blocks(text: &str) -> Vec<Block> { list_blocks(text, "openai-compatibility:") }

/// The `claude-api-key:` list's entries (gen3 `_claude_key_blocks`, which reads them with proxyconfig's parser): each
/// entry's `api-key` and `base-url`, in the block render gen3 proxyconfig writes (`  - api-key: "…"` then
/// `    base-url: "…"`).
pub fn claude_key_blocks(text: &str) -> Vec<Block> { list_blocks(text, "claude-api-key:") }

/// One top-level list's blocks, read as `provider_blocks` describes. An item's own first row may name the block, its key
/// or its base url (`- name:` in an openai-compatibility list, `- api-key:` in a claude-api-key list).
fn list_blocks(text: &str, head: &str) -> Vec<Block> {
    let mut lines = text.lines();
    if !lines.by_ref().any(|l| l.starts_with(head)) { return Vec::new(); }
    let (mut blocks, mut cur, mut item_indent): (Vec<Block>, Option<Block>, Option<usize>) = (Vec::new(), None, None);
    for line in lines {
        let stripped = line.trim();
        if !stripped.is_empty() && !line.starts_with([' ', '\t']) && !line.starts_with("- ") { break; }
        if stripped.is_empty() || stripped.starts_with('#') { continue; }
        let indent = line.len() - line.trim_start().len();
        if let Some(first) = stripped.strip_prefix("- ").filter(|_| item_indent.is_none_or(|i| i == indent)) {
            blocks.extend(cur.take());
            let mut block = Block::default();
            let first = first.trim_start();
            if let Some(rest) = first.strip_prefix("name:") { block.name = scalar(rest); }
            else if let Some(rest) = first.strip_prefix("base-url:") { block.base_url = scalar(rest); }
            else if let Some(rest) = first.strip_prefix("api-key:") { block.api_keys.extend(scalar(rest)); }
            (cur, item_indent) = (Some(block), Some(indent));
            continue;
        }
        let Some(block) = cur.as_mut() else { continue };
        if let Some(rest) = stripped.strip_prefix("base-url:") { block.base_url = scalar(rest); }
        else if let Some(rest) = stripped.strip_prefix("- api-key:").or_else(|| stripped.strip_prefix("api-key:")) { block.api_keys.extend(scalar(rest)); }
    }
    blocks.extend(cur);
    blocks
}

/// `d…@x.com` / `oc_sk_ab…wxyz`: enough to tell accounts apart, never the credential (gen3 `_mask`).
pub fn mask(value: &str) -> String {
    let text = if value.is_empty() { "?" } else { value };
    if let Some((user, domain)) = text.split_once('@') { return format!("{}…@{domain}", user.chars().take(1).collect::<String>()); }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > 12 { format!("{}…{}", chars[..6].iter().collect::<String>(), chars[chars.len() - 4..].iter().collect::<String>()) }
    else { format!("{}…", chars.iter().take(2).collect::<String>()) }
}

/// One seat proxy's directory as the discovery finds it: its config, the families riding it, and `{seat: family}` of
/// every seat it serves (the seats a wall on its keys holds).
#[derive(Clone, Debug, Default)]
pub struct ProxyDir {
    pub config: PathBuf,
    pub families: Vec<String>,
    pub seats: BTreeMap<String, String>,
}

/// A credential's secret, held for its one request: its Debug prints the mask, it has no Display and it is never serialized,
/// so a key cannot reach the record, a log line or a reason by formatting a `Cred`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret { Secret(value.into()) }
    fn expose(&self) -> &str { &self.0 }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "Secret({})", mask(&self.0)) }
}

/// One vendor credential the fleet holds, by its label (gen3 `_label`: masked, or a digest for Z.ai): where it lives
/// (`config`: the proxy config, key card or auth file), the url its meter is asked at, and the key itself (`secret`, None
/// for an antigravity login, whose token is never taken).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cred {
    pub provider: String,
    /// gen3 `kind`: `api-key` or `oauth`.
    pub kind: String,
    pub label: String,
    /// The vendor's base url (an api key's) or endpoint (an antigravity login's).
    pub base_url: String,
    pub config: PathBuf,
    pub families: Vec<String>,
    pub seats: BTreeMap<String, String>,
    /// A second key shared this display label and was not read: no wall is stated on its label.
    pub wall_ambiguous: bool,
    pub secret: Option<Secret>,
}

/// gen3 `_label`: a Z.ai key by its digest (`zai#<sha256[:8]>`), any other by its mask.
fn label(provider: &str, key: &str) -> String {
    if provider == ZAI { format!("{provider}#{}", &fleetd_infra::crypto::sha256_hex(key.as_bytes())[..8]) } else { mask(key) }
}
/// A key as a config or card may hold it: non-empty and whitespace-free (gen3 skips any other).
fn usable(key: &str) -> bool { !key.is_empty() && !key.chars().any(char::is_whitespace) }
/// An api-key provider's base url (gen3 `PROVIDERS[p]["base_urls"][0]`).
fn base_of(provider: &str) -> &'static str { if provider == ZAI { ZAI_API } else { GO_API } }

/// The credentials one proxy config holds, in gen3's order: its openai-compatibility Go keys, its claude-api-key Z.ai
/// keys, then its auth-dir's antigravity logins. An unreadable config holds none (its seat's start reports it).
fn config_credentials(dir: &ProxyDir) -> Vec<Cred> {
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&dir.config, CONFIG_MAX_BYTES, false) else { return Vec::new() };
    let Ok(text) = String::from_utf8(raw) else { return Vec::new() };
    let mut out = Vec::new();
    for (provider, blocks) in [(GO, provider_blocks(&text)), (ZAI, claude_key_blocks(&text))] {
        for block in blocks.into_iter().filter(|b| b.base_url.as_deref().map(|u| u.trim_end_matches('/')) == Some(base_of(provider))) {
            for key in block.api_keys.iter().filter(|k| usable(k)) {
                out.push(Cred {
                    provider: provider.into(), kind: API_KEY.into(), label: label(provider, key), base_url: base_of(provider).into(),
                    config: dir.config.clone(), families: dir.families.clone(), seats: dir.seats.clone(), wall_ambiguous: false,
                    secret: Some(Secret::new(key.as_str())),
                });
            }
        }
    }
    out.extend(auth_credentials(&text, dir));
    out
}

/// The antigravity logins in a config's `auth-dir` (gen3 `_auth_files` with `credentials`' oauth arm): each `*.json` whose
/// `type` is antigravity, gemini or google and whose endpoint is the provider's, labelled by its masked email (else its
/// file name). Only the fields that name the account are read out; the access token is never taken.
fn auth_credentials(text: &str, dir: &ProxyDir) -> Vec<Cred> {
    let Some(found) = text.lines().find_map(|l| l.strip_prefix("auth-dir:")).and_then(scalar) else { return Vec::new() };
    let auth_dir = crate::key429::proxylog::expand(&found);
    let Ok(entries) = std::fs::read_dir(&auth_dir) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".json")).collect();
    names.sort();
    names.into_iter().filter_map(|name| {
        let path = auth_dir.join(&name);
        let (raw, _) = fleetd_infra::fs::read_no_follow(&path, CARD_MAX_BYTES, false).ok()?;
        let Value::Object(login) = serde_json::from_slice::<Value>(&raw).ok()? else { return None };
        let kind = login.get("type").and_then(Value::as_str).unwrap_or_default().to_lowercase();
        if !["antigravity", "gemini", "google"].contains(&kind.as_str()) { return None; }
        let endpoint = login.get("antigravity_capability_hints").and_then(|h| h.get("endpoint")).and_then(Value::as_str)
            .filter(|e| !e.is_empty()).unwrap_or(AGY_DEFAULT_ENDPOINT).to_owned();
        if !AGY_ENDPOINTS.iter().any(|host| endpoint.contains(host)) { return None; }
        let who = login.get("email").and_then(Value::as_str).filter(|e| !e.is_empty()).unwrap_or(&name);
        Some(Cred {
            provider: AGY.into(), kind: OAUTH.into(), label: mask(who), base_url: endpoint, config: path,
            families: dir.families.clone(), seats: dir.seats.clone(), wall_ambiguous: false, secret: None,
        })
    }).collect()
}

/// Each api-key provider's key card that reads (gen3 `_key_cards`): the account a direct-vendor seat spends with no proxy
/// config. Its families are the seat records naming the provider (`provider`), whatever their harness.
fn key_cards(root: &Path, records: &[&Value]) -> Vec<Cred> {
    PROVIDERS.iter().filter(|(_, _, kind)| *kind == API_KEY).filter_map(|&(provider, _, _)| {
        let path = root.join("providers").join(provider).join(PROVIDER_KEY);
        let text = String::from_utf8(fleetd_infra::fs::read_no_follow(&path, CARD_MAX_BYTES, false).ok()?.0).ok()?;
        let key = text.trim();
        if !usable(key) { return None; }
        let families: BTreeSet<String> = records.iter().filter(|r| r["provider"].as_str() == Some(provider))
            .filter_map(|r| r["family"].as_str().filter(|f| !f.is_empty()).map(str::to_owned)).collect();
        Some(Cred {
            provider: provider.into(), kind: API_KEY.into(), label: label(provider, key), base_url: base_of(provider).into(),
            config: path, families: families.into_iter().collect(), seats: BTreeMap::new(), wall_ambiguous: false, secret: Some(Secret::new(key)),
        })
    }).collect()
}

/// One credential per (provider, label): two seats riding one proxy, or a proxy and the provider's key card, spend one
/// account, and the kept one carries every family and seat that draws it (gen3 `credentials`' dedup). A second Go key
/// under the same display label was not read, so no wall is stated on that label.
fn one_per_account(all: Vec<Cred>) -> Vec<Cred> {
    let mut out: Vec<Cred> = Vec::new();
    for cred in all {
        if let Some(prior) = out.iter_mut().find(|c| c.provider == cred.provider && c.label == cred.label) {
            let fams: BTreeSet<String> = prior.families.iter().chain(&cred.families).cloned().collect();
            prior.families = fams.into_iter().collect();
            for (seat, fam) in cred.seats { prior.seats.entry(seat).or_insert(fam); }
            if cred.provider == GO && cred.secret != prior.secret { prior.wall_ambiguous = true; }
        } else { out.push(cred); }
    }
    out
}

/// Every credential the seat proxies' configs hold, one per account (gen3 `credentials`, its proxy half).
pub fn proxy_credentials(dirs: &[ProxyDir]) -> Vec<Cred> { one_per_account(dirs.iter().flat_map(config_credentials).collect()) }

/// Every vendor credential the fleet holds (gen3 `credentials`): each seat proxy's own config and auth files, found from
/// the seat register, then each api-key provider's key card, one per account.
pub fn credentials(root: &Path, s: &Settings) -> Vec<Cred> {
    let mut all = proxy_credentials(&proxy_dirs(root, s));
    let register = crate::capacity::read_register_with_gen5(root, s).unwrap_or_default();
    let records: Vec<&Value> = register.values().filter_map(|seat| seat.record.as_ref()).collect();
    all.extend(key_cards(root, &records));
    one_per_account(all)
}

// -- the probe (gen3 _http_json, probe, _zai_windows, read_once) -----------------------------------------------------------
/// One GET to a vendor meter. Its Authorization header carries a secret, so it has no Debug.
pub struct Request<'a> {
    pub url: &'a str,
    pub headers: Vec<(&'static str, String)>,
    pub timeout_s: f64,
}

/// The transport (gen3's `opener` seam): the answer's `(status, body)`, or the failure's class as gen3 names it
/// (`TimeoutError`, `URLError`, `OSError`). The pass's own is `Curl`; a test passes recorded answers.
pub trait Opener: Send {
    fn get(&self, req: &Request<'_>) -> Result<(u16, Vec<u8>), String>;
}

impl<F: Fn(&Request<'_>) -> Result<(u16, Vec<u8>), String> + Send> Opener for F {
    fn get(&self, req: &Request<'_>) -> Result<(u16, Vec<u8>), String> { self(req) }
}

/// The workspace's HTTP client: `curl -q` (no .curlrc), as offpeak.rs and upstream_watch.rs use it. The whole request,
/// its key among the headers, rides curl's config on stdin, never its argv. Redirects are not followed: the vendor cannot
/// choose another destination. HTTP error statuses still return their status; the reply is bounded by `REPLY_MAX_BYTES`.
pub struct Curl;

/// A curl config string: double-quoted with its backslash escapes.
fn curl_quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The config `Curl` hands curl on stdin for one request. A header with an empty value is sent as `Name;` (curl's way to
/// send it empty; `Name:` would drop it): the OpenCode Go edge needs the empty User-Agent itself.
fn curl_config(req: &Request<'_>) -> String {
    let mut config = format!("url = {}\nmax-time = {}\nsilent\nwrite-out = \"\\n%{{http_code}}\"\n", curl_quoted(req.url), req.timeout_s.max(1.0));
    for (name, value) in &req.headers {
        let line = if value.is_empty() { format!("{name};") } else { format!("{name}: {value}") };
        config.push_str(&format!("header = {}\n", curl_quoted(&line)));
    }
    config
}

impl Opener for Curl {
    fn get(&self, req: &Request<'_>) -> Result<(u16, Vec<u8>), String> {
        let mut child = Command::new("curl").args(["-q", "--config", "-"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| "OSError".to_owned())?;
        let fed = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(curl_config(req).as_bytes()).is_ok());
        let mut raw = Vec::new();
        let read = fed && child.stdout.take().is_some_and(|out| out.take(REPLY_MAX_BYTES as u64 + 5).read_to_end(&mut raw).is_ok());
        if !read || raw.len() > REPLY_MAX_BYTES + 4 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if read { REPLY_TOO_LARGE } else { "OSError" }.into());
        }
        match child.wait().map_err(|_| "OSError".to_owned())?.code() {
            Some(0) => {}
            Some(28) => return Err("TimeoutError".into()),
            _ => return Err("URLError".into()),
        }
        let cut = raw.iter().rposition(|b| *b == b'\n').ok_or("URLError")?;
        let status = std::str::from_utf8(&raw[cut + 1..]).ok().and_then(|c| c.trim().parse().ok()).ok_or("URLError")?;
        raw.truncate(cut);
        Ok((status, raw))
    }
}

/// One GET answered as JSON, or why not (gen3 `_http_json`): a status outside 2xx is `http_<status>`, an empty body is
/// null, a body that is not JSON is `JSONDecodeError`.
fn http_json(opener: &dyn Opener, url: &str, headers: Vec<(&'static str, String)>, timeout_s: f64) -> Result<Value, String> {
    let mut all = vec![("Content-Type", "application/json".to_owned())];
    all.extend(headers);
    // Only locally defined classes may enter the record; a transport's diagnostic can include request details.
    let (status, body) = opener.get(&Request { url, headers: all, timeout_s }).map_err(|why| match why.as_str() {
        "TimeoutError" => "TimeoutError",
        "OSError" => "OSError",
        REPLY_TOO_LARGE => REPLY_TOO_LARGE,
        _ => "URLError",
    })?;
    if !(200..300).contains(&status) { return Err(format!("http_{status}")); }
    if body.is_empty() { return Ok(Value::Null); }
    serde_json::from_slice(&body).map_err(|_| "JSONDecodeError".to_owned())
}

/// gen3 `_go_reset`: the full RFC 3339 instant with its zone, as a whole epoch second; anything else is None.
fn go_reset(v: &Value) -> Value {
    v.as_str().filter(|t| t.as_bytes().get(10) == Some(&b'T'))
        .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
        .map_or(Value::Null, |t| json!(t.as_unix_f64().floor() as i64))
}

/// Preserve gen3's numeric window labels without allowing arbitrary reply text into the record.
fn window_number(v: Option<&Value>) -> String { match v { Some(Value::Number(n)) => n.to_string(), _ => "None".into() } }
fn round_to(x: f64, places: i32) -> f64 { let f = 10f64.powi(places); (x * f).round() / f }

/// gen3 `probe`'s api-key arm: the OpenCode Go meter's rolling, weekly and monthly windows. A window the answer does not
/// name is absent, never zero.
fn go_windows(key: &Secret, opener: &dyn Opener, timeout_s: f64) -> Result<Vec<Value>, String> {
    let headers = vec![("Authorization", format!("Bearer {}", key.expose())), ("User-Agent", String::new())];
    let payload = http_json(opener, &format!("{GO_API}/usage"), headers, timeout_s)?;
    let Some(usage) = payload.get("usage").filter(|u| u.is_object()) else { return Err("shape-changed".into()) };
    let out: Vec<Value> = GO_METER.iter().zip(GO_WINDOWS).filter_map(|((name, minutes), label)| {
        let row = &usage[*name];
        Some(json!({"label": label, "used_percent": num(&row["percent"])?, "window_min": minutes, "reset_at": go_reset(&row["resetsAt"])}))
    }).collect();
    if out.is_empty() { Err("no window named".into()) } else { Ok(out) }
}

/// gen3 `_zai_windows`: every `data.limits` row of Z.ai's quota meter is a window (unit 3 number 5 the five hours, unit 6
/// number 1 the week, `TIME_LIMIT` the monthly MCP calls); used is currentValue / usage where both read, else the
/// whole-number `percentage`.
fn zai_windows(key: &Secret, opener: &dyn Opener, timeout_s: f64) -> Result<Vec<Value>, String> {
    let headers = vec![("Authorization", key.expose().to_owned()), ("Accept-Language", "en-US,en".to_owned())];
    let payload = http_json(opener, ZAI_QUOTA, headers, timeout_s)?;
    let Some(limits) = payload.get("data").and_then(|d| d.get("limits")).and_then(Value::as_array) else {
        // The vendor's diagnostic is untrusted and may echo authorization; record just the refusal class.
        return Err(if payload.get("msg").is_some_and(truthy) { "refused" } else { "shape-changed" }.into());
    };
    let mut out: Vec<Value> = Vec::new();
    for row in limits.iter().filter_map(Value::as_object) {
        let field = |k: &str| row.get(k).and_then(num);
        let used = match (field("usage"), field("currentValue")) {
            (Some(size), Some(u)) if size != 0.0 => Some(round_to(100.0 * u / size, 2)),
            _ => field("percentage"),
        };
        let Some(used) = used else { continue };
        let per = row.get("unit").and_then(Value::as_i64).and_then(|u| match u { 3 => Some(60), 6 => Some(10080), _ => None });
        let minutes = match (per, field("number")) { (Some(p), Some(n)) if n != 0.0 => Some((p as f64 * n) as i64), _ => None };
        let mut label = match minutes {
            Some(300) => "5h".to_owned(),
            Some(10080) => "weekly".to_owned(),
            Some(m) if m != 0 => format!("{m}min"),
            _ => format!("unit{} x{}", window_number(row.get("unit")), window_number(row.get("number"))),
        };
        let kind = row.get("type").and_then(Value::as_str).filter(|k| matches!(*k, "CREDIT_LIMIT" | "TOKENS_LIMIT" | "TIME_LIMIT"));
        if kind == Some("TIME_LIMIT") { label = format!("mcp {label}"); }
        while out.iter().any(|w| w["label"].as_str() == Some(label.as_str())) { label.push('+'); }
        let reset_at = field("nextResetTime").map_or(Value::Null, |r| json!(if r > 1e11 { r / 1000.0 } else { r }));
        out.push(json!({"label": label, "used_percent": used.clamp(0.0, 100.0), "window_min": minutes, "reset_at": reset_at, "kind": kind}));
    }
    if out.is_empty() { Err("no window named".into()) } else { Ok(out) }
}

/// One credential's vendor meter: its windows `{label, used_percent, window_min, reset_at}` in the meter's order, or why
/// not (gen3 `probe`). An antigravity login is answered before anything else: no request is ever made with it.
pub fn probe(cred: &Cred, opener: &dyn Opener, timeout_s: f64) -> Result<Vec<Value>, String> {
    if cred.kind == OAUTH { return Err(ANTIGRAVITY_OFF.into()); }
    let Some(key) = cred.secret.as_ref().filter(|_| cred.kind == API_KEY) else { return Err("unknown kind".into()) };
    match cred.provider.as_str() {
        GO => go_windows(key, opener, timeout_s),
        ZAI => zai_windows(key, opener, timeout_s),
        _ => Err("unknown provider".into()),
    }
}

/// One pass over `creds` at `now`: the record this module writes (gen3 `read_once`, RECORD_V 1). Each account's binding
/// window is its fullest; an account whose probe failed keeps its reason and no number. One credential never sinks the
/// pass: a probe that panics is that account's reason.
pub fn read_once(creds: &[Cred], now: f64, opener: &dyn Opener, s: &Settings) -> Value {
    let timeout_s = s.number("vendorread.timeout_s").filter(|t| *t > 0.0)
        .or_else(|| Settings::empty().number("vendorread.timeout_s")).unwrap_or_default();
    let (mut providers, mut families): (Map<String, Value>, BTreeMap<String, BTreeSet<String>>) = (Map::new(), BTreeMap::new());
    for cred in creds {
        let pool = PROVIDERS.iter().find(|p| p.0 == cred.provider).map_or(cred.provider.as_str(), |p| p.1);
        let slot = providers.entry(cred.provider.clone())
            .or_insert_with(|| json!({"pool": pool, "kind": cred.kind, "accounts": {}, "families": [], "why": null}));
        families.entry(cred.provider.clone()).or_default().extend(cred.families.iter().cloned());
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(cred, opener, timeout_s)))
            .unwrap_or_else(|_| Err("the probe panicked".into()));
        slot["accounts"][cred.label.as_str()] = match read {
            Ok(windows) => {
                let mut binding = &windows[0];
                for w in &windows { if num(&w["used_percent"]) > num(&binding["used_percent"]) { binding = w; } }
                let used = num(&binding["used_percent"]).unwrap_or_default();
                json!({"used_pct": used, "left_pct": round_to(100.0 - used, 1), "window_min": binding["window_min"],
                       "reset_at": binding["reset_at"], "windows": windows, "why": null})
            }
            Err(why) => json!({"used_pct": null, "left_pct": null, "window_min": null, "reset_at": null, "windows": [], "why": why}),
        };
    }
    for (provider, fams) in families { providers[&provider]["families"] = json!(fams); }
    json!({"v": RECORD_V, "at": now, "providers": providers, "why": null})
}

/// Write the record whole (one rename) at mode 0600 beneath a private `.state` (gen3 `pk.atomic_write(..., 0o600)`).
pub fn write_record(root: &Path, s: &Settings, rec: &Value) -> Result<(), String> {
    let path = record_path(root, s);
    if let Some(dir) = path.parent() {
        fleetd_infra::fs::create_private_dirs(dir).map_err(|e| format!("the vendor meter record's folder: {e}"))?;
    }
    let bytes = serde_json::to_vec(rec).map_err(|e| format!("the vendor meter record did not encode: {e}"))?;
    match fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
        Ok(()) | Err(fleetd_infra::fs::ReplaceError::PublishedButNotSynced(_)) => Ok(()),
        Err(e) => Err(format!("the vendor meter record did not write: {e}")),
    }
}

// -- the walls (gen3 _go_seat_readings, state_walls) ------------------------------------------------------------------------
/// One seat whose every Go key read complete: the key that frees first, its binding window's label (None: it has room
/// now), and that key's windows in the record's order as (label, used percent, reset).
struct SeatReading {
    seat: String,
    family: String,
    label: String,
    binding: Option<String>,
    windows: Vec<(String, f64, Option<f64>)>,
}

/// gen3 `_go_seat_readings`: the seats with a complete Go reading on every key. A key frees at its last spent window's
/// reset; the seat can use the first key to free (or one with room now), and keeps that key's readings together.
fn go_seat_readings(rec: &Value, creds: &[Cred], now: f64, wall_pct: f64) -> Vec<SeatReading> {
    type Key = (f64, Option<String>, Vec<(String, f64, Option<f64>)>);
    let mut keys: BTreeMap<String, Key> = BTreeMap::new();
    let expected_names: BTreeSet<&str> = GO_WINDOWS.into_iter().collect();
    for (label, account) in rec["providers"][GO]["accounts"].as_object().into_iter().flatten() {
        if truthy(&account["why"]) { continue; }
        let Some(windows) = account["windows"].as_array().into_iter().flatten()
            .map(|w| Some((w["label"].as_str()?.to_owned(), num(&w["used_percent"])?, num(&w["reset_at"]))))
            .collect::<Option<Vec<_>>>() else { continue };
        let named: BTreeSet<&str> = windows.iter().map(|w| w.0.as_str()).collect();
        if named != expected_names || windows.len() != GO_WINDOWS.len() || windows.iter().any(|w| !(0.0..=100.0).contains(&w.1)) { continue; }
        let spent: Vec<&(String, f64, Option<f64>)> = windows.iter().filter(|w| w.1 >= wall_pct).collect();
        if spent.iter().any(|w| w.2.is_none_or(|r| r <= now)) { continue; }
        let mut binding: Option<&(String, f64, Option<f64>)> = None;
        for w in &spent { if binding.is_none_or(|b| w.2 > b.2) { binding = Some(*w); } }
        let (frees, bname) = (binding.and_then(|b| b.2).unwrap_or(now), binding.map(|b| b.0.clone()));
        keys.insert(label.clone(), (frees, bname, windows));
    }
    let mut seats: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for cred in creds.iter().filter(|c| c.provider == GO) {
        if cred.wall_ambiguous { keys.remove(&cred.label); }
        for (seat, family) in &cred.seats {
            seats.entry(seat.clone()).or_insert_with(|| (family.clone(), BTreeSet::new())).1.insert(cred.label.clone());
        }
    }
    seats.into_iter().filter_map(|(seat, (family, labels))| {
        if !labels.iter().all(|l| keys.contains_key(l)) { return None; }
        let label = labels.iter().min_by(|a, b| keys[*a].0.total_cmp(&keys[*b].0).then_with(|| a.cmp(b)))?;
        let (_, binding, windows) = keys[label].clone();
        Some(SeatReading { seat, family, label: label.clone(), binding, windows })
    }).collect()
}

/// State each Go seat's binding wall and reconcile the meter's own older rows in one append under the ledger's lock (gen3
/// `state_walls`). An active owner or refusal row and a shared account are left alone. Off (`vendorread.state_walls`):
/// the meter still reads and nothing is stated. Answers what it stated, or why it did not.
pub fn state_walls(root: &Path, s: &Settings, rec: &Value, creds: &[Cred], now: f64) -> Vec<String> {
    if !s.flag("vendorread.state_walls") { return Vec::new(); }
    let wall_pct = s.number("usagestated.wall_pct").unwrap_or(100.0);
    let readings = go_seat_readings(rec, creds, now, wall_pct);
    if readings.is_empty() { return Vec::new(); }
    let (ttl, file) = (stated::ttl_s(s), stated::path(root));
    let Ok(_held) = stated::lock(s, &file) else { return vec!["vendor walls: the ledger lock was not acquired".into()] };
    let (rows, why) = stated::load_at(&file);
    if let Some(why) = why { return vec![format!("vendor walls: {why}")]; }
    let (newest, membership, mut said) = (stated::newest(&rows), stated::account_seats(&rows), Vec::new());
    'seats: for r in readings {
        let account = (stated::family_word(&r.family), r.seat.clone());
        if membership.get(&account).is_some_and(|seats| seats.iter().any(|x| *x != r.seat)) { continue; }
        let frees_at = r.windows.iter().find(|w| Some(&w.0) == r.binding.as_ref()).and_then(|w| w.2).unwrap_or(now);
        let mut batch = Vec::new();
        for (name, used, reset) in &r.windows {
            let old = newest.get(&(account.0.clone(), account.1.clone(), name.clone())).copied();
            let active = old.is_some_and(|o| stated::standing(o, now, wall_pct, ttl) == Some(stated::Standing::Wall));
            let owned = old.is_some_and(|o| o.source == "programmatic" && o.by.as_deref() == Some(WALL_BY));
            if old.is_some_and(|o| o.read_at > now || (active && !owned)) { continue; }
            let why = if r.binding.as_ref() == Some(name) {
                if old.is_some_and(|o| owned && active && (o.used_pct, o.resets_at) == (*used, *reset) && now - o.read_at < ttl / 2.0) { continue; }
                "every key is spent; this key frees first"
            } else if old.is_some_and(|o| owned && active && (*used < wall_pct || o.resets_at.is_some_and(|t| t > frees_at))) {
                "this key's reading supersedes the prior vendor wall"
            } else { continue };
            let note = format!("vendor meter: {GO} key {}; {why}", r.label);
            match stated::make_row(&r.family, &r.seat, name, *used, *reset, now, "programmatic", WALL_BY, std::slice::from_ref(&r.seat), Some(note.as_str())) {
                Ok(row) => batch.push(row),
                Err(e) => { said.push(format!("{}: vendor walls did not validate: {e}", r.seat)); continue 'seats; }
            }
        }
        if batch.is_empty() { continue; }
        if stated::append_unlocked(&file, &batch).is_ok() {
            said.extend(batch.iter().map(|row| format!("{}: stated {} {}%", r.seat, row["window"].as_str().unwrap_or_default(), stated::g(row["used_pct"].as_f64().unwrap_or_default()))));
        } else { said.push(format!("{}: vendor walls did not write", r.seat)); }
    }
    said
}

// -- the pass (gen3 Owner.tick; _proxy_dirs over proxyusagepass.sidecar_directory) -----------------------------------------
/// Each seat proxy's directory the register names, each directory once with every seat riding it (gen3 `_proxy_dirs`): the
/// record's `proxy_dir`, else its `directory`, else `<seats dir>/<seat>`, holding a config.yaml, for a seat that needs a
/// proxy (harness `claude-proxy`, or a `proxy_dir`). A family is the record's, else its seat's name.
pub fn proxy_dirs(root: &Path, s: &Settings) -> Vec<ProxyDir> {
    let (seats_dir, mut by_dir) = (s.path(root, "planner.seats_dir"), BTreeMap::<PathBuf, ProxyDir>::new());
    for (name, seat) in &crate::capacity::read_register_with_gen5(root, s).unwrap_or_default() {
        let Some(rec) = seat.record.as_ref() else { continue };
        let text = |k: &str| rec[k].as_str().filter(|v| !v.is_empty());
        // No folder of its own: `<seats dir>/<seat>`, which a name that is no seat name (`..`, a `/`) never names.
        let dir = match text("proxy_dir").or_else(|| text("directory")) {
            Some(d) => PathBuf::from(d),
            None => match fleetd_seats::record::seat_dir(&seats_dir, name) {
                Ok(d) => d,
                Err(_) => continue,
            },
        };
        let config = dir.join("config.yaml");
        if !config.is_file() || !(text("harness") == Some("claude-proxy") || text("proxy_dir").is_some()) { continue; }
        let family = text("family").unwrap_or(name).to_owned();
        let held = by_dir.entry(std::fs::canonicalize(&dir).unwrap_or(dir)).or_insert_with(|| ProxyDir { config, ..ProxyDir::default() });
        if !held.families.contains(&family) { held.families.push(family.clone()); held.families.sort(); }
        held.seats.insert(name.clone(), family);
    }
    by_dir.into_values().collect()
}

/// The vendor-usage pass on duty 5's clock (gen3 `Owner.tick`): probe every credential, write the record, state the
/// OpenCode Go walls it reads. Its first run is `vendorread.first_s` after mount, then every `vendorread.poll_s`.
///
/// OFF THE CLOCK. Duty 5's clock runs every timer's body on one thread, and a probe is up to `vendorread.timeout_s` per
/// credential of vendor HTTP: run there, it held every other timer for that long (codex, read-after of 9f0dc524d, synthetic
/// job_265c48c81cdb5780d004c09e). So `run` never blocks on a vendor. A due run starts ONE worker thread that probes, writes
/// the record atomically and states the walls (the stated ledger takes its own file lock, never a clock lock), and returns
/// at once. While that worker runs, a run only looks: it answers Unchanged and looks again in `vendorread.timeout_s`; past
/// `vendorread.inflight_cap_s` it answers Failed, naming when the worker started, and still starts no second one. The run
/// that finds the worker done hands its result to the clock (the walls event, Changed) and holds the next deadline one
/// `vendorread.poll_s` from the worker's start.
pub struct Pass {
    root: PathBuf,
    /// Shared with the worker, which holds the lock for one probe; the clock thread never takes it (`run` starts a worker
    /// only when none is in flight). `tick` takes it, for a caller that wants the pass run where it stands.
    opener: Arc<Mutex<Box<dyn Opener>>>,
    worker: Option<Worker>,
}

/// What one pass answers: the record it wrote and what the walls stated, None while `vendorread.enabled` is off.
type Ticked = Result<Option<(Value, Vec<String>)>, String>;

/// The one probe in flight (agentcost.rs `Pass`'s worker, the clock's other off-thread pass): when it started, by the
/// clock's instant and the wall's, and the thread whose join is its answer.
struct Worker { started: Instant, since: f64, thread: std::thread::JoinHandle<Ticked> }

/// The pass's line in duty 5's book.
pub const PASS_DOC: &str = "the vendor meter's pass: each credential's vendor meter read into the vendor-usage record (OpenCode Go, \
                            Z.ai; antigravity off by owner policy), and the OpenCode Go walls it reads stated on the usage-stated \
                            ledger, on one worker thread off duty 5's clock";

/// A non-negative number setting, else its shipped default.
fn seconds(s: &Settings, key: &str) -> f64 {
    s.number(key).filter(|v| v.is_finite() && *v >= 0.0).or_else(|| Settings::empty().number(key)).unwrap_or_default()
}

/// One pass at `now` over `opener`: the worker's whole job.
fn tick_with(root: &Path, opener: &dyn Opener, now: f64) -> Ticked {
    let s = Settings::load(root)?;
    if !s.flag("vendorread.enabled") { return Ok(None); }
    let creds = credentials(root, &s);
    let rec = read_once(&creds, now, opener, &s);
    write_record(root, &s, &rec)?;
    let walls = state_walls(root, &s, &rec, &creds, now);
    Ok(Some((rec, walls)))
}

impl Pass {
    /// The pass over the vendors themselves (`Curl`).
    pub fn new(root: &Path) -> Pass { Pass::with_opener(root, Box::new(Curl)) }
    /// The pass over `opener` (a test's recorded answers).
    pub fn with_opener(root: &Path, opener: Box<dyn Opener>) -> Pass { Pass { root: root.to_path_buf(), opener: Arc::new(Mutex::new(opener)), worker: None } }

    /// The first run's delay from mount (gen3 `mount`'s `vendorread.first_s`: later than the seat records it discovers).
    pub fn first_in(root: &Path) -> Duration {
        let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
        fleetd_infra::time::safe_duration_secs(seconds(&s, "vendorread.first_s").max(1.0))
    }

    /// One pass at `now` on the calling thread: the record it wrote and what the walls stated, or why it could not run.
    /// Off (`vendorread.enabled`), nothing is read or written. The clock never calls this; its worker does the same.
    pub fn tick(&self, now: f64) -> Ticked { tick_with(&self.root, self.opener.lock().unwrap_or_else(|e| e.into_inner()).as_ref(), now) }

    /// Start the one worker.
    fn start(&mut self, now: f64) -> Result<(), String> {
        let (root, opener) = (self.root.clone(), Arc::clone(&self.opener));
        let thread = std::thread::Builder::new().name("vendor-usage".into())
            .spawn(move || tick_with(&root, opener.lock().unwrap_or_else(|e| e.into_inner()).as_ref(), now))
            .map_err(|e| format!("the vendor probe's worker did not start: {e}"))?;
        self.worker = Some(Worker { started: Instant::now(), since: now, thread });
        Ok(())
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = Settings::load(&self.root).unwrap_or_else(|_| Settings::empty());
        let poll = fleetd_infra::time::safe_duration_secs(seconds(&s, "vendorread.poll_s").max(1.0));
        let look = fleetd_infra::time::safe_duration_secs(seconds(&s, "vendorread.timeout_s").max(1.0)).min(poll);
        if let Some(w) = self.worker.as_ref().filter(|w| !w.thread.is_finished()) {
            ctx.wake_in(look);
            let (age, cap) = (w.started.elapsed().as_secs_f64(), seconds(&s, "vendorread.inflight_cap_s"));
            if age > cap {
                return Outcome::Failed(format!(
                    "the vendor probe started at {:.0} is still running after {age:.0} s, past \
                     vendorread.inflight_cap_s {cap} s; no second probe starts while it runs", w.since));
            }
            return Outcome::Unchanged;
        }
        if let Some(w) = self.worker.take() {
            ctx.wake_in(poll.saturating_sub(w.started.elapsed()).max(Duration::from_secs(1)));
            return match w.thread.join().unwrap_or_else(|_| Err("the vendor probe panicked".into())) {
                Ok(None) => Outcome::Unchanged,
                Ok(Some((_, said))) => { if !said.is_empty() { ctx.emit("vendor-walls", GO, json!({"said": said})); } Outcome::Changed }
                Err(why) => Outcome::Failed(why),
            };
        }
        if !s.flag("vendorread.enabled") { ctx.wake_in(poll); return Outcome::Unchanged; }
        match self.start(now) {
            Ok(()) => { ctx.wake_in(look); Outcome::Unchanged }
            Err(why) => { ctx.wake_in(poll); Outcome::Failed(why) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_config_does_not_follow_redirects() {
        let req = Request { url: GO_API, timeout_s: 20.0, headers: Vec::new() };
        assert!(!curl_config(&req).lines().any(|line| line == "location"), "a vendor response must not pick a new destination");
    }

    /// The key rides curl's stdin config as one quoted header, the empty User-Agent is sent as `User-Agent;`, and a
    /// quote or backslash in a value cannot end the string early.
    #[test]
    fn curl_config_carries_the_request_and_the_empty_user_agent() {
        let req = Request { url: "https://opencode.ai/zen/go/v1/usage", timeout_s: 20.0,
                            headers: vec![("Authorization", "Bearer oc_sk_made\"up\\key".into()), ("User-Agent", String::new())] };
        let config = curl_config(&req);
        assert_eq!(config, "url = \"https://opencode.ai/zen/go/v1/usage\"\nmax-time = 20\nsilent\n\
                            write-out = \"\\n%{http_code}\"\nheader = \"Authorization: Bearer oc_sk_made\\\"up\\\\key\"\n\
                            header = \"User-Agent;\"\n");
        assert_eq!(format!("{:?}", Secret::new("oc_sk_made-up-key-0000ZZZZ")), "Secret(oc_sk_…ZZZZ)");
    }
}
