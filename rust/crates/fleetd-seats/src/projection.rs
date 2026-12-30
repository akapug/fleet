//! `Projection.prepare` (`seats/mcp.py`): the MCP launch effect. It reads a seat's inventory, decides which
//! servers this launch keeps from the MCP-use evidence, publishes the selected set as a private file and answers the
//! start that loads it (`--strict-mcp-config --mcp-config <file>`, appended after the harness's own words).
//!
//! Only the AUTHORIZED launch effect boundary calls this, never a `--print` (`write = false` refuses when there
//! is anything to project): duty 2's `project_mcp`, at every start a Claude seat takes (`fleet seat start|spawn|
//! resume|launch`, `fleet launch`, `fleet seat relaunch` and its queued and lost replays, `fleet restore-launch`).
//! The arguments and the derivation carry no definitions or key values: the selected config is a private file, and
//! the key is read from the seat's own file, never echoed.

use crate::mcp::{self, Inventory};
use crate::mcpuse::{projection_included, Evidence, Usage};
use crate::recipe::{Settings, Start, CLAUDE_NATIVE, CLAUDE_PROXY};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const LAUNCHES_DIR: &str = ".state/mcp-launches";

/// Seats whose header carries the key of another file than `agentmint.key_file`, `<seat>=<filename>` words.
pub const SEAT_KEY_FILES: &str = "mcp.seat_key_files";

pub const CONNECTOR_KEY: &str = "mcp.connector_seats";

/// The action timeout handed to the isolated `project-pages` server, in milliseconds (Playwright MCP's
/// `--timeout-action`, whose own default is 5000). Read from `seats.project_pages_action_ms`; the general `playwright`
/// server of the inventory keeps whatever arguments its inventory defines.
pub const PROJECT_PAGES_ACTION_MS: i64 = 20_000;

/// What the projection decided: the start it hands back, and the derivation a surface may print.
#[derive(Debug, Clone, PartialEq)]
pub struct Projected {
    pub start: Start,
    /// Names only (`mcp: N servers selected of M (status)`, `mcp auth: <source>`), never a definition or a key.
    pub said: Vec<String>,
    /// The selected config to publish (servers only), when a projection ran.
    pub config: Option<Map<String, Value>>,
}

fn setting_text(settings: &dyn Settings, key: &str) -> String {
    settings.setting(key).text().unwrap_or_default()
}

fn setting_words(settings: &dyn Settings, key: &str) -> Vec<String> {
    use crate::recipe::Lookup;
    match settings.setting(key) {
        Lookup::Value(Value::Array(items)) => items.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

pub fn read_key(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let Some(name) = path.file_name().filter(|n| !n.as_bytes().is_empty()) else {
        return Err("MCP seat key path is not confined".to_owned());
    };
    let Some(parent) = path.parent() else {
        return Err("MCP seat key path is not confined".to_owned());
    };
    let held = match fleetd_infra::fs::HeldDirectory::open(parent) {
        Ok(held) => held,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("MCP seat key could not be read safely".to_owned()),
    };
    let file = match held.open_read(name) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("MCP seat key could not be read safely".to_owned()),
    };
    let meta = file.metadata().map_err(|_| "MCP seat key could not be read safely".to_owned())?;
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() || crate::home::effective_uid() != Some(meta.uid()) || meta.mode() & 0o077 != 0 {
        return Err("MCP seat key is not a private owned regular file".to_owned());
    }
    let mut raw = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|_| "MCP seat key could not be read safely".to_owned())?;
    if raw.len() as u64 > limit {
        return Err("MCP seat key exceeds its byte bound".to_owned());
    }
    let text = String::from_utf8(raw).map_err(|_| "MCP seat key could not be read safely".to_owned())?;
    let key = text.trim();
    if key.is_empty() || key.bytes().any(|c| c.is_ascii_whitespace() || !(33..=126).contains(&c)) {
        return Err("MCP seat key is not one nonempty header value".to_owned());
    }
    Ok(Some(key.as_bytes().to_vec()))
}

