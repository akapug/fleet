//! `fleetd/seats/mcp.py`'s inventory reader: which MCP servers a seat's launch would load, from an EXPLICIT
//! complete inventory or from the standard sources, and the pruning that consumes the MCP-use evidence.
//!
//! strict delivery cannot silently represent plugin or managed inventories, or preserve project/helper trust
//! semantics, so every ambiguous IMPLICIT source REFUSES rather than being read as empty: a project `.mcp.json`
//! with servers, a local scope with servers, a dynamic `headersHelper`, an enabled plugin that carries one. A
//! seat whose own sources carry nothing takes the declared standard inventory (`mcp.standard_inventory`) as a
//! FLOOR; a restriction that empties the inventory never falls back to it (a deny-all is not a fallback).
//!
//! The declared standard set is taken BEFORE any restriction, and `had_raw` is the seat's OWN sources, so the
//! projection tells a seat that carries nothing (no projection) from one whose own servers a restriction
//! emptied (a strict empty projection).

use crate::pytext::truthy;
use crate::recipe::Settings;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// `NAME`: an MCP server name.
pub fn valid_server(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// The restriction keys a settings or `.claude.json` source may carry (`mcp.py:113`).
pub const RESTRICTIONS: [&str; 3] = ["disabledMcpServers", "deniedMcpServers", "allowedMcpServers"];

/// The setting naming a home's declared complete inventory (`mcp.py:107`).
pub const HOME_KEY: &str = "mcp.home_inventories";

/// One document read: `document(path, limit, missing=)`.
///
/// gen3's `regular()` (mcp.py:24-46) opens each parent `O_NOFOLLOW` from `/`, so a link at ANY component refuses;
/// the caller resolves the config home once, never a file or directory underneath it. `read_no_follow` alone
/// follows a parent link, which would read a document out of the home the refusal rules reasoned about.
fn document(path: &Path, limit: u64, missing: bool) -> Result<Map<String, Value>, String> {
    let raw = match confined_read(path, limit) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && missing => return Ok(Map::new()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("MCP document is absent".to_owned())
        }
        // JSON errors can quote credential-bearing source lines. Never forward them.
        Err(_) => return Err("MCP document could not be read".to_owned()),
    };
    let value: Value =
        serde_json::from_slice(&raw).map_err(|_| "MCP document could not be read".to_owned())?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("MCP document is not an object".to_owned()),
    }
}

/// `regular()`: an absolute, `..`-free path read through held directory handles, no component followed.
///
/// The parent is `HeldDirectory` (fleetd-infra's confined reader: each component `O_NOFOLLOW` from `/`) and the
/// final name is `open_read` on it, so a link at any component refuses instead of being followed. The bound is
/// held on the bytes read, as gen3's `stream.read(limit + 1)` does, never only on the size a stat named. A
/// missing name under a held parent reads as absent (gen3's `FileNotFoundError` from `openat`), never as unread.
fn confined_read(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let (parent, name) = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !name.as_bytes().is_empty() => (parent, name),
        _ => return Err(std::io::ErrorKind::InvalidInput.into()),
    };
    let held = fleetd_infra::fs::HeldDirectory::open(parent)?;
    let file = held.open_read(name)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut out = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MCP document exceeds its byte bound",
        ));
    }
    Ok(out)
}

