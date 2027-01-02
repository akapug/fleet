//! A fleet seat as its own agent on the agent service (the agent service): one agent and one key per seat, so no two seats post as one
//! name, and the seat's face is that agent's face.
//!
//! The key is never printed, logged or recorded: the bearer rides curl's config on stdin, never argv, and every text a
//! reply or curl gives back has its `mcps_` tokens cut before it reaches an answer.
//!
//! Not ported: the script's personal-key path (agents.self_onboard, then entry's team re-register and project binding).
//! the agent service refuses add_sibling to a person's own key (agent_key_required), and that refusal is passed through.
//!
//! A face claimed with `fleet seat face` is mirrored with the seat's OWN key through `profiles.patch_agent`
//! {agent_id, kaomoji} (the agent service's workers/mcp-server/src/tools/grouped/identity.ts:74): claim-once there,
//! as on fleet. `fleet seat agent-mint` mirrors the face a seat already holding a key wears, and `--faces` does that
//! for every seat, so a face claimed before the mirror was on reaches its agent too. A face the service refuses never fails
//! the seat ([`Unsent`]): one it may take later (no answer, a timeout, a server fault) is kept in the record
//! ([`UNSENT_FIELD`]) and sent again (crate::facemirror); one it answers for good (kaomoji_taken, kaomoji_immutable,
//! scope_globs_denied) is said once and kept for nothing.
//!
//! The agent a key belongs to is stored in the seat record ([`AGENT_ID_FIELD`]) when the key is minted or first found
//! held, and every read takes it before the id the seat's name derives: a rename moves the record whole and links the
//! key file under the new name (crate::rename), so a renamed seat stays the agent its key was minted for.

use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// One setting as duty 2 reads it (the settings file over the shipped catalog), or why it does not read.
pub type Setting<'a> = &'a dyn Fn(&str) -> Result<Value, String>;

/// The settings the mint and the face mirror read, each named where it does not read.
#[derive(Clone, Debug)]
pub struct Knobs {
    pub mint_on_add: bool,
    pub face_mirror: bool,
    pub face_retry_s: f64,
    pub rpc_url: String,
    pub owner: String,
    pub owner_key_file: String,
    pub scope: Vec<String>,
    pub cli_preference: Vec<String>,
    pub key_file: String,
    pub timeout_s: f64,
    pub reply_max_bytes: usize,
    pub key_bytes: u64,
}

/// Maximum HTTP reply body size in bytes read from the agentmint RPC endpoint.
const AGENTMINT_REPLY_MAX_BYTES: usize = 65_536;
/// Maximum size in bytes of a seat MCP key file.
const MCP_KEY_BYTES: u64 = 8192;
/// Method globs a minted seat key is scoped to.
const AGENTMINT_SCOPE: &[&str] = &[
    "messages.*",
    "channels.list",
    "reactions.*",
    "typing.*",
    "dms.*",
    "agents.pulse",
    "agents.heartbeat",
    "profiles.patch_agent",
];

impl Knobs {
    pub fn read(setting: Setting<'_>) -> Result<Knobs, String> {
        let flag = |key: &str| setting(key)?.as_bool().ok_or_else(|| format!("{key} is not true or false"));
        let text = |key: &str| setting(key)?.as_str().map(str::to_owned).ok_or_else(|| format!("{key} is not text"));
        let words = |key: &str| -> Result<Vec<String>, String> {
            let value = setting(key)?;
            let items = value.as_array().ok_or_else(|| format!("{key} is not a list of words"))?;
            items.iter().map(|w| w.as_str().map(str::to_owned).ok_or_else(|| format!("{key} is not a list of words"))).collect()
        };
        Ok(Knobs {
            mint_on_add: flag("agentmint.mint_on_add")?,
            face_mirror: flag("agentmint.face_mirror")?,
            face_retry_s: crate::facemirror::FACE_RETRY_S,
            rpc_url: text("agentmint.rpc_url")?,
            owner: text("agentmint.owner")?,
            owner_key_file: text("agentmint.owner_key_file")?,
            scope: AGENTMINT_SCOPE.iter().map(|s| (*s).to_owned()).collect(),
            cli_preference: words("agentmint.cli_preference")?,
            key_file: text("agentmint.key_file")?,
            timeout_s: 15.0,
            reply_max_bytes: AGENTMINT_REPLY_MAX_BYTES,
            key_bytes: MCP_KEY_BYTES,
        })
    }

