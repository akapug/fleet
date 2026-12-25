//! `/seats` readiness card enrichment: wires `families` (from `fleetd_seats::gather::Watched::read`)
//! and `shared checkout` (zero-subprocess git ref + index check over `shared_ff.checkout` or the
//! live release manifest's `home_repo`) alongside `pane host`, `seats`, and `listeners`.

use crate::backing::{read_cached_bounded_bytes, PageData, ReadError};
use fleetd_infra::json::truthy;
use fleetd_infra::time::state_age;
use fleetd_seats::gather::{Watched, UPSTREAM_CLEAR, UPSTREAM_DARK};
use fleetd_seats::host::Settings as SeatSettings;
use serde_json::{json, Map, Value};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const DEFAULT_UPSTREAM_FRESH_S: f64 = 2400.0;
const FUTURE_CLOCK_SLACK_S: f64 = 60.0;
const MAX_SETTINGS_BYTES: u64 = 512 << 10;
const MAX_REF_BYTES: u64 = 4096;
const MAX_INDEX_BYTES: u64 = 16 << 20;
const MAX_MANIFEST_BYTES: u64 = 4 << 20;
const MAX_INDEX_ENTRIES: usize = 250_000;
const PREVIEW_MAX: usize = 6;
const IN_FLIGHT: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "index.lock",
    "BISECT_LOG",
    "fleet-shared-ff.UNKNOWN.json",
];

use fleetd_infra::time::now_epoch as now_s;

fn st_in(s: &str, list: &[&str]) -> bool {
    list.iter().any(|&x| x.eq_ignore_ascii_case(s))
}

fn pick_str(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_owned()
}

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn preview_list(items: &[String]) -> String {
    if items.len() <= PREVIEW_MAX {
        items.join(", ")
    } else {
        format!(
            "{}, +{} more",
            items[..PREVIEW_MAX].join(", "),
            items.len() - PREVIEW_MAX
        )
    }
}

fn is_git_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_git_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains("..")
        && !s.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
}

fn valid_ref_name(s: &str) -> bool {
    valid_git_token(s)
        && !s.starts_with(['/', '+', '.'])
        && !s.ends_with(['/', '.'])
        && !s.ends_with(".lock")
        && !s.contains("//")
        && !s.contains("/.")
        && !s.contains("@{")
        && !s.contains([':', '~', '^', '?', '*', '[', '\\'])
}

fn expand_path(raw: &str) -> PathBuf {
    let expanded = if raw == "~" {
        std::env::var("HOME").unwrap_or_else(|_| raw.to_owned())
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var("HOME")
            .map(|h| format!("{}/{rest}", h.trim_end_matches('/')))
            .unwrap_or_else(|_| raw.to_owned())
    } else {
        raw.to_owned()
    };
    PathBuf::from(expanded)
}

struct SettingsView<'a> {
    bound: Option<&'a dyn SeatSettings>,
    file_doc: Result<Option<Map<String, Value>>, String>,
}

impl<'a> SettingsView<'a> {
    fn open(global_dir: &Path, bound: Option<&'a dyn SeatSettings>) -> Self {
        let file_doc = if bound.is_some() {
            Ok(None)
        } else {
            let path = global_dir.join("settings.json");
            match read_cached_bounded_bytes(&path, MAX_SETTINGS_BYTES as usize) {
                Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(Value::Object(m)) => Ok(Some(m)),
                    Ok(_) => Err(format!("{} is not a JSON object", path.display())),
                    Err(e) => Err(format!("{}: {e}", path.display())),
                },
                Err(ReadError::NotFound) => Ok(None),
                Err(e) => Err(format!("{}: {e}", path.display())),
            }
        };
        Self { bound, file_doc }
    }

    fn get(&self, key: &str) -> Result<Option<Value>, String> {
        if let Some(s) = self.bound {
            return match s.get(key) {
                Ok(v) => Ok(Some(v)),
                Err(why) if why.contains("does not resolve") => Ok(None),
                Err(why) => Err(why),
            };
        }
        match &self.file_doc {
            Ok(Some(m)) => Ok(m.get(key).cloned()),
            Ok(None) => Ok(None),
            Err(why) => Err(why.clone()),
        }
    }
}

const NO_VERDICT_YET: &str = "proxywatch has recorded no upstream verdict yet";

