//! Stat-keyed caches for the capacity publisher: settled fact files (`FactsFileCache`), the producer's held
//! `even-pace.json` record (`HeldPaceCache`), and per-tick `settings.json` deduplication (`SettingsDedup`).

use crate::settings::Settings;
use serde_json::Value;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const FACTS_FILE_CACHE_MAX: usize = 32;
pub(super) type RecordStamp = (u64, u64, u64, i64, i64, i64, i64);
type PrivateStamp = (u64, u64, u64, i64, i64, i64, i64, u32, u64);
type CachedJsonEntry = (PathBuf, u64, RecordStamp, Arc<Value>);
type CachedStatedEntry = (PathBuf, RecordStamp, Vec<crate::stated::Reading>);
type CachedCodexPolicyEntry = (PathBuf, Option<PrivateStamp>, Option<PrivateStamp>, super::Withdrawn);
pub(super) type HeldMeta = (f64, Option<f64>, Option<f64>);
type HeldRecord = (PathBuf, RecordStamp, HeldMeta, Arc<Value>);

fn wall_now_s() -> f64 {
    fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9)
}

fn record_stat(path: &Path, now: f64) -> Option<(RecordStamp, bool)> {
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
}

fn private_stat(path: &Path) -> Option<(PrivateStamp, bool)> {
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.mode(), m.nlink());
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    Some((stamp, wall_now_s() - changed >= fleetd_infra::filecache::RACY_S))
}

fn settings_stat(root: &Path) -> Option<RecordStamp> {
    let m = std::fs::symlink_metadata(root.join(crate::settings::OVERRIDES)).ok()?;
    m.is_file().then(|| (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()))
}

/// Bounded stat-keyed cache of settled fact files read by `Facts::acquire` (`accounts.json`,
/// `usage-stated.jsonl`, `codex/state.json`, `autoswitch.json`, etc.), avoiding repeated disk reads
/// and JSON parses on unchanged files while invalidating immediately on any edit or replace.
#[derive(Default)]
pub(crate) struct FactsFileCache {
    json_docs: Vec<CachedJsonEntry>,
    stated: Option<CachedStatedEntry>,
    codex_pol: Option<CachedCodexPolicyEntry>,
}