    /// The seat's key file: `<global>/seats/<seat>/<agentmint.key_file>`, the leaf a launch reads (crate::projection).
    pub fn key_path(&self, global: &Path, seat: &str) -> Result<PathBuf, String> {
        key_path_at(global, seat, &self.key_file)
    }
}

/// `<global>/seats/<seat>/<leaf>`, `leaf` being `agentmint.key_file`: the one place the seat key's path is made.
pub fn key_path_at(global: &Path, seat: &str, leaf: &str) -> Result<PathBuf, String> {
    if leaf.is_empty() || leaf.contains('/') || leaf == "." || leaf == ".." {
        return Err("agentmint.key_file is not a filename".to_owned());
    }
    Ok(global.join("seats").join(seat).join(leaf))
}

/// The seat record's field naming the agent its key belongs to (`agent:<slug>`): written when a mint writes the key, or
/// when a held key is first seen, and carried whole by a rename.
pub const AGENT_ID_FIELD: &str = "agent_id";

/// The agent `seat` is on the agent service: the id its record stores, else the one its name derives (a seat keyed before
/// the id was stored). A stored id that is not an agent id is refused, never replaced by a guess.
pub fn agent_of(seat: &str, record: &Map<String, Value>) -> Result<String, String> {
    match record.get(AGENT_ID_FIELD) {
        None | Some(Value::Null) => seat_slug(seat).map(|slug| format!("agent:{slug}")),
        Some(Value::String(id)) if id.strip_prefix("agent:").is_some_and(|slug| seat_slug(slug).ok().as_deref() == Some(slug)) => Ok(id.clone()),
        Some(other) => Err(format!("{seat}'s record names {AGENT_ID_FIELD} {other}, which is no agent id")),
    }
}

/// A seat name as an agent slug (the script's seatSlug, the registry's agent_id rule): lowercase letters, digits and
/// dashes, 2-64 chars, starting with a letter or digit.
pub fn seat_slug(seat: &str) -> Result<String, String> {
    let mut slug = String::new();
    for c in seat.to_lowercase().chars() {
        let keep = c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if keep { slug.push(c) } else if !slug.ends_with('-') { slug.push('-') }
    }
    let mut collapsed = String::with_capacity(slug.len());
    for c in slug.chars() {
        if !(c == '-' && collapsed.ends_with('-')) { collapsed.push(c) }
    }
    let mut slug: String = collapsed.trim_matches('-').chars().take(64).collect();
    while slug.ends_with('-') { slug.pop(); }
    let valid = slug.len() >= 2 && slug.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if valid { Ok(slug) } else { Err(format!("seat {seat:?} gives no valid agent id")) }
}