fn families_signal(global_dir: &Path, cfg: &SettingsView<'_>, now: f64) -> (&'static str, String) {
    let pw_path = global_dir.join(".state").join("proxywatch.json");
    let watched = Watched::read(&pw_path);
    let doc = match watched.doc {
        Err(why) => return ("UNKNOWN", format!("proxywatch record unreadable: {why}")),
        Ok(doc) => doc,
    };
    let Some(upstream) = doc.get("upstream").and_then(Value::as_object).filter(|u| !u.is_empty()) else {
        return ("UNKNOWN", NO_VERDICT_YET.into());
    };
    let Some(written) = doc
        .get("ts")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
    else {
        return ("UNKNOWN", "proxywatch state carries no readable timestamp".into());
    };
    let fresh_s = match cfg.get("seats.upstream_fresh_s") {
        Ok(Some(v)) if !v.is_boolean() => v
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .unwrap_or(DEFAULT_UPSTREAM_FRESH_S),
        Ok(_) => DEFAULT_UPSTREAM_FRESH_S,
        Err(why) => return ("UNKNOWN", format!("seats.upstream_fresh_s unreadable: {why}")),
    };
    let age_s = now - written;
    if age_s < -FUTURE_CLOCK_SLACK_S {
        return ("UNKNOWN", "proxywatch state timestamp is in the future".into());
    }
    if age_s > fresh_s {
        return (
            "UNKNOWN",
            format!("proxywatch state is {} old, bar {}s", state_age(age_s), fresh_s as i64),
        );
    }
    let ago = state_age(age_s.max(0.0));
    if let Some(hub) = doc.get("hub_fault").and_then(Value::as_object) {
        if hub.get("hub").is_some_and(truthy) {
            let detail = hub.get("detail").and_then(Value::as_str).unwrap_or("");
            let suffix = if detail.is_empty() { String::new() } else { format!(": {detail}") };
            return (
                "UNKNOWN",
                format!("hub network fault during proxywatch pass{suffix} (written {ago} ago)"),
            );
        }
    }

    let mut clear: Vec<String> = Vec::new();
    let mut walled: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut down: usize = 0;

    let mut names: Vec<&String> = upstream.keys().collect();
    names.sort();
    for name in names {
        let Some(entry) = upstream.get(name).and_then(Value::as_object) else {
            unknown.push(format!("{name} (UNKNOWN)"));
            continue;
        };
        let st = entry.get("state").and_then(Value::as_str).unwrap_or("");
        let dark = entry.get("dark").and_then(Value::as_bool).unwrap_or(false);
        if st == "DOWN" && !dark {
            down += 1;
        } else if dark || UPSTREAM_DARK.contains(&st) {
            let label = if st.is_empty() { "DARK" } else { st };
            walled.push(format!("{name} ({label})"));
        } else if UPSTREAM_CLEAR.contains(&st) {
            clear.push(name.clone());
        } else {
            let label = if st.is_empty() { "UNKNOWN" } else { st };
            unknown.push(format!("{name} ({label})"));
        }
    }

    let down_part = if down == 0 { String::new() } else { format!(", {down} down") };
    if !walled.is_empty() {
        let unk_part = if unknown.is_empty() {
            String::new()
        } else {
            format!(", {} unknown ({})", unknown.len(), preview_list(&unknown))
        };
        (
            "RED",
            format!(
                "{} clear, {} walled ({}){unk_part}{down_part}, written {ago} ago",
                clear.len(),
                walled.len(),
                preview_list(&walled)
            ),
        )
    } else if !unknown.is_empty() {
        (
            "UNKNOWN",
            format!(
                "{} clear, {} unknown ({}){down_part}, written {ago} ago",
                clear.len(),
                unknown.len(),
                preview_list(&unknown)
            ),
        )
    } else if !clear.is_empty() {
        (
            "GREEN",
            format!("{} clear ({}){down_part}, written {ago} ago", clear.len(), preview_list(&clear)),
        )
    } else {
        ("GREEN", format!("0 active families, {down} down, written {ago} ago"))
    }
}

fn own_release_home_repo() -> Option<PathBuf> {
    let exe = fleetd_infra::proc::own_exe().ok()?;
    if exe.file_name().and_then(OsStr::to_str) != Some("fleetd") {
        return None;
    }
    let bin = exe.parent()?;
    if bin.file_name().and_then(OsStr::to_str) != Some("bin") {
        return None;
    }
    let manifest = bin.parent()?.join("artifact-manifest.json");
    let bytes = match read_cached_bounded_bytes(&manifest, MAX_MANIFEST_BYTES as usize) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let home = doc.get("home_repo")?.as_str().filter(|s| !s.is_empty())?;
    let p = PathBuf::from(home);
    p.is_absolute().then_some(p)
}

fn resolve_shared_checkout(global_dir: &Path, cfg: &SettingsView<'_>) -> Result<Option<PathBuf>, String> {
    let configured = cfg
        .get("shared_ff.checkout")?
        .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned));
    if let Some(raw) = configured {
        return Ok(Some(expand_path(&raw)));
    }
    let artifacts_estate = global_dir.join("artifacts/fleet");
    for estate in [artifacts_estate.as_path(), global_dir] {
        if let Some(live) = crate::console_follow::live_release(estate) {
            if let Some(home) = crate::console_follow::home_repo(estate, &live) {
                let p = PathBuf::from(home);
                if p.is_absolute() {
                    return Ok(Some(p));
                }
            }
        }
    }
    Ok(own_release_home_repo())
}