fn setting_words(settings: &dyn Settings, key: &str) -> Vec<String> {
    use crate::recipe::Lookup;
    match settings.setting(key) {
        Lookup::Value(Value::Array(items)) => {
            items.iter().filter_map(|item| item.as_str().map(str::to_owned)).collect()
        }
        Lookup::Value(Value::String(line)) => line.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// The declaration for this seat's config home (`declared_for`, `mcp.py:116-135`), matched by resolved path.
fn declared_for(config_home: Option<&str>, settings: &dyn Settings, global: &Path) -> Option<PathBuf> {
    let spelled = config_home?;
    if spelled.is_empty() {
        return None;
    }
    let mine = std::fs::canonicalize(spelled).unwrap_or_else(|_| PathBuf::from(spelled));
    for word in setting_words(settings, HOME_KEY) {
        // gen3 `rpartition('=')` (mcp.py:131): the SPLIT is unconditional; only the word parts do not read stand aside
        // (`if sep and where and path`), never the word itself.
        // gen3 mcp.py:131 `if sep and where and path and realpath(where) == mine`: a malformed word is SKIPPED and
        // the loop continues to the next one. (A previous read of this as rpartition-and-return was wrong and would
        // drop a valid later entry.)
        let Some((where_, path)) = word.rsplit_once('=') else { continue };
        if where_.is_empty() || path.is_empty() {
            continue;
        }
        let there = std::fs::canonicalize(where_).unwrap_or_else(|_| PathBuf::from(where_));
        if there == mine {
            let path = PathBuf::from(path);
            return Some(if path.is_absolute() { path } else { global.join(path) });
        }
    }
    None
}

/// `(path, source)`: the seat's own `mcp_inventory`, else its config home's declaration, else `(None, None)`.
fn explicit(
    record: &Map<String, Value>,
    config_home: Option<&str>,
    settings: &dyn Settings,
    global: &Path,
) -> (Option<PathBuf>, Option<&'static str>) {
    if let Some(where_) = record.get("mcp_inventory").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return (Some(PathBuf::from(where_)), Some("record"));
    }
    match declared_for(config_home, settings, global) {
        Some(path) => (Some(path), Some("home declaration")),
        None => (None, None),
    }
}

/// The declared standard inventory: its resolved path and its servers.
pub type Declared = (PathBuf, Map<String, Value>);

/// `standard(home)`: the fleet's one declared inventory as `(path, servers)`, or `None` when none is declared (a
/// relative path resolves under the fleet global dir). A declared document that will not read REFUSES: an unreadable
/// standard must not read as "no standard", which is the silently poorer seat the setting exists to prevent. The
/// launch takes it as a floor; `fleet seat add` records its path as a new seat's `mcp_inventory`.
pub fn standard(settings: &dyn Settings, global: &Path, limit: u64) -> Result<Option<Declared>, String> {
    let Some(spelled) = settings.setting("mcp.standard_inventory").text().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(&spelled);
    let path = if path.is_absolute() { path } else { global.join(path) };
    let source = document(&path, limit, false)?;
    let servers = match source.get("mcpServers") {
        Some(Value::Object(map))
            if map.iter().all(|(name, def)| valid_server(name) && def.is_object()) =>
        {
            map.clone()
        }
        _ => return Err("MCP standard inventory has invalid server definitions".to_owned()),
    };
    Ok(Some((path, servers)))
}

/// `home_account(record, limit)` (gen3 `mcp.py:139-149`): the account email the seat's config home is logged into,
/// from its resolved `.claude.json` (`oauthAccount.emailAddress`, lowercased), else None. The home is resolved once,
/// as the inventory read resolves it: the fleet home is a link autoswitch re-points, and the account it names now is
/// the account a start launched now runs on. Only the email is read; no other field leaves this function.
pub fn home_account(record: &Map<String, Value>, limit: u64) -> Result<Option<String>, String> {
    let Some(spelled) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let home = std::fs::canonicalize(spelled).unwrap_or_else(|_| PathBuf::from(spelled));
    let doc = document(&home.join(".claude.json"), limit, true)?;
    let email = doc.get("oauthAccount").and_then(Value::as_object).and_then(|a| a.get("emailAddress")).and_then(Value::as_str);
    Ok(email.map(str::trim).filter(|e| !e.is_empty()).map(str::to_lowercase))
}

/// `_plugin_servers(home, name, limit)`: true when the enabled plugin carries a server of its own; refuses when
/// its install does not read, because unknown is never read as none.
fn plugin_servers(home_dir: &Path, name: &str, limit: u64) -> Result<bool, String> {
    let plugins = std::fs::canonicalize(home_dir.join("plugins")).unwrap_or_else(|_| home_dir.join("plugins"));
    let installed = document(&plugins.join("installed_plugins.json"), limit, true)?;
    let entries = installed.get("plugins").and_then(|p| p.as_object()).and_then(|p| p.get(name)).and_then(Value::as_array);
    let Some(entries) = entries.filter(|e| !e.is_empty()) else {
        return Err(format!(
            "MCP plugin {name} is enabled and its install does not read, so whether it carries a server is UNKNOWN; \
             declare a complete inventory (mcp.home_inventories)"
        ));
    };
    for entry in entries {
        let where_ = entry.get("installPath").and_then(Value::as_str);
        let Some(where_) = where_.filter(|w| Path::new(w).is_absolute() && Path::new(w).is_dir()) else {
            return Err(format!(
                "MCP plugin {name} is enabled and its install folder does not read; declare a complete inventory \
                 (mcp.home_inventories)"
            ));
        };
        let root = std::fs::canonicalize(where_).unwrap_or_else(|_| PathBuf::from(where_));
        let mcp_doc = document(&root.join(".mcp.json"), limit, true)?;
        let carries = match mcp_doc.get("mcpServers") {
            Some(servers) => truthy(servers),
            None => !mcp_doc.is_empty(),
        };
        if carries {
            return Ok(true);
        }
        // gen3 mcp.py:229: the plugin MANIFEST's `mcpServers` carries a server too; the strict launch drops it.
        let manifest = document(&root.join(".claude-plugin").join("plugin.json"), limit, true)?;
        if manifest.get("mcpServers").is_some_and(truthy) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `_restrict(out, sources)`: apply each name-only restriction in place; refuse one that cannot be applied
/// exactly (a command or URL matcher). Returns whether any restriction was declared.
fn restrict(out: &mut Map<String, Value>, sources: &[&Map<String, Value>]) -> Result<bool, String> {
    let mut applied = false;
    let mut allowed: Option<std::collections::BTreeSet<String>> = None;
    for source in sources {
        for key in RESTRICTIONS {
            let Some(listed) = source.get(key) else { continue };
            if listed.is_null() {
                continue;
            }
            applied = true;
            let Some(items) = listed.as_array() else {
                return Err("MCP server restrictions are not a list".to_owned());
            };
            let mut names = std::collections::BTreeSet::new();
            for entry in items {
                match entry {
                    Value::String(name) if key == "disabledMcpServers" => {
                        names.insert(name.clone());
                    }
                    Value::Object(obj) if obj.len() == 1 && obj.get("serverName").is_some_and(Value::is_string) => {
                        names.insert(obj["serverName"].as_str().unwrap_or_default().to_owned());
                    }
                    _ => {
                        return Err(
                            "MCP server restrictions hold an entry this launch cannot apply by name (a command or URL \
                             matcher): declare a complete inventory (mcp.home_inventories)"
                                .to_owned(),
                        )
                    }
                }
            }
            if key == "allowedMcpServers" {
                allowed = Some(match allowed {
                    None => names,
                    Some(seen) => seen.intersection(&names).cloned().collect(),
                });
            } else {
                for gone in &names {
                    out.remove(gone);
                }
            }
        }
    }
    if let Some(allowed) = allowed {
        out.retain(|name, _| allowed.contains(name));
    }
    Ok(applied)
}

/// One seat's inventory read: `(servers, had_raw)`.
#[derive(Debug)]
pub struct Inventory {
    pub servers: Map<String, Value>,
    /// The seat's OWN sources carried something (the projection can then tell "nothing" from "emptied").
    pub had_raw: bool,
}

/// `_inventory(record, cwd, limit, home)`: the servers, or the refusal gen3 would give.
pub fn inventory(
    record: &Map<String, Value>,
    cwd: &Path,
    limit: u64,
    settings: &dyn Settings,
    global: &Path,
) -> Result<Inventory, String> {
    let config_home = record.get("config_home").and_then(Value::as_str);
    let (named, _how) = explicit(record, config_home, settings, global);
    let mut sources: Vec<Map<String, Value>> = Vec::new();
    let mut restricting: Vec<Map<String, Value>> = Vec::new();
    let mut declared: Option<Map<String, Value>> = None;
    let mut named_servers: Option<Map<String, Value>> = None;
    let mut named_source: Option<Map<String, Value>> = None;
    if let Some(path) = &named {
        let source = document(path, limit, false)?;
        let servers = source.get("mcpServers").cloned().unwrap_or(Value::Object(Map::new()));
        let Value::Object(servers) = servers else {
            return Err("MCP inventory has invalid server definitions".to_owned());
        };
        named_servers = Some(servers);
        named_source = Some(source);
    } else {
        declared = standard(settings, global, limit)?.map(|(_, servers)| servers);
        let home = config_home
            .and_then(|h| std::fs::canonicalize(h).ok())
            .or_else(|| config_home.map(PathBuf::from))
            .unwrap_or_default();
        let project_root = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let mut settings_sources = vec![document(&home.join("settings.json"), limit, true)?];
        for leaf in ["settings.json", "settings.local.json"] {
            settings_sources.push(document(&project_root.join(".claude").join(leaf), limit, true)?);
        }
        for source in &settings_sources {
            let plugins = match source.get("enabledPlugins") {
                Some(Value::Object(map)) => map.clone(),
                None | Some(Value::Null) => Map::new(),
                _ => return Err("MCP plugin settings are not an object".to_owned()),
            };
            let mut on: Vec<&String> = plugins.iter().filter(|(_, on)| on.as_bool() == Some(true)).map(|(name, _)| name).collect();
            on.sort();
            for plugin in on {
                if plugin_servers(&home, plugin, limit)? {
                    return Err(format!(
                        "MCP plugin {plugin} carries its own server, which a strict launch drops: declare a complete \
                         inventory for this config home (mcp.home_inventories) or the seat (mcp_inventory)"
                    ));
                }
            }
        }
        let user = document(&home.join(".claude.json"), limit, true)?;
        let project = document(&project_root.join(".mcp.json"), limit, true)?;
        if project.get("mcpServers").is_some_and(truthy) {
            return Err("MCP project scope needs an explicit complete mcp_inventory".to_owned());
        }
        let projects = match user.get("projects") {
            Some(Value::Object(map)) => map.clone(),
            None | Some(Value::Null) => Map::new(),
            _ => return Err("MCP local scopes are not an object".to_owned()),
        };
        let mut seen: Vec<String> = Vec::new();
        let mut locals: Vec<Map<String, Value>> = Vec::new();
        for path in [cwd.to_string_lossy().to_string(), project_root.to_string_lossy().to_string()] {
            if seen.contains(&path) {
                continue;
            }
            seen.push(path.clone());
            match projects.get(&path) {
                Some(Value::Object(local)) => locals.push(local.clone()),
                None | Some(Value::Null) => locals.push(Map::new()),
                _ => return Err("MCP local scope is not an object".to_owned()),
            }
        }
        for local in &locals {
            if local.get("mcpServers").is_some_and(truthy) {
                return Err("MCP local scope needs an explicit complete mcp_inventory".to_owned());
            }
        }
        restricting.extend(locals.iter().cloned());
        restricting.extend(settings_sources.iter().cloned());
        restricting.push(user.clone());
        sources.push(user);
        sources.push(project);
        sources.extend(locals);
    }
    if let Some(named) = named_servers {
        // The explicit inventory restricts from ITS OWN source (`restricting = (source,)`), never the home's.
        // The WHOLE document is the restriction source (its disabled/denied/allowed lists too), as gen3's
        // `restricting = (source,)` reads it.
        if let Some(source) = named_source {
            restricting.push(source);
        }
        sources.insert(0, Map::from_iter([("mcpServers".to_owned(), Value::Object(named))]));
    }
    let mut out: Map<String, Value> = Map::new();
    for source in &sources {
        // gen3 `source.get('mcpServers', {})` (mcp.py:358): an ABSENT key is an empty map, but a present `null` is
        // not a dict and refuses. Reading it as absent would silently take the standard floor for a document that
        // declares no servers at all.
        match source.get("mcpServers") {
            None => {}
            Some(Value::Object(servers)) => {
                if servers.iter().any(|(name, def)| !valid_server(name) || !def.is_object()) {
                    return Err("MCP inventory has invalid server definitions".to_owned());
                }
                for (name, def) in servers {
                    out.insert(name.clone(), def.clone());
                }
            }
            Some(_) => return Err("MCP inventory has invalid server definitions".to_owned()),
        }
    }
    // The declared standard set is the FLOOR, taken BEFORE any restriction: a home's restrictions filter it
    // too, and a restriction that empties the inventory never falls back to it.
    if named.is_none() && out.is_empty() {
        if let Some(declared) = &declared {
            for (name, def) in declared {
                out.insert(name.clone(), def.clone());
            }
        }
    }
    let had_raw = named.is_some() || !out.is_empty();
    let restriction_sources: Vec<&Map<String, Value>> = restricting.iter().collect();
    restrict(&mut out, &restriction_sources)?;
    if named.is_none() && out.values().any(|def| def.get("headersHelper").is_some()) {
        return Err("MCP dynamic headers need an explicit complete mcp_inventory".to_owned());
    }
    Ok(Inventory { servers: out, had_raw })
}