impl FactsFileCache {
    pub(crate) fn read_json(&mut self, path: &Path, max: u64) -> Result<Option<Value>, String> {
        let stat = record_stat(path, wall_now_s());
        if let Some((stamp, true)) = stat {
            if let Some(pos) = self.json_docs.iter().position(|(p, m, s, _)| *m == max && *s == stamp && p == path) {
                let doc = Arc::clone(&self.json_docs[pos].3);
                if pos + 1 < self.json_docs.len() {
                    let hit = self.json_docs.remove(pos);
                    self.json_docs.push(hit);
                }
                return Ok(Some((*doc).clone()));
            }
        }
        match fleetd_infra::fs::read_no_follow(path, max, false) {
            Ok((bytes, _)) => {
                let doc = fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                if let Some((stamp, true)) = stat {
                    self.json_docs.retain(|(p, m, _, _)| !(*m == max && p == path));
                    while self.json_docs.len() >= FACTS_FILE_CACHE_MAX {
                        self.json_docs.remove(0);
                    }
                    self.json_docs.push((path.to_path_buf(), max, stamp, Arc::new(doc.clone())));
                }
                Ok(Some(doc))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub(super) fn load_stated(&mut self, path: &Path) -> Vec<crate::stated::Reading> {
        let stat = record_stat(path, wall_now_s());
        if let Some((stamp, true)) = stat {
            if let Some((p, s, rows)) = self.stated.as_ref() {
                if p == path && *s == stamp {
                    return rows.clone();
                }
            }
        }
        let rows = crate::stated::load_at(path).0;
        if let Some((stamp, true)) = stat {
            self.stated = Some((path.to_path_buf(), stamp, rows.clone()));
        } else {
            self.stated = None;
        }
        rows
    }

    pub(super) fn read_codex_policy(
        &mut self,
        root: &Path,
        load: impl FnOnce() -> Result<super::Withdrawn, String>,
    ) -> Result<super::Withdrawn, String> {
        let codex_dir = root.join("codex");
        let dir_ok = std::fs::symlink_metadata(&codex_dir).is_ok_and(|m| m.is_dir());
        let pol_stat = private_stat(&codex_dir.join(super::CODEX_POLICY));
        let state_stat = private_stat(&codex_dir.join(super::CODEX_STATE));
        let settled = dir_ok
            && (pol_stat.is_some() || state_stat.is_some())
            && pol_stat.is_none_or(|(_, s)| s)
            && state_stat.is_none_or(|(_, s)| s);
        let pol_key = pol_stat.map(|(st, _)| st);
        let state_key = state_stat.map(|(st, _)| st);
        if settled {
            if let Some((dir, pk, sk, held)) = self.codex_pol.as_ref() {
                if *dir == codex_dir && *pk == pol_key && *sk == state_key {
                    return Ok(held.clone());
                }
            }
        }
        let got = load()?;
        if settled {
            self.codex_pol = Some((codex_dir, pol_key, state_key, got.clone()));
        } else {
            self.codex_pol = None;
        }
        Ok(got)
    }
}

pub(super) fn read_json_for_policy(
    cache: Option<&Mutex<FactsFileCache>>,
    path: &Path,
    max: u64,
) -> Result<Option<Value>, String> {
    match cache {
        Some(c) => c
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_json(path, max)
            .map_err(|why| format!("did not read ({why})")),
        None => {
            let bytes = match fleetd_infra::fs::read_no_follow(path, max, false) {
                Ok((bytes, _)) => bytes,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(format!("did not read ({e})")),
            };
            fleetd_infra::json::decode::<Value>(&bytes)
                .map(Some)
                .map_err(|e| format!("does not read ({e})"))
        }
    }
}

/// The record on disk as the producer holds it: its decoded doc and `(ts, valid_until, fresh_until)`.
fn read_held_doc(path: &Path, s: &Settings) -> Option<(Value, HeldMeta)> {
    let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, max, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    (doc["v"] == super::CACHE_VERSION).then_some(())?;
    let meta = (super::n(&doc["ts"])?, super::n(&doc["valid_until"]), super::n(&doc["fresh_until"]));
    Some((doc, meta))
}

/// Stat-keyed metadata and decoded doc of the last held `even-pace.json`, avoiding re-reading ~121 KB on both
/// `Unchanged` runs and subsequent `due` productions when no other writer replaced the file.
#[derive(Default)]
pub(super) struct HeldPaceCache {
    entry: Option<HeldRecord>,
}

impl HeldPaceCache {
    pub(super) fn load(&mut self, path: &Path, s: &Settings, now: f64) -> (Option<HeldMeta>, Option<Arc<Value>>) {
        let stat = record_stat(path, now);
        match (&self.entry, stat) {
            (Some((p, st, meta, doc)), Some((cur, true))) if p == path && *st == cur => {
                (Some(*meta), Some(Arc::clone(doc)))
            }
            _ => match read_held_doc(path, s) {
                Some((doc, meta)) => {
                    let doc = Arc::new(doc);
                    if let Some((cur, true)) = stat {
                        self.entry = Some((path.to_path_buf(), cur, meta, Arc::clone(&doc)));
                    } else {
                        self.entry = None;
                    }
                    (Some(meta), Some(doc))
                }
                None => {
                    self.entry = None;
                    (None, None)
                }
            },
        }
    }

    pub(super) fn store(&mut self, path: &Path, now: f64, meta: HeldMeta, record: Value) {
        self.entry = record_stat(path, now).map(|(cur, _)| (path.to_path_buf(), cur, meta, Arc::new(record)));
    }
}

/// Avoids the duplicate `Settings::load` across `locked()` when `settings.json`'s stat did not change under
/// the lock (reusing the `Arc`-backed `Settings`), while reloading at once if `settings.json` was replaced,
/// edited, created, or removed.
#[derive(Default)]
pub(super) struct SettingsDedup {
    first: Option<(Option<RecordStamp>, Settings)>,
}

impl SettingsDedup {
    pub(super) fn load(
        &mut self,
        root: &Path,
        load: &mut impl FnMut(&Path) -> Result<Settings, String>,
    ) -> Result<Settings, String> {
        let cur = settings_stat(root);
        if let Some((prev_stat, ref prev_settings)) = self.first {
            if prev_stat == cur {
                return Ok(prev_settings.clone());
            }
        }
        let loaded = load(root)?;
        self.first = Some((cur, loaded.clone()));
        Ok(loaded)
    }
}