pub fn connectors(record: &Map<String, Value>, settings: &dyn Settings, limit: u64) -> Result<(bool, Option<String>), String> {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or_default();
    let mut wanted: Option<String> = None;
    for word in setting_words(settings, CONNECTOR_KEY) {
        let (owner, account) = word.split_once('=').unwrap_or((word.as_str(), ""));
        if !word.contains('=') || !crate::fold::valid_name(owner) || !account.contains('@') {
            return Err(format!("MCP connector grant must be seat=<account email> words ({CONNECTOR_KEY})"));
        }
        if owner == seat {
            wanted = Some(account.trim().to_lowercase());
        }
    }
    let Some(wanted) = wanted else { return Ok((false, None)) };
    match mcp::home_account(record, limit) {
        Err(why) => Ok((false, Some(format!(
            "claude.ai connectors (Gmail) unavailable: the account its config home is on does not read ({why}), so this start stays strict"
        )))),
        Ok(Some(actual)) if actual == wanted => Ok((true, Some(format!(
            "claude.ai connectors load (Gmail): baseload is {wanted}, as {CONNECTOR_KEY} grants this seat"
        )))),
        Ok(actual) => Ok((false, Some(format!(
            "Gmail unavailable: baseload is not {wanted} (the config home is on {}), so this start stays strict and loads no claude.ai connector",
            actual.as_deref().unwrap_or("no readable account")
        )))),
    }
}

/// The projection's decision for one start of one record: with `write`, the selected set is published under
/// `<global>/${LAUNCHES_DIR}/<seat>/` (`servers.json` and its names-only `derivation.json`) and the start names it.
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    record: &Map<String, Value>,
    start: Start,
    cwd: &Path,
    settings: &dyn Settings,
    global: &Path,
    usage: &mut Usage,
    now: f64,
    write: bool,
) -> Result<Projected, String> {
    project(record, start, cwd, settings, global, Some((usage, now)), write)
}

/// The names a headless helper takes from its seat's inventory.
pub const HELPER_SERVERS_KEY: &str = "mcp.helper_servers";

pub(crate) fn prepare_helper(record: &Map<String, Value>, start: Start, cwd: &Path, settings: &dyn Settings, global: &Path) -> Result<Projected, String> {
    project(record, start, cwd, settings, global, None, true)
}