fn manifest_unread(global_dir: &Path) -> Option<String> {
    let estates = [global_dir.join("artifacts/fleet"), global_dir.to_path_buf()];
    let own = fleetd_infra::proc::own_exe().ok().and_then(|exe| exe.parent().filter(|p| p.file_name() == Some(OsStr::new("bin")))?.parent().map(Path::to_path_buf));
    estates.iter().filter_map(|e| crate::console_follow::live_release_dir(e)).chain(own).find_map(|release| {
        let manifest = release.join("artifact-manifest.json");
        match read_cached_bounded_bytes(&manifest, MAX_MANIFEST_BYTES as usize) {
            Ok(bytes) if serde_json::from_slice::<Value>(&bytes).is_ok_and(|doc| doc.is_object()) => None,
            Err(ReadError::NotFound) => None,
            _ => Some(format!("{} did not read", manifest.display())),
        }
    })
}

fn resolve_git_ref(gitdir: &Path, ref_name: &str, depth: u8) -> Result<String, String> {
    if depth > 4 {
        return Err(format!("ref {ref_name} symbolic chain too deep"));
    }
    if !valid_ref_name(ref_name) {
        return Err(format!("invalid ref name {ref_name}"));
    }
    let loose = gitdir.join(ref_name);
    match read_cached_bounded_bytes(&loose, MAX_REF_BYTES as usize) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let trimmed = text.trim();
            if let Some(target) = trimmed.strip_prefix("ref:") {
                return resolve_git_ref(gitdir, target.trim(), depth + 1);
            }
            if is_git_oid(trimmed) {
                return Ok(trimmed.to_owned());
            }
            return Err(format!("malformed loose ref {}", loose.display()));
        }
        Err(ReadError::NotFound) => {}
        Err(e) => return Err(format!("{}: {e}", loose.display())),
    }
    match fleetd_infra::revlist_cache::lookup_packed_ref_status(gitdir, ref_name) {
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(oid) => Ok(oid),
        fleetd_infra::revlist_cache::PackedRefStatus::Missing => {
            Err(format!("{ref_name} not found (no loose ref or packed-refs)"))
        }
        fleetd_infra::revlist_cache::PackedRefStatus::Absent => {
            Err(format!("{ref_name} absent from loose refs and packed-refs"))
        }
        fleetd_infra::revlist_cache::PackedRefStatus::PresentInvalid => {
            Err(format!("{ref_name} has invalid oid in packed-refs"))
        }
        fleetd_infra::revlist_cache::PackedRefStatus::Unreadable => {
            Err(format!("{}: unreadable packed-refs", gitdir.join("packed-refs").display()))
        }
    }
}

fn read_be_u16(raw: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes(raw.get(off..off + 2)?.try_into().ok()?))
}

fn read_be_u32(raw: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(raw.get(off..off + 4)?.try_into().ok()?))
}

fn safe_rel_path(bytes: &[u8]) -> Option<&Path> {
    if bytes.is_empty() || bytes.starts_with(b"/") {
        return None;
    }
    let p = Path::new(OsStr::from_bytes(bytes));
    if p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(p)
}

#[derive(Debug)]
enum IndexState {
    Clean,
    Dirty(String),
    Unknown(String),
}