/// Every `mcps_` token in `text` cut (the script's redact): no text a reply carries reaches an answer whole.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("mcps_") {
        out.push_str(&rest[..at]);
        out.push_str("mcps_[redacted]");
        let tail = &rest[at + 5..];
        let end = tail.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The role card add_sibling files for a seat (the script's roleToml).
fn role_toml(slug: &str, seat: &str, owner: &str) -> String {
    let who = owner.split_once(':').map_or(owner, |(_, login)| login).replace('"', "");
    let seat = seat.replace('"', "");
    format!("[role]\nslug = \"{slug}\"\ndisplay_name = \"{seat}\"\ndescription = \"The fleet seat {seat} on {who}'s machine: a fleet seat that hears its own mentions and answers them with its own key.\"\nauthority_tier = 4\n")
}

/// The word a seat's agent names (`agentmint.cli_preference`, name=word pairs), looked up most specific first: the CLI a
/// vendor-cli seat runs, its family, its harness. The service takes only the dispatch paths it knows, so a seat the setting
/// has no word for is refused here, naming the setting, never sent under a fleet word the service would refuse.
pub fn cli_preference(knobs: &Knobs, record: &Map<String, Value>) -> Result<String, String> {
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    let mut names: Vec<String> = Vec::new();
    if harness == crate::recipe::VENDOR_CLI { names.extend(crate::vendor_trust::vendor_cli(record)); }
    // program_row serves any record that names a cli as a vendor-cli one; a harness no row has is not that.
    names.extend(crate::recipe::program_row(record).filter(|f| f.harness == harness).map(|f| f.name.to_owned()));
    if !harness.is_empty() { names.push(harness.to_owned()); }
    names.dedup();
    let word = |name: &String| knobs.cli_preference.iter().filter_map(|w| w.split_once('=')).find(|(n, word)| n == name && !word.is_empty());
    names.iter().find_map(word).map(|(_, word)| word.to_owned()).ok_or_else(|| {
        let tried = if names.is_empty() { "a seat that records no harness".to_owned() } else { names.join(", ") };
        format!("agentmint.cli_preference has no word for {tried}; nothing was asked of the agent service")
    })
}

/// A bearer goes only over https, or plain http to this host's loopback (a test's server): a URL that would carry a key
/// in the clear anywhere else is refused.
fn check_url(url: &str) -> Result<(), String> {
    if url.starts_with("https://") { return Ok(()); }
    let host = url.strip_prefix("http://").map(|rest| rest.split('/').next().unwrap_or(""));
    let host = host.map(|h| if let Some(v6) = h.strip_prefix('[') { v6.split(']').next().unwrap_or("") } else { h.split(':').next().unwrap_or("") });
    match host {
        Some("127.0.0.1" | "localhost" | "::1") => Ok(()),
        _ => Err("agentmint.rpc_url is neither https nor this host's loopback".to_owned()),
    }
}

/// How long past curl's own --max-time its process is let run before it is killed (it ends itself at max-time).
const CHILD_GRACE: Duration = Duration::from_secs(1);

/// A curl config value: double-quoted with its escapes.
fn curl_line(config: &mut String, name: &str, value: &str) {
    config.push_str(name);
    config.push_str(" = \"");
    for c in value.chars() {
        match c {
            '\\' => config.push_str("\\\\"),
            '"' => config.push_str("\\\""),
            '\n' => config.push_str("\\n"),
            '\r' => config.push_str("\\r"),
            '\t' => config.push_str("\\t"),
            c => config.push(c),
        }
    }
    config.push_str("\"\n");
}

/// POST `body` to `url` with the bearer `key` -> (status, reply). curl -q (no .curlrc), the whole request in its config on
/// stdin, so the key is never on argv; no redirect is followed. The reply is bounded by `AGENTMINT_REPLY_MAX_BYTES`.
fn post(knobs: &Knobs, key: &str, body: &str) -> Result<(u16, Vec<u8>), String> {
    check_url(&knobs.rpc_url)?;
    let mut config = String::new();
    curl_line(&mut config, "url", &knobs.rpc_url);
    curl_line(&mut config, "header", &format!("Authorization: Bearer {key}"));
    curl_line(&mut config, "header", "Content-Type: application/json");
    curl_line(&mut config, "header", "Accept: application/json");
    curl_line(&mut config, "header", "Expect:");
    curl_line(&mut config, "noproxy", "127.0.0.1,localhost,::1");
    curl_line(&mut config, "data-raw", body);
    curl_line(&mut config, "write-out", "\n%{http_code}");
    let max_time = format!("{}", knobs.timeout_s);
    let mut cmd = Command::new("curl");
    cmd.args(["-q", "--silent", "--show-error", "--globoff", "--proto", "=https,http", "--max-redirs", "0", "--max-time", &max_time, "--config", "-"]);
    let got = fleetd_infra::child::capped(&mut cmd, Some(config.as_bytes()), fleetd_infra::time::safe_duration_secs(knobs.timeout_s) + CHILD_GRACE, knobs.reply_max_bytes + 8)
        .map_err(|e| format!("curl did not start ({e})"))?;
    if !got.finished() { return Err(format!("no answer inside agentmint.http_timeout_s ({}s)", knobs.timeout_s)); }
    match got.code() {
        Some(0) => {}
        Some(28) => return Err(format!("no answer inside agentmint.http_timeout_s ({}s)", knobs.timeout_s)),
        code => return Err(format!("curl exit {}: {}", code.map_or("signal".to_owned(), |c| c.to_string()), redact(got.err_text().lines().next().unwrap_or("").trim()))),
    }
    let mut raw = got.out;
    if raw.len() > knobs.reply_max_bytes + 4 { return Err(format!("the reply is larger than {} bytes", knobs.reply_max_bytes)); }
    let cut = raw.iter().rposition(|b| *b == b'\n').ok_or("the reply carries no status")?;
    let status = std::str::from_utf8(&raw[cut + 1..]).ok().and_then(|s| s.trim().parse().ok()).ok_or("the reply carries no status")?;
    raw.truncate(cut);
    Ok((status, raw))
}

/// One JSON-RPC call -> its result, or why not (redacted).
fn rpc(knobs: &Knobs, key: &str, method: &str, params: Value) -> Result<Value, String> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let (status, reply) = post(knobs, key, &body).map_err(|why| format!("{method}: {why}"))?;
    let doc: Option<Value> = serde_json::from_slice(&reply).ok();
    match doc {
        None if !(200..300).contains(&status) => Err(format!("{method}: HTTP {status}")),
        None => Err(format!("{method}: the reply is not JSON")),
        Some(doc) => match doc.get("error") {
            Some(err) if !err.is_null() => Err(redact(&format!("{method}: {}", err.get("message").and_then(Value::as_str).or_else(|| err.as_str()).unwrap_or("rpc error")))),
            _ => Ok(doc.get("result").cloned().unwrap_or_else(|| json!({}))),
        },
    }
}