/// `used`: the seat's MCP-use evidence and its time, for a seat's own start; None for a helper's ([`prepare_helper`]).
#[allow(clippy::too_many_arguments)]
fn project(
    record: &Map<String, Value>,
    start: Start,
    cwd: &Path,
    settings: &dyn Settings,
    global: &Path,
    used: Option<(&mut Usage, f64)>,
    write: bool,
) -> Result<Projected, String> {
    let helper = used.is_none();
    let listed = if helper { setting_words(settings, HELPER_SERVERS_KEY) } else { Vec::new() };
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or_default();
    if harness != CLAUDE_NATIVE && harness != CLAUDE_PROXY {
        return Ok(Projected { start, said: Vec::new(), config: None });
    }
    let limit: u64 = 1 << 20;
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or_default();
    if !crate::fold::valid_name(seat) {
        return Err("MCP seat identity is invalid".to_owned());
    }
    let Inventory { servers, had_raw } = mcp::inventory(record, cwd, limit, settings, global)?;
    // A helper loads no account's connectors: it starts strict.
    let (load, connector_line) = if helper { (false, None) } else { connectors(record, settings, limit)? };
    let mut keep: Vec<String> = Vec::new();
    for item in setting_words(settings, "mcp.keep_servers") {
        let Some((owner, server)) = item.split_once('=') else {
            return Err("MCP keep override must be seat=server".to_owned());
        };
        if !crate::fold::valid_name(owner) || !mcp::valid_server(server) {
            return Err("MCP keep override must be seat=server".to_owned());
        }
        if owner == seat {
            keep.push(server.to_owned());
        }
    }
    for name in &keep {
        if !servers.contains_key(name) {
            return Err("MCP keep override names an unavailable server".to_owned());
        }
    }
    let filename = |leaf: &str| !leaf.is_empty() && !leaf.contains('/') && leaf != "." && leaf != "..";
    // Every word is held to its shape, as `mcp.keep_servers` words are.
    let mut named_key: Option<String> = None;
    for item in setting_words(settings, SEAT_KEY_FILES) {
        let word = item.split_once('=').filter(|(owner, leaf)| crate::fold::valid_name(owner) && filename(leaf));
        let Some((owner, leaf)) = word else {
            return Err("MCP seat key file must be seat=filename".to_owned());
        };
        if owner == seat && named_key.replace(leaf.to_owned()).is_some_and(|other| other != leaf) {
            return Err(format!("{SEAT_KEY_FILES} names two key files for {seat}"));
        }
    }
    let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
    // The project's browser is a process, so a helper gets none.
    let project_pages = if helper {
        Vec::new()
    } else {
        fleetd_infra::startmode::project_pages_for(&setting_words(settings, fleetd_infra::startmode::PROJECT_PAGES_KEY), project)?
    };
    if !project_pages.is_empty() && servers.contains_key(fleetd_infra::startmode::PROJECT_PAGES_SERVER) {
        return Err(format!("MCP inventory already defines reserved server {:?}", fleetd_infra::startmode::PROJECT_PAGES_SERVER));
    }
    let none_for_a_helper = helper && !listed.iter().any(|name| servers.contains_key(name));
    if none_for_a_helper || (servers.is_empty() && !had_raw && project_pages.is_empty() && (load || connector_line.is_none())) {
        return Ok(Projected { start, said: Vec::new(), config: None });
    }
    if !write {
        return Err("MCP launch projection needs preparation; --no-install writes nothing".to_owned());
    }
    for word in &start.argv {
        if word == "--mcp-config" || word.starts_with("--mcp-config=") || word == "--strict-mcp-config" {
            return Err("MCP launch already supplies a config; refusing ambiguous composition".to_owned());
        }
    }
    let days = 14.0_f64;
    let used: Option<(Evidence, f64)> = used.map(|(usage, now)| (usage.evidence(seat, now, days), now));
    let mut included: Vec<String> = match &used {
        Some((evidence, _)) => projection_included(&servers.keys().cloned().collect::<Vec<_>>(), evidence, &keep)?,
        None => servers.keys().filter(|name| listed.contains(name)).cloned().collect(),
    };
    let selected: Map<String, Value> =
        included.iter().filter_map(|name| servers.get(name).map(|def| (name.clone(), def.clone()))).collect();
    let mut said = vec![format!(
        "mcp: {} servers selected of {} ({})",
        selected.len(),
        servers.len(),
        used.as_ref().map_or("listed for a helper", |(evidence, _)| evidence.status)
    )];
    let header = setting_text(settings, "mcp.seat_header_server");
    if !header.is_empty() && !mcp::valid_server(&header) {
        return Err("MCP seat header target is not a server name".to_owned());
    }
    let mut selected = selected;
    if !project_pages.is_empty() {
        let action_ms = PROJECT_PAGES_ACTION_MS;
        // The doc says 0 keeps Playwright MCP's own bound, so 0 leaves the flag out rather than handing it 0.
        let mut args: Vec<Value> = vec![
            "-y".into(),
            "@playwright/mcp@latest".into(),
            "--headless".into(),
            "--isolated".into(),
            "--allowed-origins".into(),
            project_pages.join(";").into(),
        ];
        if action_ms > 0 {
            args.extend(["--timeout-action".into(), action_ms.to_string().into()]);
        }
        selected.insert(
            fleetd_infra::startmode::PROJECT_PAGES_SERVER.to_owned(),
            serde_json::json!({"command": "npx", "args": args}),
        );
        included.push(fleetd_infra::startmode::PROJECT_PAGES_SERVER.to_owned());
        included.sort();
        said.push(format!("mcp project-pages: {}", project_pages.join(";")));
    }
    let mut auth = "not-selected";
    // With no target named, a seat's own start refuses a key it cannot send; a helper just has no header.
    if (header.is_empty() && !helper) || selected.contains_key(&header) {
        let leaf = named_key.clone().unwrap_or_else(|| setting_text(settings, "agentmint.key_file"));
        if !filename(&leaf) {
            return Err("MCP seat key name is not a filename".to_owned());
        }
        /// Maximum size in bytes of a seat MCP key file.
        const MCP_KEY_BYTES: u64 = 8192;
        match read_key(&global.join("seats").join(seat).join(&leaf), MCP_KEY_BYTES)? {
            // A file named for this seat that is not there never turns into another credential.
            None if named_key.is_some() => return Err(format!("MCP seat key file {leaf}, which {SEAT_KEY_FILES} names for {seat}, is not there")),
            None => auth = "shared",
            Some(key) => {
                // A key with no target would be silently dropped; a key on a target this launch does not send is
                // the seat's own credential going nowhere. Both refuse rather than write a projection that lies.
                if header.is_empty() {
                    return Err("MCP seat key is present but mcp.seat_header_server is unset".to_owned());
                }
                let definition = selected
                    .get_mut(&header)
                    .ok_or_else(|| "MCP seat header target is not in the selected inventory".to_owned())?;
                let Some(definition) = definition.as_object_mut() else {
                    return Err("MCP server definition is not an object".to_owned());
                };
                let kind = definition.get("type").and_then(Value::as_str);
                if !matches!(kind, Some("http") | Some("sse")) || !definition.get("url").is_some_and(Value::is_string) {
                    return Err("MCP seat Authorization requires an HTTP or SSE server".to_owned());
                }
                if definition.contains_key("headersHelper") {
                    return Err("MCP dynamic headers conflict with seat Authorization".to_owned());
                }
                let headers = match definition.get("headers") {
                    None => Map::new(),
                    Some(Value::Object(headers)) => headers.clone(),
                    Some(_) => return Err("MCP server headers are not an object".to_owned()),
                };
                let mut headers: Map<String, Value> = headers
                    .into_iter()
                    .filter(|(name, _)| !name.eq_ignore_ascii_case("authorization"))
                    .collect();
                let value = String::from_utf8(key)
                    .map_err(|_| "MCP seat key is not one nonempty header value".to_owned())?;
                headers.insert("Authorization".to_owned(), Value::String(format!("Bearer {value}")));
                definition.insert("headers".to_owned(), Value::Object(headers));
                auth = "seat-file";
            }
        }
    }
    said.push(format!("mcp auth: {auth}"));
    said.extend(connector_line.clone());
    let directory = global.join(LAUNCHES_DIR).join(seat);
    crate::home::create_private_dir(&directory).map_err(|err| format!("MCP state folder: {err}"))?;
    if let Some((evidence, now)) = &used {
        let omitted: Vec<&String> = servers.keys().filter(|name| !included.contains(*name)).collect();
        let uses: Map<String, Value> = evidence.uses.iter()
            .map(|(name, used)| (name.clone(), serde_json::json!({"last_use": used.last_use, "observed_calls": used.observed_calls})))
            .collect();
        let derivation = serde_json::json!({
            "v": 1, "seat": seat, "at": now, "window_days": days, "cutoff": now - days * 86_400.0,
            "evidence": {"status": evidence.status, "reason": evidence.reason, "coverage_since": evidence.coverage_since, "uses": uses},
            "overrides": keep, "included": included, "omitted": omitted, "seat_header": auth,
            "strict": !load, "connectors": connector_line,
        });
        publish(&directory, "derivation.json", &derivation)?;
    }
    let file = if helper { "helper-servers.json" } else { "servers.json" };
    let path = publish(&directory, file, &serde_json::json!({"mcpServers": selected}))?;
    let mut projected = start;
    if !project_pages.is_empty() {
        allow_pages(&mut projected);
    }
    if helper {
        // A helper's order is its argv's last word and stays last ([`Start::order_second`] takes it from there), so
        // these go ahead of it, the file in one `=` word: the flag takes a list and would take the order too.
        let at = projected.argv.len() - usize::from(projected.first_turn.is_some() && !projected.argv.is_empty());
        let words = ["--strict-mcp-config".to_owned(), format!("--mcp-config={}", path.to_string_lossy())];
        projected.argv.splice(at..at, words);
    } else {
        if !load {
            projected.argv.push("--strict-mcp-config".to_owned());
        }
        projected.argv.push("--mcp-config".to_owned());
        projected.argv.push(path.to_string_lossy().into_owned());
    }
    Ok(Projected { start: projected, said, config: Some(selected) })
}