fn check_index_clean(repo: &Path, gitdir: &Path) -> IndexState {
    let idx_path = gitdir.join("index");
    let raw = match read_cached_bounded_bytes(&idx_path, MAX_INDEX_BYTES as usize) {
        Ok(v) => v,
        Err(ReadError::NotFound) => {
            return IndexState::Unknown(format!("{} has no git index", repo.display()));
        }
        Err(e) => {
            return IndexState::Unknown(format!("{} index unreadable: {e}", repo.display()));
        }
    };
    if raw.len() < 32 || &raw[0..4] != b"DIRC" {
        return IndexState::Unknown(format!("{} index header unreadable", repo.display()));
    }
    let Some(ver) = read_be_u32(&raw, 4) else {
        return IndexState::Unknown("index version unreadable".into());
    };
    if !matches!(ver, 2..=4) {
        return IndexState::Unknown(format!("{} uses unsupported git index v{ver}", repo.display()));
    }
    let count = read_be_u32(&raw, 8).unwrap_or(0) as usize;
    if count > MAX_INDEX_ENTRIES {
        return IndexState::Unknown(format!("{} index entry count {count} exceeds bound", repo.display()));
    }

    let payload_end = raw.len().saturating_sub(20);
    let mut off: usize = 12;
    let mut prev_name: Vec<u8> = Vec::new();
    let mut unmerged: usize = 0;
    let mut intent_to_add: usize = 0;
    let mut dirty: Vec<String> = Vec::new();

    for _ in 0..count {
        let entry_start = off;
        if off + 62 > payload_end {
            return IndexState::Unknown(format!("{} index truncated mid-entry", repo.display()));
        }
        let mtime_s = read_be_u32(&raw, off + 8).unwrap_or(0);
        let mtime_n = read_be_u32(&raw, off + 12).unwrap_or(0);
        let mode = read_be_u32(&raw, off + 24).unwrap_or(0);
        let size = read_be_u32(&raw, off + 36).unwrap_or(0);
        let flags = read_be_u16(&raw, off + 60).unwrap_or(0);
        let stage = (flags >> 12) & 0x3;
        if stage != 0 {
            unmerged += 1;
        }
        off += 62;
        let mut skip_worktree = false;
        if ver >= 3 && (flags & 0x4000) != 0 {
            let Some(ext_flags) = read_be_u16(&raw, off) else {
                return IndexState::Unknown(format!("{} index truncated at extended flags", repo.display()));
            };
            off += 2;
            if (ext_flags & 0x2000) != 0 {
                intent_to_add += 1;
            }
            if (ext_flags & 0x4000) != 0 {
                skip_worktree = true;
            }
        }
        let name_bytes: &[u8] = if ver == 4 {
            let Some(&first) = raw.get(off) else {
                return IndexState::Unknown(format!("{} index v4 truncated", repo.display()));
            };
            off += 1;
            let mut b = first;
            let mut strip = usize::from(b & 0x7f);
            while (b & 0x80) != 0 {
                let Some(&next) = raw.get(off) else {
                    return IndexState::Unknown(format!("{} index v4 varint truncated", repo.display()));
                };
                off += 1;
                b = next;
                strip = ((strip + 1) << 7) | usize::from(b & 0x7f);
            }
            let Some(nul) = raw[off..payload_end].iter().position(|&c| c == 0) else {
                return IndexState::Unknown(format!("{} index v4 path unterminated", repo.display()));
            };
            let Some(keep) = prev_name.len().checked_sub(strip) else {
                return IndexState::Unknown(format!("{} index v4 prefix strip underflow", repo.display()));
            };
            let mut full = Vec::with_capacity(keep + nul);
            full.extend_from_slice(&prev_name[..keep]);
            full.extend_from_slice(&raw[off..off + nul]);
            off += nul + 1;
            prev_name = full;
            &prev_name
        } else {
            let Some(nul) = raw[off..payload_end].iter().position(|&c| c == 0) else {
                return IndexState::Unknown(format!("{} index path unterminated", repo.display()));
            };
            let slice = &raw[off..off + nul];
            let entry_len = (off + nul - entry_start) + 1;
            let pad = (8 - (entry_len % 8)) % 8;
            off = off + nul + 1 + pad;
            slice
        };

        if skip_worktree || stage != 0 || (mode & 0o170000) == 0o160000 {
            continue;
        }
        let Some(rel) = safe_rel_path(name_bytes) else {
            return IndexState::Unknown(format!("{} index carries unsafe path", repo.display()));
        };
        let target = repo.join(rel);
        let is_dirty = match fs::symlink_metadata(&target) {
            Err(_) => true,
            Ok(meta) => {
                let expect_symlink = (mode & 0o170000) == 0o120000;
                expect_symlink != meta.file_type().is_symlink()
                    || (meta.len() as u32) != size
                    || (meta.mtime() as u32) != mtime_s
                    || (mtime_n != 0 && (meta.mtime_nsec() as u32) != mtime_n)
            }
        };
        if is_dirty {
            dirty.push(String::from_utf8_lossy(name_bytes).into_owned());
        }
    }

    if unmerged > 0 {
        return IndexState::Dirty(format!(
            "shared checkout {} has {unmerged} unmerged conflict(s)",
            repo.display()
        ));
    }
    if intent_to_add > 0 {
        return IndexState::Dirty(format!(
            "shared checkout {} has {intent_to_add} staged intent-to-add entry(s)",
            repo.display()
        ));
    }
    if !dirty.is_empty() {
        return IndexState::Dirty(format!(
            "shared checkout {} has {} modified tracked file(s) ({})",
            repo.display(),
            dirty.len(),
            preview_list(&dirty)
        ));
    }

    if count > 0 {
        let mut tree_valid: Option<bool> = None;
        while off + 8 <= payload_end {
            let ext_sig = &raw[off..off + 4];
            let ext_len = read_be_u32(&raw, off + 4).unwrap_or(0) as usize;
            let body_start = off + 8;
            let Some(body_end) = body_start.checked_add(ext_len) else { break };
            if body_end > payload_end {
                break;
            }
            if ext_sig == b"TREE" {
                let ext = &raw[body_start..body_end];
                if let Some(nul) = ext.iter().position(|&b| b == 0) {
                    if let Some(nl) = ext[nul + 1..].iter().position(|&b| b == b'\n') {
                        let header = String::from_utf8_lossy(&ext[nul + 1..nul + 1 + nl]);
                        let entry_count = header.split_whitespace().next().and_then(|s| s.parse::<i64>().ok());
                        tree_valid = Some(entry_count.is_some_and(|n| n >= 0));
                    }
                }
            }
            off = body_end;
        }
        if tree_valid != Some(true) {
            return IndexState::Dirty(format!(
                "shared checkout {} has staged index changes not matching HEAD",
                repo.display()
            ));
        }
    }

    IndexState::Clean
}