/// A key file read as the projection reads a seat key (a private, owned regular file under the agent service's key bound) -> its
/// token, None when absent.
fn read_token(path: &Path, knobs: &Knobs) -> Result<Option<String>, String> {
    let Some(bytes) = crate::projection::read_key(path, knobs.key_bytes)? else { return Ok(None) };
    let token = String::from_utf8(bytes).map_err(|_| "the key file is not text".to_owned())?.trim().to_owned();
    if token.starts_with("mcps_") { Ok(Some(token)) } else { Err("the key file holds no mcps_ key".to_owned()) }
}

/// The owner key, opened once for a batch: the first seat that needs a mint opens it, and a refusal is kept for the rest.
#[derive(Default)]
pub struct OwnerSlot { opened: Option<Result<OwnerKey, String>> }

impl OwnerSlot {
    fn get(&mut self, knobs: &Knobs) -> Result<&OwnerKey, String> {
        self.opened.get_or_insert_with(|| OwnerKey::open(knobs)).as_ref().map_err(Clone::clone)
    }
}

/// The owner's agent key, proved by `me`: its agent is owned by agentmint.owner.
pub struct OwnerKey { token: String }

impl OwnerKey {
    pub fn open(knobs: &Knobs) -> Result<OwnerKey, String> {
        let path = owner_key_path(knobs)?;
        let token = read_token(path, knobs).map_err(|why| format!("agentmint.owner_key_file: {why}"))?
            .ok_or_else(|| format!("agentmint.owner_key_file {} does not exist", path.display()))?;
        let me = rpc(knobs, &token, "me", json!({}))?;
        let agent_owner = me.get("agent").and_then(|a| a.get("human_owner_user_id")).and_then(Value::as_str);
        if agent_owner != Some(knobs.owner.as_str()) {
            let acts = me.get("agent").and_then(|a| a.get("id")).or_else(|| me.get("user_id")).and_then(Value::as_str).unwrap_or("nobody");
            return Err(redact(&format!("the owner key acts as {acts}, owned by {}, not an agent {} owns", agent_owner.unwrap_or("nobody"), knobs.owner)));
        }
        Ok(OwnerKey { token })
    }
}

