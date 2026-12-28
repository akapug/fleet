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
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Maximum entries retained in [`MCP_DOC_CACHE`].
const MCP_DOC_CACHE_MAX_ENTRIES: usize = 512;
/// Maximum estimated resident heap bytes retained in [`MCP_DOC_CACHE`] (32 MiB).
const MCP_DOC_CACHE_MAX_BYTES: usize = 32 << 20;
/// Maximum raw document bytes eligible for caching (4 MiB).
const MCP_DOC_CACHE_MAX_ITEM_BYTES: usize = 4 << 20;
/// Racy-clean guard window in nanoseconds (2s): files modified within this window are read fresh
/// and never served from or inserted into [`MCP_DOC_CACHE`].
const MCP_DOC_RACY_NS: i128 = 2_000_000_000;

/// Left as its own stamp on purpose: it carries `mode` and `uid` so the MCP doc cache invalidates
/// on a permission or owner change, which the canonical `FileStamp` does not carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct McpFileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    mode: u32,
    uid: u32,
}

impl McpFileStamp {
/// own-stamp: holds the mcp mode and uid beside the identity
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
                ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
                mode: meta.mode(),
                uid: meta.uid(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                dev: 0,
                ino: 0,
                len: meta.len(),
                mtime_ns: 0,
                ctime_ns: 0,
                mode: 0,
                uid: 0,
            }
        }
    }

    fn settled(&self) -> bool {
        #[cfg(unix)]
        {
            fleetd_infra::time::unix_now_ns()
                .is_some_and(|now| now - self.mtime_ns.max(self.ctime_ns) > MCP_DOC_RACY_NS)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

struct CachedMcpDoc {
    tick: u64,
    stamp: McpFileStamp,
    /// Read past the racy window. An entry read inside it answers [`shown_document`] alone.
    settled: bool,
    read_ns: i128,
    doc: Arc<Map<String, Value>>,
    approx_bytes: usize,
}

#[derive(Default)]
struct McpDocCache {
    tick: u64,
    bytes: usize,
    entries: BTreeMap<PathBuf, CachedMcpDoc>,
}

impl McpDocCache {
    fn remove_path(&mut self, path: &Path) {
        if let Some(old) = self.entries.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn insert(
        &mut self,
        path: PathBuf,
        (stamp, settled): (McpFileStamp, bool),
        doc: Arc<Map<String, Value>>,
        raw_bytes: usize,
    ) {
        if raw_bytes > MCP_DOC_CACHE_MAX_ITEM_BYTES {
            self.remove_path(&path);
            return;
        }
        // Account for parsed serde_json Map overhead (~2x raw JSON bytes) + path + entry metadata.
        let approx_bytes = path
            .as_os_str()
            .len()
            .saturating_add(raw_bytes.saturating_mul(2))
            .saturating_add(128);
        if approx_bytes > MCP_DOC_CACHE_MAX_BYTES {
            self.remove_path(&path);
            return;
        }
        self.remove_path(&path);
        while self.entries.len() >= MCP_DOC_CACHE_MAX_ENTRIES
            || self.bytes.saturating_add(approx_bytes) > MCP_DOC_CACHE_MAX_BYTES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove_path(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.bytes = self.bytes.saturating_add(approx_bytes);
        self.entries.insert(
            path,
            CachedMcpDoc { tick, stamp, settled, read_ns: fleetd_infra::time::unix_now_ns().unwrap_or(0), doc, approx_bytes },
        );
    }
}

static MCP_DOC_CACHE: OnceLock<Mutex<McpDocCache>> = OnceLock::new();

fn mcp_doc_cache() -> &'static Mutex<McpDocCache> {
    MCP_DOC_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![doc_cache_census()]));
        Mutex::new(McpDocCache::default())
    })
}

/// Heap-census reading for `mcp.rs:MCP_DOC_CACHE` (reported via `fleetd_infra::heap::registered`).
pub fn doc_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "seats.mcp.doc_cache",
        "mcp.rs:MCP_DOC_CACHE",
        "stat-keyed confined MCP document cache",
    )
    .bound(MCP_DOC_CACHE_MAX_ENTRIES)
    .bound_bytes(MCP_DOC_CACHE_MAX_BYTES as u64);
    let Some(cache) = MCP_DOC_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.entries(st.entries.len()).bytes(st.bytes as u64))
}