/// Whether the checkout's git dir knows `remote` at all: its refs directory exists, or packed-refs names one of its
/// refs. A tree with no such remote (a local checkout) has neither.
fn names_remote(gitdir: &Path, remote: &str) -> bool {
    if gitdir.join("refs").join("remotes").join(remote).exists() {
        return true;
    }
    fleetd_infra::revlist_cache::packed_refs_has_prefix(gitdir, &format!("refs/remotes/{remote}/"))
        .unwrap_or(false)
}

fn shared_checkout_signal(global_dir: &Path, cfg: &SettingsView<'_>) -> (&'static str, String) {
    let repo = match resolve_shared_checkout(global_dir, cfg) {
        Ok(Some(p)) => p,
        // None named is no fault, but only where every release manifest that could have named one reads.
        Ok(None) => return match manifest_unread(global_dir) {
            None => ("GREEN", "none yet: no shared checkout is set up".into()),
            Some(why) => ("UNKNOWN", format!("shared checkout: {why}")),
        },
        Err(why) => return ("UNKNOWN", format!("shared checkout settings unreadable: {why}")),
    };
    let remote = match cfg.get("shared_ff.remote") {
        Ok(Some(v)) => v
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("origin")
            .to_owned(),
        Ok(None) => "origin".to_owned(),
        Err(why) => return ("UNKNOWN", format!("shared_ff.remote unreadable: {why}")),
    };
    let branch = match cfg.get("shared_ff.branch") {
        Ok(Some(v)) => v
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("main")
            .to_owned(),
        Ok(None) => "main".to_owned(),
        Err(why) => return ("UNKNOWN", format!("shared_ff.branch unreadable: {why}")),
    };
    let follow_detached = match cfg.get("shared_ff.follow_detached") {
        Ok(Some(v)) => v.as_bool().unwrap_or(true),
        Ok(None) => true,
        Err(why) => return ("UNKNOWN", format!("shared_ff.follow_detached unreadable: {why}")),
    };
    if !valid_git_token(&remote) || !valid_ref_name(&branch) {
        return ("UNKNOWN", format!("invalid shared_ff remote or branch ({remote}/{branch})"));
    }
    if !repo.is_dir() {
        return ("RED", format!("shared checkout {} does not exist", repo.display()));
    }
    let gitdir = repo.join(".git");
    match fs::symlink_metadata(&gitdir) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return ("RED", format!("{} is not a git checkout (no .git)", repo.display()));
        }
        Err(e) => return ("UNKNOWN", format!("{} .git unreadable: {e}", repo.display())),
        Ok(m) if m.file_type().is_symlink() => {
            return ("UNKNOWN", format!("{} .git is a symlink", repo.display()));
        }
        Ok(m) if m.is_file() => {
            return ("RED", format!("{} is a linked worktree, not the shared checkout", repo.display()));
        }
        Ok(m) if !m.is_dir() => {
            return ("UNKNOWN", format!("{} .git is not a directory", repo.display()));
        }
        Ok(_) => {}
    }

    let held: Vec<&str> = IN_FLIGHT
        .iter()
        .copied()
        .filter(|m| fs::symlink_metadata(gitdir.join(m)).is_ok())
        .collect();
    if !held.is_empty() {
        return (
            "RED",
            format!(
                "shared checkout {} has git operation in flight ({})",
                repo.display(),
                held.join(", ")
            ),
        );
    }

    let head_path = gitdir.join("HEAD");
    let head_bytes = match read_cached_bounded_bytes(&head_path, MAX_REF_BYTES as usize) {
        Ok(b) => b,
        Err(e) => return ("UNKNOWN", format!("shared checkout {} HEAD unreadable: {e}", repo.display())),
    };
    let head_raw = String::from_utf8_lossy(&head_bytes);
    let head_trimmed = head_raw.trim();
    let expected_ref = format!("refs/heads/{branch}");
    let head_oid = if let Some(sym) = head_trimmed.strip_prefix("ref:") {
        let sym = sym.trim();
        if sym != expected_ref {
            let short = sym.strip_prefix("refs/heads/").unwrap_or(sym);
            return ("RED", format!("shared checkout {} is on {short}, not {branch}", repo.display()));
        }
        match resolve_git_ref(&gitdir, sym, 0) {
            Ok(oid) => oid,
            Err(why) => return ("UNKNOWN", format!("shared checkout {} HEAD ref unreadable: {why}", repo.display())),
        }
    } else if is_git_oid(head_trimmed) {
        if !follow_detached {
            return (
                "RED",
                format!(
                    "shared checkout {} is on detached HEAD {}, not {branch}",
                    repo.display(),
                    short_sha(head_trimmed)
                ),
            );
        }
        head_trimmed.to_owned()
    } else {
        return ("UNKNOWN", format!("shared checkout {} HEAD is malformed", repo.display()));
    };

    let remote_ref = format!("refs/remotes/{remote}/{branch}");
    let remote_oid = match resolve_git_ref(&gitdir, &remote_ref, 0) {
        Ok(oid) => oid,
        // A checkout that never named that remote is a local one, not an install with a fault: there is nothing to
        // compare it to, so it says so. An existing remote whose ref will not read is still UNKNOWN.
        Err(_why) if !names_remote(&gitdir, &remote) => {
            return ("GREEN", format!("shared checkout {} has no {remote} remote to compare (a local checkout)", repo.display()));
        }
        Err(why) => {
            return (
                "UNKNOWN",
                format!("shared checkout {} has no readable {remote}/{branch} ref ({why})", repo.display()),
            );
        }
    };
    if head_oid != remote_oid {
        return (
            "RED",
            format!(
                "shared checkout {} is at {}, not {remote}/{branch} {} (as last fetched)",
                repo.display(),
                short_sha(&head_oid),
                short_sha(&remote_oid)
            ),
        );
    }

    match check_index_clean(&repo, &gitdir) {
        IndexState::Clean => (
            "GREEN",
            format!(
                "shared checkout {} clean at {remote}/{branch} ({}, as last fetched)",
                repo.display(),
                short_sha(&head_oid)
            ),
        ),
        IndexState::Dirty(why) => ("RED", why),
        IndexState::Unknown(why) => ("UNKNOWN", why),
    }
}