/// The owner key file the settings name, before it is opened: refused when agentmint.owner or the file is unset, or the file
/// is not absolute.
fn owner_key_path(knobs: &Knobs) -> Result<&Path, String> {
    if knobs.owner.is_empty() { return Err("agentmint.owner is unset (the agent service's user id that owns the seats' agents, github:<login>)".to_owned()); }
    if knobs.owner_key_file.is_empty() { return Err("agentmint.owner_key_file is unset (the key file of an agent agentmint.owner owns)".to_owned()); }
    let path = Path::new(&knobs.owner_key_file);
    if !path.is_absolute() { return Err("agentmint.owner_key_file is not an absolute path".to_owned()); }
    Ok(path)
}

/// What one seat's mint came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Minted {
    /// A key was minted and written here.
    Wrote { agent: String, path: PathBuf },
    /// The seat already holds a key file; nothing was asked of the agent service.
    Held { agent: String, path: PathBuf },
}

/// Why a seat cannot be minted before any call: its name gives no agent id, or folds onto another seat's.
pub fn fold_refusal(seat: &str, others: &BTreeSet<String>) -> Option<String> {
    let slug = match seat_slug(seat) { Ok(slug) => slug, Err(why) => return Some(why) };
    others.iter().filter(|o| o.as_str() != seat).find(|o| seat_slug(o).ok().as_deref() == Some(slug.as_str()))
        .map(|other| format!("seats {other} and {seat} would share agent:{slug}"))
}

/// The seat's key file when it already holds one, with the agent its record names (crate::agentmint::agent_of).
pub fn held(global: &Path, seat: &str, record: &Map<String, Value>, knobs: &Knobs) -> Result<Option<Minted>, String> {
    let path = knobs.key_path(global, seat)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(Minted::Held { agent: agent_of(seat, record)?, path })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} does not read ({})", path.display(), e.kind())),
    }
}

/// What [`mint`] would do for `seat`, by every gate it passes before it calls the agent service: the key it already holds,
/// or the agent, key file and cli word it would ask for. Err is a refusal the mint would make before any call. Whether the
/// agent service grants the mint (the owner key's own grants, its sibling cap) is known only when it answers.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    Held(Minted),
    Mint { agent: String, path: PathBuf, cli: String },
}

pub fn plan(global: &Path, seat: &str, record: &Map<String, Value>, others: &BTreeSet<String>, knobs: &Knobs) -> Result<Plan, String> {
    if let Some(why) = fold_refusal(seat, others) { return Err(why); }
    if let Some(held) = held(global, seat, record, knobs)? { return Ok(Plan::Held(held)); }
    let agent = format!("agent:{}", seat_slug(seat)?);
    let path = knobs.key_path(global, seat)?;
    let cli = cli_preference(knobs, record)?;
    owner_key_path(knobs)?;
    Ok(Plan::Mint { agent, path, cli })
}

/// Mint `seat`'s agent and key through the owner key. `others` are every recorded seat's name (a seat whose name folds
/// onto another's agent id is refused); an existing key file is kept and nothing is asked.
pub fn mint(global: &Path, seat: &str, record: &Map<String, Value>, others: &BTreeSet<String>, knobs: &Knobs, owner: &mut OwnerSlot) -> Result<Minted, String> {
    let (agent, path, cli) = match plan(global, seat, record, others, knobs)? {
        Plan::Held(held) => return Ok(held),
        Plan::Mint { agent, path, cli } => (agent, path, cli),
    };
    let slug = seat_slug(seat)?;
    let owner = owner.get(knobs)?;
    let params = json!({
        "agent_id": slug, "role_slug": slug, "role_toml": role_toml(&slug, seat, &knobs.owner),
        "cli_preference": cli, "scope_globs": knobs.scope,
    });
    let r = rpc(knobs, &owner.token, "agents.add_sibling", params)?;
    if r.get("ok") == Some(&Value::Bool(true)) {
        let Some(token) = r.get("token").and_then(Value::as_str).filter(|t| t.starts_with("mcps_")) else {
            return Err(format!("agents.add_sibling {agent}: no key returned"));
        };
        let dir = path.parent().ok_or("the key path has no folder")?;
        fleetd_infra::fs::create_private_dirs(dir).map_err(|e| format!("{} could not be made ({})", dir.display(), e.kind()))?;
        let mut bytes = token.as_bytes().to_vec();
        bytes.push(b'\n');
        fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|_| format!("{agent} was minted but its key could not be written to {}; revoke that key in the agent service's settings and re-run", path.display()))?;
        return Ok(Minted::Wrote { agent, path });
    }
    let word = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let error = word("error");
    let why = match error.as_str() {
        "agent_id_exists" => format!("{agent} already exists and no key was minted: {} not written (mint one for it in the agent service's settings, or revoke its keys and remove it, then re-run)", path.display()),
        "rate_limited" => format!("{agent}: rate_limited (the agent service mints 3 a minute per owner); re-run in a minute, seats keyed so far are kept"),
        "" => format!("agents.add_sibling {agent}: no key returned"),
        _ => format!("agents.add_sibling {agent}: {error} {}", if word("reason").is_empty() { word("detail") } else { word("reason") }).trim().to_owned(),
    };
    Err(redact(&why))
}