/// The browser's tools as the last rules of fleet's own list, ahead of the mode as [`crate::duty::start_args::claude_args`] writes them.
fn allow_pages(start: &mut Start) {
    use crate::duty::start_args::{ALLOW_FLAGS, PERMISSION_FLAG};
    use fleetd_infra::startmode::{DONT_ASK, PROJECT_PAGES_TOOLS};
    let Some(at) = start.argv.windows(2).position(|w| w[0] == PERMISSION_FLAG && w[1] == DONT_ASK).filter(|_| start.own_rules) else { return };
    let list = start.argv[..at].iter().rposition(|w| w == ALLOW_FLAGS[0]);
    let said = &start.argv[list.unwrap_or(at)..at];
    let flag = list.is_none().then_some(ALLOW_FLAGS[0]);
    let more: Vec<String> = flag.into_iter().chain(PROJECT_PAGES_TOOLS.into_iter().filter(|t| !said.iter().any(|w| w == t))).map(str::to_owned).collect();
    start.argv.splice(at..at, more);
}

/// One private file of a projection (`publish`: written beside it, then replaced), in a private folder.
pub fn publish(directory: &Path, name: &str, value: &Value) -> Result<PathBuf, String> {
    crate::home::create_private_dir(directory).map_err(|err| err.to_string())?;
    let mut body = serde_json::to_vec(value).map_err(|_| "MCP config does not encode".to_owned())?;
    body.push(b'\n');
    let path = directory.join(name);
    fleetd_infra::fs::replace_atomic(&path, &body, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|err| format!("MCP config could not be published: {err}"))?;
    Ok(path)
}