/// Populate `data.facts["readiness"]` on SeatRecords pages (`/seats` and `/team`) with all 5
/// readiness signals: `pane host`, `seats`, `listeners`, `families`, and `shared checkout`.
pub(crate) fn enrich_readiness(
    data: &mut PageData,
    global_dir: &Path,
    settings: Option<&dyn SeatSettings>,
) {
    let Some(records) = data.facts.get("records").and_then(Value::as_array) else {
        return;
    };
    let (mut owed, mut working, mut listening, mut down_i, mut red) = (0usize, 0usize, 0usize, 0usize, false);
    let mut trouble_desc: Vec<String> = Vec::new();
    let mut trouble_seats: Vec<String> = Vec::new();
    for r in records {
        let st = pick_str(r, &["state", "status"]);
        if st.eq_ignore_ascii_case("working") {
            working += 1;
        } else if st.eq_ignore_ascii_case("listening") {
            listening += 1;
        }
        if st_in(&st, &["paused", "unattended", "asleep", "retired", "parked", "archived"]) {
            down_i += 1;
            continue;
        }
        // A seat on another computer is not this box's to prove up.
        if st == fleetd_seats::state::ELSEWHERE {
            continue;
        }
        owed += 1;
        if st_in(&st, &["unknown", "gone", "cut off", "crashed"]) {
            if st_in(&st, &["cut off", "crashed"]) {
                red = true;
            }
            let seat = pick_str(r, &["seat"]);
            trouble_desc.push(format!("{seat} ({})", st.to_ascii_lowercase()));
            trouble_seats.push(seat);
        }
    }

    // No agent was ever added: there is no window to list and no family record owed, so what was never written is
    // "none yet". A record that is there is still judged.
    let none_yet = records.is_empty();
    let pane = match data.facts.get("panes").and_then(Value::as_u64) {
        Some(n) => ("GREEN", format!("the pane host answered: {n} panes listed")),
        None => match data
            .facts
            .get("pane_error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(why) => ("UNKNOWN", why.to_owned()),
            None if none_yet => ("GREEN", "none yet".into()),
            None => ("UNKNOWN", "pane host is not bound to this console".into()),
        },
    };
    let seats_state = if red {
        "RED"
    } else if !trouble_desc.is_empty() {
        "UNKNOWN"
    } else {
        "GREEN"
    };
    let seats_said = if trouble_desc.is_empty() {
        format!("0 of {owed} owed seats are not proven up")
    } else {
        format!(
            "{} of {owed} owed seats are not proven up: {}",
            trouble_desc.len(),
            trouble_desc.join(", ")
        )
    };
    let listeners_said = format!("{working} working, {listening} listening, {down_i} put down on purpose");

    let cfg = SettingsView::open(global_dir, settings);
    let families = match families_signal(global_dir, &cfg, now_s()) {
        // The watcher ran and found no family to judge, or has not written at all: with no agent either, that is none yet.
        (_, said) if none_yet && (said == NO_VERDICT_YET || matches!(global_dir.join(".state/proxywatch.json").try_exists(), Ok(false))) => ("GREEN", "none yet".into()),
        judged => judged,
    };
    let checkout = shared_checkout_signal(global_dir, &cfg);

    let signals = [
        ("pane host", pane.0, pane.1),
        ("seats", seats_state, seats_said),
        ("listeners", "GREEN", listeners_said),
        ("families", families.0, families.1),
        ("shared checkout", checkout.0, checkout.1),
    ];
    let verdict = if signals.iter().any(|(_, st, _)| *st == "RED") {
        "NOT READY"
    } else if signals.iter().any(|(_, st, _)| *st == "UNKNOWN") {
        "CAN'T TELL"
    } else {
        "READY"
    };
    let signal_values: Vec<Value> = signals
        .into_iter()
        .map(|(signal, state, said)| json!({"signal": signal, "state": state, "said": said}))
        .collect();
    data.facts.insert(
        "readiness".into(),
        json!({
            "verdict": verdict,
            "signals": signal_values,
            "trouble": trouble_seats,
        }),
    );
}