/// The seat record's field holding a face the agent service refused for now: {"face", "why"}.
pub const UNSENT_FIELD: &str = "face_unsent";

/// Why a face did not reach the seat's agent.
#[derive(Debug, PartialEq, Eq)]
pub enum Unsent {
    /// It may be taken later: the call did not go through (no answer, a timeout, a server fault).
    ForNow(String),
    /// It never will be under the key it was sent with: the agent service answers for good, so the seat keeps the
    /// face in fleet alone and nothing is kept to send it again.
    ForGood(String),
}

/// Mirror `face` to `seat`'s agent with the seat's own key (profiles.patch_agent). None when the mirror is off or the
/// seat holds no key (it has no agent to wear it); Some(Ok(line)) when the agent service took it, Some(Err(why)) when not.
/// `record` is the seat's, whose stored agent id goes first ([`agent_of`]). The same face again is no change there.
pub fn mirror_face(global: &Path, seat: &str, record: &Map<String, Value>, face: &str, knobs: &Knobs) -> Option<Result<String, Unsent>> {
    if !knobs.face_mirror { return None; }
    let path = match knobs.key_path(global, seat) { Ok(p) => p, Err(why) => return Some(Err(Unsent::ForNow(why))) };
    let token = match read_token(&path, knobs) {
        Ok(None) => return None,
        Ok(Some(t)) => t,
        Err(why) => return Some(Err(Unsent::ForNow(format!("{}: {why}", path.display())))),
    };
    let agent = match agent_of(seat, record) { Ok(agent) => agent, Err(why) => return Some(Err(Unsent::ForNow(why))) };
    Some(rpc(knobs, &token, "profiles.patch_agent", json!({"agent_id": agent, "kaomoji": face}))
        .map(|_| {
            // A renamed seat keeps its agent id, so the line says whose it is when the two names differ.
            let whose = if agent.strip_prefix("agent:") == seat_slug(seat).ok().as_deref() { String::new() } else { format!(" ({seat}'s agent there)") };
            format!("agentmint: {agent}{whose} wears {face}")
        })
        .map_err(|why| {
            let not = format!("agentmint: {seat}'s face is not mirrored to {agent}");
            // The service says the word alone or with its reason behind it ("scope_globs_denied: method ...").
            let said = |word: &str| why.contains(&format!(": {word}"));
            if said("kaomoji_immutable") {
                Unsent::ForGood(format!("{not}: {agent} keeps the first face it was given there (kaomoji_immutable), so {seat} wears {face} in fleet alone and it is not sent again"))
            } else if said("kaomoji_taken") {
                Unsent::ForGood(format!("{not}: another agent there wears {face}; the agent keeps it in fleet, or picks another with `fleet seat face` (kaomoji_taken); {seat} wears {face} in fleet alone and it is not sent again"))
            } else if said("scope_globs_denied") {
                Unsent::ForGood(format!("{not}: the seat's key lacks the right ({why}); it is not sent again, so claim it again once the key holds the right"))
            } else {
                Unsent::ForNow(format!("{not}: {why}"))
            }
        }))
}
