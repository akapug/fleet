//! What the disk step never takes, whatever a class's paths say: a place a setting names as a record, a folder nobody knows as
//! a tool's cache, and old scratch that holds work.
//!
//! A RECORD IS KNOWN BY THE SETTING THAT NAMES IT (plus built-in durable record folders such as `worktree-retirement`).
//! Worktree retirement intents lie under a folder called a cache, so a cache root declared there would have taken them.
//! Every text setting of both catalogs whose name says a folder or file (`_dir`, `_path`, `_file`, `_ledger`...) and a
//! record ([`DURABLE_SETTING_WORDS`]: intent, journal, custody...) names one, so a setting added later is read without a
//! word here. Its shipped value counts beside the one set now: moving a journal does not free the old one. An absolute
//! value keeps that path, everything under it and every folder above it; a name or a relative path keeps wherever it is
//! found, since the root it hangs from differs by user and by verb.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use fleetd_store::settings::{catalog::Catalog, products::Product};

use crate::settings::Settings;

/// How a setting that names a folder or a file ends.
const PLACE_ENDS: [&str; 8] = ["dir", "path", "file", "root", "home", "store", "ledger", "journal"];
/// Words that make a setting's name the name of a durable record.
const DURABLE_SETTING_WORDS: [&str; 10] = [
    "intent", "journal", "custody", "ledger", "receipt", "evidence", "record", "outcome", "history", "verdict",
];
/// Built-in durable record directory names (inlined constants, always protected from cache GC).
const BUILT_IN_RECORD_DIRS: &[&str] = &["worktree-retirement"];
/// The first bytes of a CACHEDIR.TAG (the Cache Directory Tagging Specification): the tool that made the folder says it is a cache.
const CACHE_TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// The places the settings name as records, each with its setting.
#[derive(Debug, Default)]
pub struct Records {
    absolute: Vec<(PathBuf, String)>,
    /// Relative ones, by their last component.
    tails: HashMap<OsString, Vec<(PathBuf, String)>>,
}

impl Records {
    /// Err when a settings file will not read: a record nobody could name is never taken for a cache.
    pub fn read(settings: &Settings, global_dir: Option<&Path>) -> Result<Records, String> {
        if let Some(why) = settings.broken() {
            return Err(format!("the fleet's settings.json {why}"));
        }
        let names = |key: &str| {
            let end = key.rsplit(['.', '_']).next().unwrap_or_default();
            PLACE_ENDS.contains(&end) && DURABLE_SETTING_WORDS.iter().any(|w| key.contains(w))
        };
        let mut out = Records::default();
        for name in BUILT_IN_RECORD_DIRS {
            out.add_dir(name, name);
        }
        let fleet = Catalog::shipped_fleet_arc();
        for (key, entry) in fleet.keys.iter().filter(|(k, _)| names(k)) {
            out.add(key, entry.get("default").and_then(|v| v.as_str()), global_dir);
            out.add(key, settings.value(key).as_str(), global_dir);
        }
        let fab = Catalog::shipped_fab();
        let keys: Vec<String> = fab.keys.keys().filter(|k| names(k)).cloned().collect();
        let product = match global_dir.map(crate::estate_roots) {
            Some((fleet_global, _, fab_global)) if !fab_global.as_os_str().is_empty() => {
                let file = fab_global.join("settings.json");
                match fleetd_infra::fs::read_regular(&file) {
                    Ok(bytes) => {
                        fleetd_infra::json::decode::<serde_json::Value>(&bytes).map_err(|e| format!("{}: {e}", file.display()))?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("{}: {}", file.display(), crate::py_exc_name(&e))),
                }
                fab_global.parent().map(|home| Product::fab(home, Some(&fleet_global), fab.clone()))
            }
            _ => None,
        };
        for key in keys {
            out.add(&key, fab.default_of(&key).and_then(|v| v.as_str()), global_dir);
            if let Some((set, _)) = product.as_ref().and_then(|p| p.lookup(&key, None)) {
                out.add(&key, set.as_str(), global_dir);
            }
        }
        Ok(out)
    }

    fn add_dir(&mut self, label: &str, name: &str) {
        self.tails.entry(OsString::from(name)).or_default().push((PathBuf::from(name), label.to_owned()));
    }

    fn add(&mut self, key: &str, value: Option<&str>, global_dir: Option<&Path>) {
        let Some(raw) = value.map(str::trim).filter(|v| !v.is_empty()) else { return };
        let rooted = match (raw.strip_prefix("{global}/"), global_dir) {
            (Some(rest), Some(global)) => Some(global.join(rest)),
            _ if raw.starts_with('/') || raw.starts_with('~') => Some(crate::gc_retain::expand_user(raw)),
            _ => None,
        };
        if let Some(path) = rooted {
            self.absolute.push((crate::prune::lenient_realpath(&path), key.to_owned()));
            return;
        }
        // Another root's placeholder: what follows it is the part every user has.
        let tail = Path::new(raw.rsplit_once("}/").map_or(raw, |(_, rest)| rest));
        let folder = ["dir", "root", "home", "store"].iter().any(|end| key.ends_with(end));
        // `fleet`, the value of a setting that ends in _ledger, is a ledger's name and no file's.
        if !folder && tail.components().count() == 1 && tail.extension().is_none() {
            return;
        }
        if let Some(last) = tail.file_name() {
            self.tails.entry(last.to_owned()).or_default().push((tail.to_path_buf(), key.to_owned()));
        }
    }

    /// The setting that names `unit` a record, or a folder above it, or a path below it.
    pub fn over(&self, unit: &Path) -> Option<&str> {
        self.absolute.iter().find(|(p, _)| p.starts_with(unit) || unit.starts_with(p)).map(|(_, key)| key.as_str())
            .or_else(|| unit.ancestors().find_map(|p| self.at(p)))
    }

    /// The setting whose relative value ends `path`: asked of each node of a tree on its walk.
    pub fn at(&self, path: &Path) -> Option<&str> {
        self.tails.get(path.file_name()?)?.iter().find(|(tail, _)| path.ends_with(tail)).map(|(_, key)| key.as_str())
    }
}

/// Whether `unit`, a child of a declared cache root, is a tool's cache: it or the root ends in a name of
/// `disk.class.tool_caches.tools`, or it carries a CACHEDIR.TAG itself. The root's own tag says nothing of what lies in it
/// (backup tools tag a user's whole cache folder), nor does lying under a folder called a cache.
pub fn tool_cache(tools: &[String], unit: &Path) -> bool {
    let named = [Some(unit), unit.parent()].into_iter().flatten().any(|p| tools.iter().any(|t| !t.trim().is_empty() && p.ends_with(t.trim())));
    named || fleetd_infra::fs::read_no_follow(&unit.join("CACHEDIR.TAG"), 4096, false).is_ok_and(|(b, _)| b.starts_with(CACHE_TAG))
}

/// Whether one node of old scratch is work: git data (the trash reap's own three names), or a file whose name ends in
/// one of the fleet-estate work suffixes.
pub fn is_work<S: AsRef<str>>(path: &Path, dir: bool, ends: &[S]) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let lower = name.to_lowercase();
    name == ".git" || (!dir && (name == "HEAD" || name == "packed-refs" || ends.iter().any(|e| {
        let s = e.as_ref().trim();
        !s.is_empty() && lower.ends_with(&s.to_lowercase())
    })))
}