/// Verify via `lstat` (`symlink_metadata`) that `path` is absolute, normal (no `..`/`.`), has
/// zero symlink ancestors from `/`, and ends at a regular non-symlink file, returning
/// `(stamp, settled)`. Any symlink, missing file, non-regular file, or permission error returns
/// `None` so the caller evicts any cached entry and falls through to `confined_read`.
fn confined_settled_stamp(path: &Path) -> Option<(McpFileStamp, bool)> {
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() {
        return None;
    }
    let name = path.file_name()?;
    if name.as_bytes().is_empty() {
        return None;
    }
    let parent = path.parent()?;
    let mut cur = PathBuf::new();
    for comp in parent.components() {
        match comp {
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::Normal(part) => {
                cur.push(part);
                let meta = std::fs::symlink_metadata(&cur).ok()?;
                if !meta.file_type().is_dir() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let stamp = McpFileStamp::from_meta(&meta);
    let settled = stamp.settled();
    Some((stamp, settled))
}

/// `NAME`: an MCP server name.
pub fn valid_server(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

pub const RESTRICTIONS: [&str; 3] = ["disabledMcpServers", "deniedMcpServers", "allowedMcpServers"];

pub const HOME_KEY: &str = "mcp.home_inventories";

/// Strip unrelated Claude Code state (`tipsHistory`, `projects[*].history`, feature-flag caches)
/// from `.claude.json` before caching so 100+ seats' ~300 KiB user files occupy ~0.15 MiB instead
/// of overflowing `MCP_DOC_CACHE`, while preserving every key `mcp.rs` inspects (`mcpServers`,
/// `RESTRICTIONS`, `oauthAccount.emailAddress`, and per-project `mcpServers` + `RESTRICTIONS` or
/// non-object shape errors).
fn project_claude_json(mut map: Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in ["mcpServers", "disabledMcpServers", "deniedMcpServers", "allowedMcpServers"] {
        if let Some(val) = map.remove(key) {
            out.insert(key.to_owned(), val);
        }
    }
    if let Some(oa) = map.remove("oauthAccount") {
        let kept = match oa {
            Value::Object(mut obj) => {
                let mut slim = Map::new();
                if let Some(email) = obj.remove("emailAddress") {
                    slim.insert("emailAddress".to_owned(), email);
                }
                Value::Object(slim)
            }
            other => other,
        };
        out.insert("oauthAccount".to_owned(), kept);
    }
    if let Some(projects) = map.remove("projects") {
        let kept = match projects {
            Value::Object(projs) => {
                let mut slim_projs = Map::new();
                for (proj_key, proj_val) in projs {
                    match proj_val {
                        Value::Object(mut local) => {
                            let mut slim_local = Map::new();
                            for k in ["mcpServers", "disabledMcpServers", "deniedMcpServers", "allowedMcpServers"] {
                                if let Some(v) = local.remove(k) {
                                    slim_local.insert(k.to_owned(), v);
                                }
                            }
                            if !slim_local.is_empty() {
                                slim_projs.insert(proj_key, Value::Object(slim_local));
                            }
                        }
                        Value::Null => {}
                        other => {
                            slim_projs.insert(proj_key, other);
                        }
                    }
                }
                Value::Object(slim_projs)
            }
            other => other,
        };
        out.insert("projects".to_owned(), kept);
    }
    out
}

/// One document read: `document(path, limit, missing=)`.
///
/// Backed by [`MCP_DOC_CACHE`] (racy-clean, stat-keyed, ancestor-symlink-verified, bounded, registered
/// in `fleetd_infra::heap`): warm reads across 100+ seats sharing a config home incur zero disk reads
/// while any symlink, edit, truncation, chmod, or limit violation fails closed through `confined_read_with_meta`.
fn document(path: &Path, limit: u64, missing: bool) -> Result<Arc<Map<String, Value>>, String> {
    read_document(path, limit, missing, false)
}

/// The document at `path` for a page that shows it, from the same held reads, never for a start or a refusal: a read of the last ten minutes answers.
pub fn shown_document(path: &Path, limit: u64) -> Result<Arc<Map<String, Value>>, String> {
    read_document(path, limit, false, true)
}

fn read_document(path: &Path, limit: u64, missing: bool, shown: bool) -> Result<Arc<Map<String, Value>>, String> {
    let pre = confined_settled_stamp(path);
    match pre {
        Some((stamp, settled)) => {
            let recent = |e: &CachedMcpDoc| shown && fleetd_infra::time::unix_now_ns()
                .is_some_and(|now| now - e.read_ns < fleetd_infra::filecache::IDLE.as_nanos() as i128);
            if stamp.len > limit {
                if let Ok(mut c) = mcp_doc_cache().lock() {
                    c.remove_path(path);
                }
            } else if settled || shown {
                if let Ok(mut c) = mcp_doc_cache().lock() {
                    if c.entries.get(path).is_some_and(|e| recent(e) || e.settled && settled && e.stamp == stamp) {
                        c.tick = c.tick.wrapping_add(1);
                        let tick = c.tick;
                        if let Some(entry) = c.entries.get_mut(path) {
                            entry.tick = tick;
                            return Ok(Arc::clone(&entry.doc));
                        }
                    }
                }
            }
        }
        None => {
            if let Ok(mut c) = mcp_doc_cache().lock() {
                c.remove_path(path);
            }
        }
    }

    let (raw, meta) = match confined_read_with_meta(path, limit) {
        Ok(got) => got,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && missing => {
            return Ok(Arc::new(Map::new()));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("MCP document is absent".to_owned())
        }
        // JSON errors can quote credential-bearing source lines. Never forward them.
        Err(_) => return Err("MCP document could not be read".to_owned()),
    };
    let value: Value =
        serde_json::from_slice(&raw).map_err(|_| "MCP document could not be read".to_owned())?;
    let is_claude_json = path.file_name() == Some(std::ffi::OsStr::new(".claude.json"));
    let map = match value {
        Value::Object(map) => if is_claude_json { project_claude_json(map) } else { map },
        _ => return Err("MCP document is not an object".to_owned()),
    };
    let doc = Arc::new(map);
    let post_stamp = McpFileStamp::from_meta(&meta);
    if let Some((_, settled)) = pre.filter(|(stamp, _)| *stamp == post_stamp && post_stamp.len == raw.len() as u64
        && confined_settled_stamp(path).is_some_and(|(now, _)| now == post_stamp)) {
        let cache_bytes = if is_claude_json {
            serde_json::to_vec(&*doc).map_or(raw.len(), |v| v.len())
        } else {
            raw.len()
        };
        if let Ok(mut c) = mcp_doc_cache().lock() {
            c.insert(path.to_path_buf(), (post_stamp, settled), Arc::clone(&doc), cache_bytes);
        }
    }
    Ok(doc)
}

/// `regular()`: an absolute, `..`-free path read through held directory handles, no component followed.
fn confined_read_with_meta(path: &Path, limit: u64) -> std::io::Result<(Vec<u8>, std::fs::Metadata)> {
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
    let meta = file.metadata()?;
    if !meta.is_file() {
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
    Ok((out, meta))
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

fn declared_for(config_home: Option<&str>, settings: &dyn Settings, global: &Path) -> Option<PathBuf> {
    let spelled = config_home?;
    if spelled.is_empty() {
        return None;
    }
    let mine = std::fs::canonicalize(spelled).unwrap_or_else(|_| PathBuf::from(spelled));
    for word in setting_words(settings, HOME_KEY) {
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

pub fn inventory(record: &Map<String, Value>, cwd: &Path, limit: u64, settings: &dyn Settings, global: &Path) -> Result<Inventory, String> {
    read_inventory(record, cwd, limit, settings, global, false)
}

/// [`inventory`] for a page that shows it: the home's own `.claude.json` as [`shown_document`] reads it.
pub fn shown_inventory(record: &Map<String, Value>, cwd: &Path, limit: u64, settings: &dyn Settings, global: &Path) -> Result<Inventory, String> {
    read_inventory(record, cwd, limit, settings, global, true)
}

fn read_inventory(
    record: &Map<String, Value>,
    cwd: &Path,
    limit: u64,
    settings: &dyn Settings,
    global: &Path,
    shown: bool,
) -> Result<Inventory, String> {
    let config_home = record.get("config_home").and_then(Value::as_str);
    let (named, _how) = explicit(record, config_home, settings, global);
    let mut sources: Vec<Arc<Map<String, Value>>> = Vec::new();
    let mut restricting: Vec<Arc<Map<String, Value>>> = Vec::new();
    let mut declared: Option<Map<String, Value>> = None;
    let mut named_servers: Option<Map<String, Value>> = None;
    let mut named_source: Option<Arc<Map<String, Value>>> = None;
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
                Some(Value::Object(map)) => Some(map),
                None | Some(Value::Null) => None,
                _ => return Err("MCP plugin settings are not an object".to_owned()),
            };
            if let Some(plugins) = plugins {
                let mut on: Vec<&String> = plugins
                    .iter()
                    .filter(|(_, on)| on.as_bool() == Some(true))
                    .map(|(name, _)| name)
                    .collect();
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
        }
        let user = read_document(&home.join(".claude.json"), limit, true, shown)?;
        let project = document(&project_root.join(".mcp.json"), limit, true)?;
        if project.get("mcpServers").is_some_and(truthy) {
            return Err("MCP project scope needs an explicit complete mcp_inventory".to_owned());
        }
        let projects = match user.get("projects") {
            Some(Value::Object(map)) => Some(map),
            None | Some(Value::Null) => None,
            _ => return Err("MCP local scopes are not an object".to_owned()),
        };
        let mut seen: Vec<String> = Vec::new();
        let mut locals: Vec<Arc<Map<String, Value>>> = Vec::new();
        for path in [cwd.to_string_lossy().to_string(), project_root.to_string_lossy().to_string()] {
            if seen.contains(&path) {
                continue;
            }
            seen.push(path.clone());
            match projects.and_then(|p| p.get(&path)) {
                Some(Value::Object(local)) => locals.push(Arc::new(local.clone())),
                None | Some(Value::Null) => locals.push(Arc::new(Map::new())),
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
        restricting.push(Arc::clone(&user));
        sources.push(user);
        sources.push(project);
        sources.extend(locals);
    }
    if let Some(named) = named_servers {
        if let Some(source) = named_source {
            restricting.push(source);
        }
        sources.insert(0, Arc::new(Map::from_iter([("mcpServers".to_owned(), Value::Object(named))])));
    }
    let mut out: Map<String, Value> = Map::new();
    for source in &sources {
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
    let restriction_sources: Vec<&Map<String, Value>> = restricting.iter().map(Arc::as_ref).collect();
    restrict(&mut out, &restriction_sources)?;
    if named.is_none() && out.values().any(|def| def.get("headersHelper").is_some()) {
        return Err("MCP dynamic headers need an explicit complete mcp_inventory".to_owned());
    }
    Ok(Inventory { servers: out, had_raw })
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::recipe::Lookup;
    use serde_json::json;
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct EmptySettings;
    impl Settings for EmptySettings {
        fn setting(&self, _key: &str) -> Lookup {
            Lookup::Absent
        }
    }

    #[test]
    fn mcp_inventory_caches_settled_documents_and_fails_closed_on_edit_symlink_and_oversize() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("mcp-doc-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cwd = root.join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();

        // Realistic ~320 KB .claude.json + ~32 KB settings.json (matching live fleet-claude-home).
        let claude_path = home.join(".claude.json");
        let settings_path = home.join("settings.json");
        let pad_claude = "p".repeat(320_000);
        let claude_v1 = json!({
            "oauthAccount": {"emailAddress": "Test@Example.com"},
            "mcpServers": {"alpha": {"command": "alpha-bin"}},
            "padding": pad_claude
        })
        .to_string();
        let pad_settings = "s".repeat(32_000);
        let settings_v1 = json!({
            "disabledMcpServers": [],
            "padding": pad_settings
        })
        .to_string();
        fs::write(&claude_path, &claude_v1).unwrap();
        fs::write(&settings_path, &settings_v1).unwrap();

        let rec = json!({
            "seat": "alpha",
            "harness": "claude-native",
            "config_home": home.to_string_lossy(),
        })
        .as_object()
        .unwrap()
        .clone();
        let limit: u64 = 1 << 20;

        // Advance test clock past MCP_DOC_RACY_NS (2s) so mtime and ctime are settled.
        let settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        // Cold read fills cache.
        let cold = inventory(&rec, &cwd, limit, &EmptySettings, &root).unwrap();
        assert!(cold.servers.contains_key("alpha"));
        assert_eq!(home_account(&rec, limit).unwrap().as_deref(), Some("test@example.com"));

        // 20 warm reads across seats sharing this config home must NOT re-read ~13.4 MB from disk.
        let b0 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        for _ in 0..20 {
            let warm = inventory(&rec, &cwd, limit, &EmptySettings, &root).unwrap();
            assert!(warm.servers.contains_key("alpha"));
            assert_eq!(home_account(&rec, limit).unwrap().as_deref(), Some("test@example.com"));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(b0);
        assert!(
            warm_rchar < 256_000,
            "20 warm mcp::inventory + home_account calls must hit cache (< 256 KB), got {warm_rchar} B"
        );

        // Editing .claude.json invalidates immediately even with fresh mtime.
        drop(settled);
        let claude_v2 = json!({
            "oauthAccount": {"emailAddress": "second@example.com"},
            "mcpServers": {"beta": {"command": "beta-bin"}},
            "padding": pad_claude
        })
        .to_string();
        fs::write(&claude_path, &claude_v2).unwrap();
        let updated = inventory(&rec, &cwd, limit, &EmptySettings, &root).unwrap();
        assert!(updated.servers.contains_key("beta") && !updated.servers.contains_key("alpha"));
        assert_eq!(home_account(&rec, limit).unwrap().as_deref(), Some("second@example.com"));

        // Lowering limit below cached/file size must still fail closed.
        let settled2 = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let _ = inventory(&rec, &cwd, limit, &EmptySettings, &root).unwrap();
        let err_limit = inventory(&rec, &cwd, 1024, &EmptySettings, &root)
            .expect_err("document exceeding limit must fail closed");
        assert!(err_limit.contains("could not be read"), "{err_limit}");
        drop(settled2);

        // Truncating to invalid JSON fails closed.
        fs::write(&claude_path, b"{").unwrap();
        let err_trunc = inventory(&rec, &cwd, limit, &EmptySettings, &root)
            .expect_err("truncated JSON must fail closed");
        assert!(err_trunc.contains("could not be read"), "{err_trunc}");

        // Replacing .claude.json with a symlink must fail closed (never serve cached copy).
        let outside = root.join("outside.json");
        fs::write(&outside, &claude_v2).unwrap();
        fs::write(&claude_path, &claude_v2).unwrap();
        let settled3 = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let _ = inventory(&rec, &cwd, limit, &EmptySettings, &root).unwrap();
        fs::remove_file(&claude_path).unwrap();
        std::os::unix::fs::symlink(&outside, &claude_path).unwrap();
        let err_link = inventory(&rec, &cwd, limit, &EmptySettings, &root)
            .expect_err("symlinked .claude.json must fail closed");
        assert!(err_link.contains("could not be read"), "{err_link}");
        drop(settled3);

        // Replacing a cached ancestor directory with a symlink must also fail closed.
        let nested_dir = root.join("nested");
        let nested_sub = nested_dir.join("sub");
        fs::create_dir_all(&nested_sub).unwrap();
        let nested_inv = nested_sub.join("inv.json");
        fs::write(&nested_inv, r#"{"mcpServers": {"nested": {"command": "n"}}}"#).unwrap();
        let settled4 = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let mut nested_rec = rec.clone();
        nested_rec.insert("mcp_inventory".into(), json!(nested_inv.to_string_lossy()));
        let got_nested = inventory(&nested_rec, &cwd, limit, &EmptySettings, &root).unwrap();
        assert!(got_nested.servers.contains_key("nested"));
        let moved_sub = root.join("moved-sub");
        fs::rename(&nested_sub, &moved_sub).unwrap();
        std::os::unix::fs::symlink(&moved_sub, &nested_sub).unwrap();
        let err_anc = inventory(&nested_rec, &cwd, limit, &EmptySettings, &root)
            .expect_err("ancestor replaced with symlink must fail closed, never serve cached doc");
        assert!(err_anc.contains("could not be read"), "{err_anc}");
        drop(settled4);

        // Heap census registration check.
        let registered = fleetd_infra::heap::registered();
        let reading = registered
            .iter()
            .find(|r| r.owner == "seats.mcp.doc_cache")
            .expect("seats.mcp.doc_cache must be registered in fleetd_infra::heap");
        assert_eq!(reading.bound, Some(MCP_DOC_CACHE_MAX_ENTRIES));
        assert_eq!(reading.bound_bytes, Some(MCP_DOC_CACHE_MAX_BYTES as u64));

        let _ = fs::remove_dir_all(&root);
    }
}
