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

/// The private folder under the fleet global dir each seat's projection is published in, `<this>/<seat>/` (gen3
/// `mcp.py` `Projection.prepare`); the sandbox binds the same folder read-only (`recipe::try_build_bwrap_argv`).
pub const LAUNCHES_DIR: &str = ".state/mcp-launches";

/// Per-seat claude.ai connector grants, `<seat>=<account email>` words (gen3 `mcp.py` `CONNECTOR_KEY`).
pub const CONNECTOR_KEY: &str = "mcp.connector_seats";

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

/// `read_key(path, limit)` (`mcp.py:68-84`): the seat's header key. A MISSING file is `Ok(None)` (the shared
/// fallback is then allowed); an invalid or unreadable key REFUSES, because "I could not read it" is not "there
/// is none". The file is opened like gen3's `regular(private=True)`: no component followed, a regular file, and
/// owned by this user with no group/other bit. The bytes are UTF-8, stripped, and must be ONE header value (no
/// whitespace or control byte, only printable ASCII) — a key with a newline would otherwise splice a header.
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
        // A component that is simply not there is gen3's `FileNotFoundError`: known absence, so the shared header
        // may stand in. Anything else (a link, a non-directory, no permission) is a refusal.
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

/// `connectors(record, home, limit)` (gen3 `mcp.py:152-182`): whether this start lets Claude Code load the account's
/// claude.ai connectors, and the line saying so. A strict launch loads no claude.ai connector at all, so a seat granted
/// one in `mcp.connector_seats` starts without `--strict-mcp-config`, and then only while its config home is logged into
/// the granted account: the connector's name is the same on every account, so a grant by name alone would hand the seat
/// whichever mailbox the baseload holds. A seat with no grant gets `(false, None)` and starts strict.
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
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or_default();
    if harness != CLAUDE_NATIVE && harness != CLAUDE_PROXY {
        return Ok(Projected { start, said: Vec::new(), config: None });
    }
    let limit = settings.setting("mcp.document_bytes").value().and_then(Value::as_i64).unwrap_or(1 << 20) as u64;
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or_default();
    // gen3 `valid_name(seat) and seat not in ('.', '..')` (mcp.py:440): `record::valid_name` refuses both dot names
    // itself and bars a `/`; the length bound matters because `seat` names the published directory under the state root.
    if !crate::fold::valid_name(seat) {
        return Err("MCP seat identity is invalid".to_owned());
    }
    let Inventory { servers, had_raw } = mcp::inventory(record, cwd, limit, settings, global)?;
    let (load, connector_line) = connectors(record, settings, limit)?;
    let mut keep: Vec<String> = Vec::new();
    for item in setting_words(settings, "mcp.keep_servers") {
        let Some((owner, server)) = item.split_once('=') else {
            return Err("MCP keep override must be seat=server".to_owned());
        };
        // gen3 `valid_name(owner) and NAME.fullmatch(server)` (mcp.py:445-448): the OWNER is a seat name too. A
        // word for another seat is validated, not skipped — a malformed word is a malformed setting.
        if !crate::fold::valid_name(owner) || !mcp::valid_server(server) {
            return Err("MCP keep override must be seat=server".to_owned());
        }
        if owner == seat {
            keep.push(server.to_owned());
        }
    }
    // BEFORE the nothing-to-project return (gen3 mcp.py:451-452 vs 457): a word naming a server this seat does not
    // have is a refusal even on a seat that carries nothing, while an empty-but-well-formed list is not. Checking it
    // only after the return would let `me=absent` pass silently on an empty inventory.
    for name in &keep {
        if !servers.contains_key(name) {
            return Err("MCP keep override names an unavailable server".to_owned());
        }
    }
    // Nothing to project (gen3 mcp.py:457 `if not servers and not had_raw and (load or said is None)`). The
    // standard setting itself is not part of the condition: a standard that reads empty (or a restriction that
    // emptied it) leaves `servers` empty with `had_raw` false, so the start is unchanged. A granted seat OFF its
    // account still projects (strict and empty), or its unflagged start would load whichever account's connectors the
    // baseload holds.
    if servers.is_empty() && !had_raw && (load || connector_line.is_none()) {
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
    let days = settings.setting("mcp.use_window_days").value().and_then(Value::as_f64).unwrap_or(14.0);
    let evidence: Evidence = usage.evidence(seat, now, days);
    let inventory: Vec<String> = servers.keys().cloned().collect();
    let included = projection_included(&inventory, &evidence, &keep)?;
    let selected: Map<String, Value> =
        included.iter().filter_map(|name| servers.get(name).map(|def| (name.clone(), def.clone()))).collect();
    let mut said = vec![format!(
        "mcp: {} servers selected of {} ({})",
        selected.len(),
        servers.len(),
        evidence.status
    )];
    // The seat header target, when it is selected (or when no target is configured) (`mcp.py:472-489`).
    let header = setting_text(settings, "mcp.seat_header_server");
    if !header.is_empty() && !mcp::valid_server(&header) {
        return Err("MCP seat header target is not a server name".to_owned());
    }
    let mut selected = selected;
    let mut auth = "not-selected";
    if header.is_empty() || selected.contains_key(&header) {
        let leaf = setting_text(settings, "agentmint.key_file");
        if leaf.is_empty() || leaf.contains('/') || leaf == "." || leaf == ".." {
            return Err("MCP seat key name is not a filename".to_owned());
        }
        let key_bytes = settings.setting("mcp.key_bytes").value().and_then(Value::as_i64).unwrap_or(8192) as u64;
        match read_key(&global.join("seats").join(seat).join(&leaf), key_bytes)? {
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
    // The private state folder, then the names-only derivation and the selected set (gen3 mcp.py:490-495). Nothing
    // here carries a definition or a key but `servers.json` itself, which is 0600 in a 0700 folder.
    let directory = global.join(LAUNCHES_DIR).join(seat);
    crate::home::create_private_dir(&directory).map_err(|err| format!("MCP state folder: {err}"))?;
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
    let path = publish(&directory, "servers.json", &serde_json::json!({"mcpServers": selected}))?;
    // APPENDED as harness arguments, never inserted at argv[0] (gen3 mcp.py:497 `argv=(*start.argv, *strict,
    // '--mcp-config', str(...))`): argv[0] is the harness PROGRAM, so an insert would hand the shell
    // `--strict-mcp-config claude ...` and nothing would start. `--mcp-config` takes every word after it, so it
    // goes LAST. A granted seat on its account drops only the strict word: the harness then loads its claude.ai
    // connectors beside this file's servers.
    let mut projected = start;
    if !load {
        projected.argv.push("--strict-mcp-config".to_owned());
    }
    projected.argv.push("--mcp-config".to_owned());
    projected.argv.push(path.to_string_lossy().into_owned());
    Ok(Projected { start: projected, said, config: Some(selected) })
}

/// One private file of a projection (`publish`: written beside it, then replaced), in a private folder.
pub fn publish(directory: &Path, name: &str, value: &Value) -> Result<PathBuf, String> {
    crate::home::create_private_dir(directory).map_err(|err| err.to_string())?;
    let mut body = serde_json::to_vec(value).map_err(|_| "MCP config does not encode".to_owned())?;
    body.push(b'\n');
    let path = directory.join(name);
    // gen3's `publish` (mcp.py:413-424): mkstemp (0600 at creation), fsync, `os.replace`, then the parent sync.
    // `replace_atomic` writes a fresh inode mode 0600 AT OPEN, fsyncs it, renames and fsyncs the parent; a
    // write-then-rename by hand would leave the temp at the umask's mode and un-fsynced.
    fleetd_infra::fs::replace_atomic(&path, &body, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|err| format!("MCP config could not be published: {err}"))?;
    Ok(path)
}