#[cfg(all(test, target_os = "linux"))]
mod readiness_cache_tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn thread_rchar() -> u64 {
        fleetd_infra::proc::thread_read_bytes().expect("/proc/thread-self/io readable")
    }

    /// Build a minimal valid git v2 index (`DIRC` header + `count` clean entries pointing at existing files)
    /// padded via a trailing extension so the index is > 512 KiB.
    fn write_large_clean_index(repo: &Path, gitdir: &Path) {
        let tracked = repo.join("README.md");
        fs::write(&tracked, b"hello\n").unwrap();
        let meta = fs::symlink_metadata(&tracked).unwrap();
        let mtime_s = u32::try_from(meta.mtime()).unwrap_or(0);
        let mtime_n = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
        let size = u32::try_from(meta.len()).unwrap_or(0);
        let mode: u32 = 0o100644;
        let name = b"README.md";

        let mut buf = Vec::with_capacity(600 << 10);
        buf.extend_from_slice(b"DIRC");
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());

        // One 62-byte fixed header + name + NUL padded to 8-byte boundary.
        let mut ent = Vec::new();
        ent.extend_from_slice(&0u32.to_be_bytes()); // ctime_s
        ent.extend_from_slice(&0u32.to_be_bytes()); // ctime_n
        ent.extend_from_slice(&mtime_s.to_be_bytes());
        ent.extend_from_slice(&mtime_n.to_be_bytes());
        ent.extend_from_slice(&0u32.to_be_bytes()); // dev
        ent.extend_from_slice(&0u32.to_be_bytes()); // ino
        ent.extend_from_slice(&mode.to_be_bytes());
        ent.extend_from_slice(&0u32.to_be_bytes()); // uid
        ent.extend_from_slice(&0u32.to_be_bytes()); // gid
        ent.extend_from_slice(&size.to_be_bytes());
        ent.extend_from_slice(&[0u8; 20]); // oid
        ent.extend_from_slice(&u16::try_from(name.len()).unwrap().to_be_bytes()); // flags
        ent.extend_from_slice(name);
        ent.push(0);
        while ent.len() % 8 != 0 {
            ent.push(0);
        }
        buf.extend_from_slice(&ent);

        // Append a valid root TREE extension ("" NUL "1 0\n" + 20-byte tree OID) followed by
        // a benign ~520 KiB padding extension + 20-byte checksum trailer so the index is > 512 KiB.
        let mut tree_payload = Vec::from(&b"\x001 0\n"[..]);
        tree_payload.extend_from_slice(&[0u8; 20]);
        buf.extend_from_slice(b"TREE");
        buf.extend_from_slice(&u32::try_from(tree_payload.len()).unwrap().to_be_bytes());
        buf.extend_from_slice(&tree_payload);

        let pad_payload = vec![b'p'; 520 << 10];
        buf.extend_from_slice(b"pad ");
        buf.extend_from_slice(&u32::try_from(pad_payload.len()).unwrap().to_be_bytes());
        buf.extend_from_slice(&pad_payload);
        buf.extend_from_slice(&[0u8; 20]);
        fs::write(gitdir.join("index"), &buf).unwrap();
    }

    #[test]
    fn readiness_git_index_uses_backing_file_cache_on_unchanged_checkout() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-readiness-idx-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("checkout");
        let gitdir = repo.join(".git");
        fs::create_dir_all(gitdir.join("refs/heads")).unwrap();
        fs::create_dir_all(gitdir.join("refs/remotes/origin")).unwrap();
        let sha = "a".repeat(40);
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(gitdir.join("refs/heads/main"), format!("{sha}\n")).unwrap();
        fs::write(gitdir.join("refs/remotes/origin/main"), format!("{sha}\n")).unwrap();
        write_large_clean_index(&repo, &gitdir);

        let settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        // Cold read parses the ~520 KiB git index from disk.
        let b0 = thread_rchar();
        let first = check_index_clean(&repo, &gitdir);
        let cold_rchar = thread_rchar().saturating_sub(b0);
        assert!(matches!(first, IndexState::Clean), "fixture index must read Clean, got {first:?}");
        assert!(cold_rchar >= 500_000, "cold index read should read >= 500 KiB, got {cold_rchar}");

        // 10 warm reads on unchanged checkout must hit stat-keyed cache, never re-read ~5.2 MiB.
        let b1 = thread_rchar();
        for _ in 0..10 {
            let st = check_index_clean(&repo, &gitdir);
            assert!(matches!(st, IndexState::Clean));
        }
        let warm_rchar = thread_rchar().saturating_sub(b1);
        assert!(
            warm_rchar < 64_000,
            "10 warm check_index_clean calls on unchanged checkout must hit backing file cache (got {warm_rchar} B vs cold 1x {cold_rchar} B)"
        );

        drop(settled);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn packed_refs_over_4mb_uses_revlist_cache_instead_of_rereading_disk() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-readiness-packed-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("checkout");
        let gitdir = repo.join(".git");
        fs::create_dir_all(gitdir.join("refs/heads")).unwrap();
        let sha = "b".repeat(40);
        fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(gitdir.join("refs/heads/main"), format!("{sha}\n")).unwrap();

        // Build a > 4.5 MiB packed-refs (above backing.rs FILE_CACHE_MAX_ITEM_BYTES = 4 MiB)
        // holding refs/remotes/origin/main (no loose refs/remotes/origin dir).
        let mut packed = String::with_capacity(4_800_000);
        // Its rows stand in the order the header promises: a sorted file is searched by halves.
        packed.push_str("# pack-refs with: peeled fully-peeled sorted\n");
        for i in 0..60_000 {
            packed.push_str(&format!("{sha} refs/heads/pad/branch-{i:06}-padding-text\n"));
        }
        packed.push_str(&format!("{sha} refs/remotes/origin/main\n"));
        assert!(packed.len() > 4_500_000, "packed-refs fixture must exceed 4 MiB: {}", packed.len());
        fs::write(gitdir.join("packed-refs"), &packed).unwrap();

        // Cold read resolves ref and remote presence.
        assert_eq!(resolve_git_ref(&gitdir, "refs/remotes/origin/main", 0).unwrap(), sha);
        assert!(names_remote(&gitdir, "origin"));
        assert!(!names_remote(&gitdir, "other"));

        // 5 warm reads of both resolve_git_ref + names_remote must hit revlist_cache PACKED_REFS_CACHE,
        // NOT re-read ~45 MiB from disk!
        let b0 = thread_rchar();
        for _ in 0..5 {
            assert_eq!(resolve_git_ref(&gitdir, "refs/remotes/origin/main", 0).unwrap(), sha);
            assert!(names_remote(&gitdir, "origin"));
            assert!(!names_remote(&gitdir, "other"));
        }
        let warm_rchar = thread_rchar().saturating_sub(b0);
        assert!(
            warm_rchar < 256_000,
            "5 warm packed-refs (>4 MiB) lookups must hit revlist_cache PACKED_REFS_CACHE (< 256 KB), got {warm_rchar} B"
        );

        // Updating packed-refs invalidates immediately.
        let sha2 = "c".repeat(40);
        let updated = packed.replacen(&format!("{sha} refs/remotes/origin/main\n"), &format!("{sha2} refs/remotes/origin/main\n"), 1);
        fs::write(gitdir.join("packed-refs"), &updated).unwrap();
        let future = SystemTime::now() + Duration::from_secs(10);
        fs::File::options().write(true).open(gitdir.join("packed-refs")).unwrap()
            .set_times(fs::FileTimes::new().set_modified(future)).unwrap();
        assert_eq!(resolve_git_ref(&gitdir, "refs/remotes/origin/main", 0).unwrap(), sha2);

        // Removing packed-refs fails closed with error.
        fs::remove_file(gitdir.join("packed-refs")).unwrap();
        assert!(resolve_git_ref(&gitdir, "refs/remotes/origin/main", 0).is_err());
        assert!(!names_remote(&gitdir, "origin"));

        let _ = fs::remove_dir_all(&root);
    }
}
