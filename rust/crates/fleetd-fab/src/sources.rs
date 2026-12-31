//! Bare source store and content-addressed input blob store with ranged `.part` upload resume and LRU eviction.

use crate::{now_ms, ErrorCode, FabError};
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex, Sha256Running};
use fleetd_infra::fs::{EntryStat, HeldDirectory, is_symlink_error, open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

const SOURCE_GIT_TIMEOUT: Duration = Duration::from_secs(60);
const SOURCE_UNBUNDLE_TIMEOUT: Duration = Duration::from_secs(300);
const SOURCE_GIT_MAX_BYTES: usize = 16 << 20;
pub const SOURCE_COMPACT_PACKS: usize = fleetd_infra::gitstore::MAX_PACKS;
const SOURCE_COMPACT_TIMEOUT: Duration = Duration::from_secs(600);

/// Remove the upload bundles a dead ingest left in `bare`. Call it only under the store's ingest lock: an ingest
/// holds that lock from its bundle's write to its remove, so a bundle seen under it is no live writer's. A fabd
/// killed between the two left 42 of them, 2.3 GB, that nothing removed.
fn sweep_dead_uploads(bare: &Path) {
    let Ok(rd) = fs::read_dir(bare) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("upload-") && name.ends_with(".bundle") && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn compact_later(bare: &Path, git_exe: &str, max_packs: usize) {
    if !fleetd_infra::gitstore::compact_due(bare, max_packs) {
        return;
    }
    let (store, git) = (bare.to_path_buf(), git_exe.to_owned());
    let spawned = std::thread::Builder::new().name("source-compact".into()).spawn(move || {
        fleetd_infra::isolation::background();
        if let Err(err) = fleetd_infra::gitstore::compact_store(&store, &git, max_packs, SOURCE_COMPACT_TIMEOUT, SOURCE_GIT_TIMEOUT) {
            eprintln!("fabd: rolling up {}'s packs failed: {err}", store.display());
        }
    });
    if let Err(err) = spawned {
        eprintln!("fabd: rolling up {}'s packs did not start: {err}", bare.display());
    }
}
const SOURCE_HAVES_MAX: usize = 32;

fn run_git_bounded(cmd: &mut Command, timeout: Duration) -> Result<fleetd_infra::child::Bounded, FabError> {
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    let got = fleetd_infra::child::capped(cmd, None, timeout, SOURCE_GIT_MAX_BYTES)?;
    if !got.finished() {
        return Err(FabError::internal(format!(
            "git timed out after {}s",
            timeout.as_secs()
        )));
    }
    Ok(got)
}

/// Whether `by`'s history holds the commit `of`; None: the store lacks one of them, or git did not answer.
pub(crate) fn holds_in_history(bare: &Path, of: &str, by: &str, limit: Duration) -> Option<bool> {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(bare).args(["merge-base", "--is-ancestor", of, by]);
    match run_git_bounded(&mut cmd, limit).ok()?.code() { Some(0) => Some(true), Some(1) => Some(false), _ => None }
}

pub const INPUT_MANIFEST_FORMAT: &str = "fabd-input-2";
pub const DEFAULT_INPUT_CHUNK_BYTES: u64 = 16 << 20;
pub const DEFAULT_INPUT_READ_TIMEOUT_S: u64 = 120;
pub(crate) const INPUT_PATH_MAX: usize = 4096;
const INPUT_LINK_HOPS: usize = 40;

fn resolve_input_link<'a>(
    tree: &BTreeMap<&'a str, (&'a str, Option<&'a str>)>,
    mut at: Vec<&'a str>,
    target: &'a str,
    hops: &mut usize,
) -> Result<Vec<&'a str>, String> {
    for word in target.split('/') {
        if word.is_empty() || word == "." {
            continue;
        }
        if word == ".." {
            if at.pop().is_none() {
                return Err("points outside the DATA".to_owned());
            }
            continue;
        }
        at.push(word);
        let joined = at.join("/");
        if let Some(&("link", Some(onward))) = tree.get(joined.as_str()) {
            *hops += 1;
            if *hops > INPUT_LINK_HOPS {
                return Err(format!("follows more than {INPUT_LINK_HOPS} links (a loop)"));
            }
            at.pop();
            at = resolve_input_link(tree, at, onward, hops)?;
        }
    }
    Ok(at)
}

/// Check the whole DATA tree at intake and again before materializing either a manifest or a tar.
pub(crate) fn validate_input_links<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str, Option<&'a str>)>) -> Result<(), FabError> {
    let mut tree: BTreeMap<&'a str, (&'a str, Option<&'a str>)> = BTreeMap::new();
    for (raw_name, kind, target) in entries {
        let name = raw_name.trim_end_matches('/');
        if tree.insert(name, (kind, target)).is_some() {
            return Err(FabError::bad_request(format!("{name} comes twice in the DATA")));
        }
    }
    for &name in tree.keys() {
        let parts: Vec<&str> = name.split('/').collect();
        for depth in 1..parts.len() {
            let above = parts[..depth].join("/");
            if let Some(&(k, _)) = tree.get(above.as_str()).filter(|&&(k, _)| k != "dir") {
                return Err(FabError::bad_request(format!(
                    "{name} sits under {above}, which is a {k}, not a directory"
                )));
            }
        }
    }
    for (&name, &(kind, target)) in &tree {
        if kind != "link" {
            continue;
        }
        let t = target.unwrap_or("");
        if t.is_empty() || t.starts_with('/') || t.contains('\0') {
            return Err(FabError::bad_request(format!(
                "{name} -> {t} is not a relative link inside the DATA"
            )));
        }
        let mut parent: Vec<&str> = name.split('/').collect();
        parent.pop();
        let mut hops = 0usize;
        resolve_input_link(&tree, parent, t, &mut hops)
            .map_err(|why| FabError::bad_request(format!("{name} -> {t} {why}")))?;
    }
    Ok(())
}

fn validate_input_manifest(raw: &[u8], max_bytes: u64) -> Result<BTreeMap<String, u64>, FabError> {
    let doc: Value = serde_json::from_slice(raw)?;
    if doc.get("format").and_then(Value::as_str) != Some(INPUT_MANIFEST_FORMAT) {
        return Err(FabError::bad_request(format!(
            "the manifest is not {INPUT_MANIFEST_FORMAT}"
        )));
    }
    let entries = doc
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| FabError::bad_request("the manifest carries no entries"))?;
    let mut files = BTreeMap::new();
    let mut link_entries: Vec<(&str, &str, Option<&str>)> = Vec::with_capacity(entries.len());
    let mut total: u64 = 0;
    for entry in entries {
        let Some(row) = entry.as_array() else {
            return Err(FabError::bad_request("a manifest entry is not [path, kind, mode, value, size]"));
        };
        if row.len() != 5 {
            return Err(FabError::bad_request("a manifest entry is not [path, kind, mode, value, size]"));
        }
        let path = row[0]
            .as_str()
            .ok_or_else(|| FabError::bad_request("a manifest entry path must be a string"))?;
        let words: Vec<&str> = path.split('/').collect();
        if path.is_empty()
            || path.len() > INPUT_PATH_MAX
            || path.contains('\0')
            || words.iter().any(|w| w.is_empty() || *w == "." || *w == "..")
            || words[0] == ".git"
        {
            return Err(FabError::bad_request(format!(
                "{path:?} is not a plain path under the DATA"
            )));
        }
        let kind = row[1]
            .as_str()
            .ok_or_else(|| FabError::bad_request(format!("{path} is not a file, directory or link")))?;
        let mode = row[2]
            .as_u64()
            .ok_or_else(|| FabError::bad_request(format!("{path} has no whole mode and size")))?;
        let size = row[4]
            .as_u64()
            .ok_or_else(|| FabError::bad_request(format!("{path} has no whole mode and size")))?;
        if mode > 0o7777 {
            return Err(FabError::bad_request(format!("{path} has no whole mode and size")));
        }
        match kind {
            "file" => {
                let sha = row[3]
                    .as_str()
                    .ok_or_else(|| FabError::bad_request(format!("{path} names no sha256")))?;
                SourceStore::validate_digest(sha)?;
                total = total.checked_add(size).ok_or_else(|| {
                    FabError::new(ErrorCode::TooLarge, "manifest total bytes overflow")
                })?;
                files.insert(sha.to_owned(), size);
                link_entries.push((path, "file", None));
            }
            "link" => {
                let target = row[3]
                    .as_str()
                    .ok_or_else(|| FabError::bad_request(format!("{path} is a link with no target")))?;
                if size != 0 {
                    return Err(FabError::bad_request(format!("{path} is a link with non-zero size")));
                }
                link_entries.push((path, "link", Some(target)));
            }
            "dir" => {
                if !row[3].is_null() || size != 0 {
                    return Err(FabError::bad_request(format!("{path} is not a valid directory entry")));
                }
                link_entries.push((path, "dir", None));
            }
            _ => {
                return Err(FabError::bad_request(format!(
                    "{path} is not a file, directory or link"
                )));
            }
        }
    }
    if total > max_bytes {
        return Err(FabError::new(
            ErrorCode::TooLarge,
            format!(
                "manifest total bytes {total} exceeds the cap of one input, {max_bytes}. Send smaller --input folders in jobs of their own; a job reads no data file its node holds unless fab sends it"
            ),
        ));
    }
    validate_input_links(link_entries)?;
    Ok(files)
}

#[derive(Debug, Clone, Deserialize)]
struct BlobMeta {
    digest: String,
    project: String,
    size_bytes: u64,
    last_access_ms: u64,
}

/// Every blob and tar on the inputs' disk by "project/digest", read from it at start (`SourceStore::index_of`).
/// Deserialize: the index file of the releases before this one.
#[derive(Debug, Default, Deserialize)]
struct LruIndex {
    blobs: BTreeMap<String, BlobMeta>,
}

const OLD_INDEX_FILE: &str = "lru_index.json";

/// The (project, input digest) of every job not yet finished: the inputs the blob eviction must keep (FabService wires it
/// to the job store). An input digest names a manifest, whose file blobs it holds too, or a whole tar.
/// None means the live jobs could not be read, not that there are no holds.
pub type InputHolds = Arc<dyn Fn() -> Option<Vec<(String, String)>> + Send + Sync>;
/// (total, free) bytes of the disk holding a path (statvfs blocks and avail); None: unread.
pub type FreeProbe = Arc<dyn Fn(&Path) -> Option<(u64, u64)> + Send + Sync>;
/// How often an upload also sweeps the manifests for input.retention_min (a 7-day bound read to the hour).
const MANIFEST_SWEEP_EVERY_MS: u64 = 3_600_000;

#[derive(Debug, Default)]
struct PendingInputs {
    entries: BTreeMap<(String, String), usize>,
    /// Inputs currently being dropped (`(project, digest)` plus any manifest leaf blobs):
    /// blocks concurrent `hold_input_for_submit` and duplicate `input.drop` until `DropInputGuard` drops.
    dropping: BTreeSet<(String, String)>,
    /// Node-level digests (blobs/tars) currently being deleted across remote nodes (refcounted).
    dropping_node_digests: BTreeMap<String, usize>,
    // Change on each acquisition, even when the same input is acquired twice; otherwise an
    // admission could come and go while eviction is using an earlier live-job snapshot.
    revision: u64,
}

#[must_use = "keep the drop guard until remote node drops and hub unlink finish"]
#[derive(Debug)]
pub struct DropInputGuard<'a> {
    pending: &'a Mutex<PendingInputs>,
    keys: Vec<(String, String)>,
    node_digests: Vec<String>,
}

impl Drop for DropInputGuard<'_> {
    fn drop(&mut self) {
        let Ok(mut pending) = self.pending.lock() else { return };
        for k in &self.keys {
            pending.dropping.remove(k);
        }
        for d in &self.node_digests {
            if let Some(count) = pending.dropping_node_digests.get_mut(d) {
                *count -= 1;
                if *count == 0 {
                    pending.dropping_node_digests.remove(d);
                }
            }
        }
    }
}

/// Keeps input data available from before validation until submit publishes or refuses.
#[must_use = "keep the input hold until submit publishes or refuses"]
#[derive(Debug)]
pub struct SubmitInputHold<'a> {
    pending: &'a Mutex<PendingInputs>,
    input: (String, String),
}

impl Drop for SubmitInputHold<'_> {
    fn drop(&mut self) {
        let Ok(mut pending) = self.pending.lock() else { return };
        if let Some(count) = pending.entries.get_mut(&self.input) {
            *count -= 1;
            if *count == 0 {
                pending.entries.remove(&self.input);
            }
        }
    }
}

struct EvictionGuard<'a> {
    held: BTreeSet<String>,
    _pending: std::sync::MutexGuard<'a, PendingInputs>,
}

struct WriteSpace<'a> { reserved: &'a Mutex<u64>, bytes: u64 }
impl Drop for WriteSpace<'_> {
    fn drop(&mut self) {
        if let Ok(mut reserved) = self.reserved.lock() { *reserved -= self.bytes; }
    }
}

pub struct SourceStore {
    reserved_bytes: Mutex<u64>,
    pending_inputs: Mutex<PendingInputs>,
    repos_dir: PathBuf,
    inputs_dir: PathBuf,
    /// The root of inputs_dir is not this store's to make (input.store_dir).
    given: bool,
    store_max_bytes: u64,
    /// The cap of one input: one blob or tar, or the total file bytes of a manifest before deduplication.
    input_max_bytes: u64,
    retention_ms: u64,
    /// input.store_min_free_gb, in bytes: an upload first evicts what no live job holds to keep the inputs' disk at least
    /// this free, and refuses when it cannot. 0 (a bare store's): off; FabService sets the config's (with_input_limits).
    store_min_free_bytes: u64,
    /// The disk holding the inputs, read before an upload lands; None: unread, so an enabled floor refuses the write.
    free_probe: FreeProbe,
    manifests_swept_ms: Mutex<u64>,
    file_mode: u32,
    index: Mutex<LruIndex>,
    holds: Mutex<Option<InputHolds>>,
    /// The blob digests of each held manifest ("project/digest"), read once: a manifest's bytes are its digest.
    held_manifests: Mutex<BTreeMap<String, Arc<Vec<String>>>>,
    /// Why the last sweep kept everything (the live hold it could not expand), so the log says each cause once.
    deferred: Mutex<Option<String>>,
    /// Pack count above which `source_put` triggers background geometric repack (defaults to `SOURCE_COMPACT_PACKS`).
    compact_packs: usize,
    /// Read by each source.check and source.put for its whole call, written by `retire_repos` while it takes a store out.
    in_use: RwLock<()>,
}

impl SourceStore {
    pub fn new(
        repos_dir: PathBuf,
        inputs_dir: PathBuf,
        store_max_bytes: u64,
        file_mode: u32,
    ) -> Result<Self, FabError> {
        Self::open(repos_dir, inputs_dir, false, store_max_bytes, file_mode)
    }

    /// [`Self::new`] for an inputs' root that input.store_dir named: it stands, and this store never makes it, now or
    /// later, so a drive that goes away is not filled under its mount point.
    pub(crate) fn under_given_root(repos_dir: PathBuf, inputs_dir: PathBuf, store_max_bytes: u64, file_mode: u32) -> Result<Self, FabError> {
        Self::open(repos_dir, inputs_dir, true, store_max_bytes, file_mode)
    }

    fn open(
        repos_dir: PathBuf,
        inputs_dir: PathBuf,
        given: bool,
        store_max_bytes: u64,
        file_mode: u32,
    ) -> Result<Self, FabError> {
        fs::create_dir_all(&repos_dir)?;
        if !given { fs::create_dir_all(&inputs_dir)?; }
        let inputs_dir = std::path::absolute(inputs_dir)?;
        let index = Self::index_of(&inputs_dir);
        Ok(Self {
            repos_dir,
            inputs_dir,
            given,
            store_max_bytes,
            input_max_bytes: crate::DEFAULT_INPUT_MAX_BYTES,
            retention_ms: crate::DEFAULT_INPUT_RETENTION_MIN.saturating_mul(60_000),
            store_min_free_bytes: 0,
            free_probe: Arc::new(|p: &Path| fleetd_infra::fs::statvfs(p).ok().map(|s| (s.total, s.avail))),
            manifests_swept_ms: Mutex::new(0),
            reserved_bytes: Mutex::new(0),
            pending_inputs: Mutex::new(PendingInputs::default()),
            file_mode,
            index: Mutex::new(index),
            holds: Mutex::new(None),
            held_manifests: Mutex::new(BTreeMap::new()),
            deferred: Mutex::new(None),
            compact_packs: SOURCE_COMPACT_PACKS,
            in_use: RwLock::new(()),
        })
    }

    /// Make a folder of the inputs. Under a given root, only the parts below it: with the root gone this fails.
    fn make_input_dir(&self, dir: &Path) -> Result<(), FabError> {
        if !self.given { return Ok(fs::create_dir_all(dir)?); }
        let gone = |e: std::io::Error| FabError::internal(format!("input.store_dir {}: {e}. Is its drive mounted?", self.inputs_dir.display()));
        let mut at = self.inputs_dir.clone();
        for part in dir.strip_prefix(&self.inputs_dir).map_err(|_| FabError::internal("an input folder outside the input store"))? {
            at.push(part);
            match fs::create_dir(&at) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(gone(e)),
            }
        }
        Ok(())
    }

    /// The cap of one input, input.retention_min, and input.store_min_free_gb (FabConfig input_max_bytes,
    /// input_retention_min, input_store_min_free_gb).
    pub fn with_input_limits(mut self, input_max_bytes: u64, retention_min: u64, store_min_free_gb: u64) -> Self {
        self.input_max_bytes = input_max_bytes;
        self.retention_ms = retention_min.saturating_mul(60_000);
        self.store_min_free_bytes = store_min_free_gb.saturating_mul(1 << 30);
        self
    }

    #[cfg(test)]
    fn with_free_probe(mut self, min_free_bytes: u64, probe: FreeProbe) -> Self {
        self.store_min_free_bytes = min_free_bytes;
        self.free_probe = probe;
        self
    }

    #[cfg(test)]
    fn with_compact_packs(mut self, max_packs: usize) -> Self {
        self.compact_packs = max_packs;
        self
    }

    /// Index the store's blobs by mtime, or by a later use recorded in an older release's index.
    /// follows a link or leaves the mount. A directory that does not list is named and its blobs wait for a use or a restart.
    fn index_of(inputs_dir: &Path) -> LruIndex {
        let mut index = LruIndex::default();
        let now = now_ms();
        if let Err(e) = Self::index_dirs(inputs_dir, now, &mut index) {
            eprintln!("fabd: the inputs at {} did not all list ({e}): what was not read is not evicted until it is used", inputs_dir.display());
        }
        match read_regular(&inputs_dir.join(OLD_INDEX_FILE)).and_then(|raw| Ok(serde_json::from_slice::<LruIndex>(&raw)?)) {
            Ok(old) => for (key, was) in old.blobs {
                if let Some(m) = index.blobs.get_mut(&key) { m.last_access_ms = m.last_access_ms.max(was.last_access_ms.min(now)); }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("fabd: {OLD_INDEX_FILE} did not read ({e}): the inputs' use times are their mtimes"),
        }
        index
    }

    fn index_dirs(inputs_dir: &Path, now: u64, index: &mut LruIndex) -> std::io::Result<()> {
        let root = HeldDirectory::open(inputs_dir)?;
        let base = root.stat()?;
        let mut unread = Ok(());
        for project in root.read_dir()? {
            let project = project?.file_name();
            let Some(project) = project.to_str().filter(|p| Self::sanitize_segment(p).is_ok()) else { continue };
            let mut listed = LruIndex::default();
            let read = Self::child_dir(&root, project, &base).and_then(|dir| dir.map_or(Ok(()), |dir| Self::index_project(project, dir, &base, now, &mut listed)));
            match read {
                Ok(()) => index.blobs.extend(listed.blobs),
                Err(e) => unread = Err(std::io::Error::new(e.kind(), format!("project {project}: {e}"))),
            }
        }
        unread
    }

    fn index_project(project: &str, dir: HeldDirectory, base: &EntryStat, now: u64, index: &mut LruIndex) -> std::io::Result<()> {
        let Some(at) = Self::child_dir(&dir, "blobs", base)? else { return Ok(()) };
        for file in at.list_names()? {
            let Some(digest) = file.to_str().filter(|d| Self::validate_digest(d).is_ok()) else { continue };
            let st = match at.stat_child(&file) {
                Ok(st) => st,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if st.kind() != "regular file" || !st.matches_mount(base.dev, base.mnt_id) { continue; }
            let used_ms = i128::from(st.mtime) * 1000 + i128::from(st.mtime_nsec) / 1_000_000;
            index.blobs.insert(format!("{project}/{digest}"), BlobMeta {
                digest: digest.to_owned(), project: project.to_owned(), size_bytes: st.size,
                last_access_ms: u64::try_from(used_ms).unwrap_or(0).min(now),
            });
        }
        Ok(())
    }

    /// The child directory `name` on the inputs' own mount; None: no such directory here (absent, a file, a link, another mount).
    fn child_dir(at: &HeldDirectory, name: &str, base: &EntryStat) -> std::io::Result<Option<HeldDirectory>> {
        match at.open_dir_child(name.as_ref()) {
            Ok(d) => Ok(d.stat()?.matches_mount(base.dev, base.mnt_id).then_some(d)),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) || is_symlink_error(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Snapshot pending before live. If another submit acquired a hold in between, defer eviction.
    /// No lock is held over the job-store callback. Keep the returned fence through every unlink.
    /// Err(why): nothing may be unlinked now. A hold that will not expand keeps the whole store until its job ends, so
    /// its project and digest are named here, in the log once per cause and in the disk floor's refusal.
    fn eviction_guard(&self) -> Result<Result<EvictionGuard<'_>, String>, FabError> {
        let (inputs, revision) = {
            let pending = self.pending_inputs.lock().map_err(|_| FabError::internal("pending inputs lock poisoned"))?;
            (pending.entries.keys().cloned().collect(), pending.revision)
        };
        let held = match self.held_blob_keys(inputs) {
            Ok(held) => held,
            Err((category, detail)) => {
                // The floor refusal goes to an uploader, not necessarily the project holding this input.
                self.note_deferral(Some(detail.as_deref().unwrap_or(category)));
                return Ok(Err(category.to_owned()));
            }
        };
        let pending = self.pending_inputs.lock().map_err(|_| FabError::internal("pending inputs lock poisoned"))?;
        if pending.revision != revision { return Ok(Err("a submit took a hold while the holds were read".to_owned())); }
        self.note_deferral(None);
        Ok(Ok(EvictionGuard { held, _pending: pending }))
    }

    /// Says a new deferral cause, and the end of one, once each. -> whether it said anything.
    fn note_deferral(&self, why: Option<&str>) -> bool {
        let Ok(mut last) = self.deferred.lock() else { return false };
        if last.as_deref() == why { return false; }
        match why {
            Some(why) => eprintln!("fabd: input eviction deferred, nothing is unlinked: {why}"),
            None => eprintln!("fabd: input eviction resumes: every live input reads again"),
        }
        *last = why.map(str::to_owned);
        true
    }

    /// Keep concurrent blob chunks and atomic manifest replacements from spending the same free bytes.
    /// The lock serializes admission, not writes. Charge only until the write is visible to statvfs.
    fn keep_disk_floor(&self, current_key: &str, incoming: u64) -> Result<Option<WriteSpace<'_>>, FabError> {
        if self.store_min_free_bytes == 0 || incoming == 0 { return Ok(None); }
        let mut reserved = self.reserved_bytes.lock().map_err(|_| FabError::internal("input reservations lock poisoned"))?;
        let probe = || (self.free_probe)(&self.inputs_dir).ok_or_else(|| FabError::new(ErrorCode::Backpressure,
            "REFUSED BACKPRESSURE: cannot verify input.store_min_free_gb on the inputs disk"));
        let (total, mut free) = probe()?;
        let floor = self.store_min_free_bytes.min(total / 100 * 3);
        let required = floor.saturating_add(incoming).saturating_add(*reserved);
        let (mut evicted, mut deferred) = (0, None);
        if free < required && *reserved == 0 {
            match self.eviction_guard()? {
            Err(why) => deferred = Some(why),
            Ok(fence) => {
                let mut index = self.index.lock().map_err(|_| FabError::internal("lru lock poisoned"))?;
                let mut candidates: Vec<_> = index.blobs.iter().filter(|(k, _)| k.as_str() != current_key && !fence.held.contains(*k))
                    .map(|(k, m)| (m.last_access_ms, k.clone())).collect();
                candidates.sort_unstable();
                for (_, key) in candidates {
                    let Some(unlinked) = self.unlink_blob(&index.blobs[&key]) else { continue };
                    index.blobs.remove(&key);
                    if !unlinked { continue; }
                    evicted += 1;
                    // Open files and hard links can keep every block allocated. An index size is not a receipt.
                    let Some((_, after)) = (self.free_probe)(&self.inputs_dir) else { break };
                    if after <= free || after >= required { break; }
                    free = after;
                }
                free = probe()?.1;
            }
            }
        }
        if free < required {
            return Err(FabError::with_details(ErrorCode::Backpressure, format!(
                "REFUSED BACKPRESSURE: {} has {free} bytes free, {incoming} incoming, {} reserved, input.store_min_free_gb floor {floor} bytes after {evicted} eviction(s){}",
                self.inputs_dir.display(), *reserved, deferred.as_ref().map(|why| format!("; eviction deferred: {why}")).unwrap_or_default()),
                json!({ "reason": "input_store_min_free", "free_bytes": free, "incoming_bytes": incoming, "floor_bytes": floor, "evicted": evicted, "eviction_deferred": deferred, "rollback_setting": "input.store_min_free_gb" })));
        }
        *reserved += incoming;
        Ok(Some(WriteSpace { reserved: &self.reserved_bytes, bytes: incoming }))
    }

    /// Unlink a blob without following a directory link or claiming a missing file was freed.
    /// Some(true): unlinked. Some(false): no file is there (gone by other hands), so its index entry goes without freeing a
    /// byte; kept, its size would count against input.blob_store_max_bytes forever and every upload would evict the store's
    /// other unheld blobs. None: kept.
    fn unlink_blob(&self, m: &BlobMeta) -> Option<bool> {
        let there = |e: std::io::Error| (e.kind() == std::io::ErrorKind::NotFound).then_some(None);
        let child = |at: &HeldDirectory, name: &str| at.open_dir_child(name.as_ref()).map_or_else(there, |d| Some(Some(d)));
        if Self::sanitize_segment(&m.project).is_err() || Self::validate_digest(&m.digest).is_err() { return None; }
        let root = HeldDirectory::open(&self.inputs_dir).ok()?;
        let base = root.stat().ok()?;
        let Some(project) = child(&root, &m.project)? else { return Some(false) };
        let Some(blobs) = child(&project, "blobs")? else { return Some(false) };
        let name = std::ffi::OsStr::new(&m.digest);
        let st = match blobs.stat_child(name) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
            Err(_) => return None,
        };
        if st.kind() != "regular file" || !st.matches_mount(base.dev, base.mnt_id) { return None; }
        blobs.unlink_child(name, false).ok().map(|_| true)
    }

    /// Walk by pinned descriptor. Never descend into a link or mounted subtree.
    fn sweep_manifests(&self, held: &BTreeSet<String>, cutoff_ms: u64) {
        let Ok(root) = HeldDirectory::open(&self.inputs_dir) else { return };
        let (Ok(base), Ok(projects)) = (root.stat(), root.read_dir()) else { return };
        for project in projects.flatten() {
            let name = project.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(dir) = root.open_dir_child(name.as_ref()) else { continue };
            if !dir.stat().is_ok_and(|s| s.matches_mount(base.dev, base.mnt_id)) { continue; }
            let Ok(Some(at)) = Self::child_dir(&dir, "manifests", &base) else { continue };
            let Ok(files) = at.read_dir() else { continue };
            for f in files.flatten() {
                let file = f.file_name();
                let Some(digest) = file.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
                if Self::validate_digest(digest).is_err() || held.contains(&format!("{name}/{digest}")) { continue; }
                let Ok(st) = at.stat_child(&file) else { continue };
                if st.kind() != "regular file" || !st.matches_mount(base.dev, base.mnt_id) { continue; }
                let used_ms = i128::from(st.mtime) * 1000 + i128::from(st.mtime_nsec) / 1_000_000;
                if used_ms >= i128::from(cutoff_ms) { continue; }
                if at.unlink_child(&file, false).is_ok() {
                    if let Ok(mut cache) = self.held_manifests.lock() { cache.remove(&format!("{name}/{digest}")); }
                }
            }
        }
    }

    fn manifest_sweep_due(&self, now: u64) -> bool {
        let Ok(mut last) = self.manifests_swept_ms.lock() else { return false };
        if self.retention_ms == 0 || now.saturating_sub(*last) < MANIFEST_SWEEP_EVERY_MS { return false; }
        *last = now;
        true
    }

    /// Wire the live jobs' inputs to the eviction: a blob a queued, running or requeued job names is never evicted.
    pub fn set_input_holds(&self, holds: InputHolds) {
        if let Ok(mut slot) = self.holds.lock() { *slot = Some(holds); }
    }

    /// Expand pending and live holds outside the pending and index locks. An incomplete snapshot
    /// defers the entire sweep: even after restart a missing manifest may still hold file blobs.
    fn held_blob_keys(&self, mut inputs: BTreeSet<(String, String)>) -> Result<BTreeSet<String>, (&'static str, Option<String>)> {
        let holds = self.holds.lock().map_err(|_| ("the input holds lock is poisoned", None))?.clone();
        if let Some(holds) = holds {
            inputs.extend(holds().ok_or(("the live jobs could not be read", None))?);
        }
        let mut keys = BTreeSet::new();
        let mut cache = self.held_manifests.lock().map_err(|_| ("the held manifests lock is poisoned", None))?;
        let mut next = BTreeMap::new();
        for (project, digest) in inputs {
            let key = format!("{project}/{digest}");
            let blobs = if let Some(blobs) = cache.get(&key) {
                Some(Arc::clone(blobs))
            } else {
                // Only accept NotFound for a direct blob or tar visible before the manifest read.
                let direct = self.resolve_existing_blob(&project, &digest).is_ok_and(|blob| blob.is_some());
                match self.read_manifest(&project, &digest).and_then(|raw| validate_input_manifest(&raw, u64::MAX)) {
                    Ok(files) => Some(Arc::new(files.into_keys().collect::<Vec<_>>())),
                    Err(err) if direct && err.code == ErrorCode::NotFound => None,
                    Err(err) => return Err(("a live or pending input does not expand",
                        Some(format!("the input {key} of a live job or a pending submit does not expand: {}", err.message)))),
                }
            };
            if let Some(blobs) = blobs {
                keys.extend(blobs.iter().map(|b| format!("{project}/{b}")));
                next.insert(key.clone(), blobs);
            }
            keys.insert(key);
        }
        *cache = next;
        Ok(keys)
    }

    pub fn hold_input_for_submit(&self, project: &str, digest: &str) -> Result<SubmitInputHold<'_>, FabError> {
        let input = (Self::sanitize_segment(project)?.to_owned(), Self::validate_digest(digest)?.to_owned());
        let hold = {
            let mut pending = self.pending_inputs.lock().map_err(|_| FabError::internal("pending inputs lock poisoned"))?;
            if pending.dropping.contains(&input) || pending.dropping_node_digests.contains_key(&input.1) {
                return Err(FabError::new(
                    ErrorCode::Conflict,
                    format!("input '{digest}' in project '{project}' is currently being dropped"),
                ));
            }
            let revision = pending.revision.checked_add(1).ok_or_else(|| FabError::internal("pending input revision exhausted"))?;
            let count = pending.entries.get(&input).copied().unwrap_or(0).checked_add(1)
                .ok_or_else(|| FabError::internal("pending input refcount exhausted"))?;
            pending.entries.insert(input.clone(), count);
            pending.revision = revision;
            SubmitInputHold { pending: &self.pending_inputs, input }
        };
        if let Some((path, len)) = self.resolve_existing_blob(project, digest)? {
            self.check_input_size(len)?;
            if self.touch(project, digest, &path, len)? { return Ok(hold); }
        }
        let raw = match self.read_manifest(project, digest) {
            Ok(raw) => raw,
            Err(e) if e.code == ErrorCode::NotFound => {
                return Err(FabError::not_found(format!("INPUT_MISSING: fabd holds no input {digest} in project {project}; upload it first (input.put)")));
            }
            Err(e) => return Err(e),
        };
        let files = validate_input_manifest(&raw, self.input_max_bytes)?;
        {
            let pending = self.pending_inputs.lock().map_err(|_| FabError::internal("pending inputs lock poisoned"))?;
            for blob in files.keys() {
                if pending.dropping.contains(&(project.to_owned(), blob.clone()))
                    || pending.dropping_node_digests.contains_key(blob)
                {
                    return Err(FabError::new(
                        ErrorCode::Conflict,
                        format!("input '{digest}' in project '{project}' is currently being dropped"),
                    ));
                }
            }
        }
        let mut missing = 0usize;
        for (blob, size) in &files {
            if !self.use_blob(project, blob, *size)? { missing += 1; }
        }
        if missing > 0 {
            return Err(FabError::not_found(format!("INPUT_MISSING: fabd lacks {missing} file(s) of input {digest} in project {project}; send them first (input.blobs)")));
        }
        if let Some(path) = self.resolve_manifest_path(project, digest)? {
            let mut opts = OpenOptions::new();
            opts.write(true);
            open_no_follow(&path, &mut opts, true)?.set_modified(std::time::SystemTime::now())?;
        }
        Ok(hold)
    }

    fn sanitize_segment(seg: &str) -> Result<&str, FabError> {
        crate::path_segment(seg)
    }

    fn validate_digest(digest: &str) -> Result<&str, FabError> {
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(FabError::bad_request(format!(
                "invalid sha256 digest '{digest}'"
            )));
        }
        Ok(digest)
    }

    pub fn bare_repo_dir(&self, project: &str, repo: &str) -> Result<PathBuf, FabError> {
        Self::bare_repo_path(&self.repos_dir, project, repo)
    }

    pub(crate) fn bare_repo_path(
        repos_dir: &Path,
        project: &str,
        repo: &str,
    ) -> Result<PathBuf, FabError> {
        let p = Self::sanitize_segment(project)?;
        let r = Self::sanitize_segment(repo)?;
        Ok(repos_dir.join(p).join(format!("{r}.git")))
    }

    pub(crate) fn use_repos(&self, project: &str) -> Result<std::sync::RwLockReadGuard<'_, ()>, FabError> {
        let used = self.in_use.read().map_err(|_| FabError::internal("source store lock poisoned"))?;
        // fail-open-allow: only a folder not made yet is passed over; every other error refuses the call.
        match fs::File::open(self.repos_dir.join(Self::sanitize_segment(project)?)) {
            Ok(dir) => dir.set_modified(std::time::SystemTime::now())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // its first upload makes it
            Err(e) => return Err(e.into()),
        }
        Ok(used)
    }

    pub(crate) fn retire_repos(&self, now: i64, keep_s: i64, idle_since: &dyn Fn(&str) -> Result<i64, String>, over: &dyn Fn() -> bool, did: &mut crate::retention::Swept) {
        const ASIDE: &str = ".retired-";
        let before = now.saturating_sub(keep_s);
        let names = match crate::retention::open_dir(&self.repos_dir).and_then(|d| d.list_names()) {
            Ok(names) => names,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => { did.kept.push(format!("every source store stays, {} does not read: {e}", self.repos_dir.display())); return; }
        };
        for name in names {
            if over() { return; }
            let Some(name) = name.to_str() else { continue };
            // A store taken aside by a round that ended before it was gone.
            if name.starts_with(ASIDE) {
                if did.list.is_none() { let _ = fs::remove_dir_all(self.repos_dir.join(name)); }
                continue;
            }
            if Self::sanitize_segment(name).is_err() || !idle_since(name).is_ok_and(|at| at < before) { continue; }
            let dir = self.repos_dir.join(name);
            let Some(tree) = Self::idle_store(&dir, before) else { continue };
            if did.listed(&["source store", name, "", &fleetd_infra::time::epoch_ts(tree.newest), &tree.bytes.to_string()]) {
                did.repos += 1;
                did.repo_bytes += tree.bytes;
                continue;
            }
            let aside = self.repos_dir.join(format!("{ASIDE}{name}"));
            {
                // Never wait: an upload can take minutes, and every check behind a waiting writer would wait with it.
                let Ok(_alone) = self.in_use.try_write() else { continue };
                // Both witnesses again, now that no check or upload runs.
                let untouched = fs::symlink_metadata(&dir).and_then(|m| m.modified()).ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|t| i64::try_from(t.as_secs()).is_ok_and(|s| s < before));
                if !untouched || !idle_since(name).is_ok_and(|at| at < before) || fs::rename(&dir, &aside).is_err() { continue; }
            }
            did.repos += 1;
            did.repo_bytes += tree.bytes;
            eprintln!("fabd: retention: removed the source store of project {name} ({} bytes): no submit for {} days", tree.bytes, keep_s / 86_400);
            if let Err(e) = fs::remove_dir_all(&aside) { did.kept.push(format!("{} was not removed: {e}", aside.display())); }
        }
    }

    /// The tree at `dir` when nothing in it was written since `before` and it holds only caches of uploads.
    fn idle_store(dir: &Path, before: i64) -> Option<crate::retention::Tree> {
        let held = crate::retention::open_dir(dir).ok()?;
        let tree = crate::retention::Tree::of(&held).ok().filter(|t| t.newest < before && !t.keep && !t.odd)?;
        let stores: Vec<PathBuf> = held.list_names().ok()?.into_iter().filter(|n| n.to_string_lossy().ends_with(".git")).map(|n| dir.join(n)).collect();
        let caches = |bare: &PathBuf| {
            let mut refs = Command::new("git");
            refs.arg("--git-dir").arg(bare).args(["for-each-ref", "--format=%(refname)"]);
            // git can end 0 and only warn that it left out a broken ref.
            run_git_bounded(&mut refs, SOURCE_GIT_TIMEOUT).is_ok_and(|got| got.ok() && got.err.is_empty()
                && got.out_text().lines().all(|r| ["refs/fab-tips/", "refs/fabd/tips/", "refs/fabd/land/"].iter().any(|c| r.starts_with(c))))
        };
        (!stores.is_empty() && stores.iter().all(caches)).then_some(tree)
    }

    fn source_path(&self, project: &str, repo: &str, rev: &str) -> Result<PathBuf, FabError> {
        let v = Self::sanitize_segment(rev)?;
        Ok(self.bare_repo_dir(project, repo)?.join(format!("{v}.pack")))
    }

    fn git_tree_of(bare: &Path, rev: &str) -> Option<String> {
        Self::git_tree_of_bounded(bare, rev, "git", SOURCE_GIT_TIMEOUT)
    }

    fn git_tree_of_bounded(bare: &Path, rev: &str, git_exe: &str, timeout: Duration) -> Option<String> {
        if rev.is_empty() || rev.starts_with('-') || rev.contains('\0') || !bare.join("HEAD").exists() {
            return None;
        }
        let mut cmd = Command::new(git_exe);
        cmd.arg("--git-dir")
            .arg(bare)
            .args(["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{tree}}")]);
        let out = run_git_bounded(&mut cmd, timeout).ok()?;
        if !out.ok() {
            return None;
        }
        let tree = out.out_text().trim().to_owned();
        if tree.is_empty() {
            None
        } else {
            Some(tree)
        }
    }

    /// `objects` are what the client asks the store holds: on a miss the reply's `objects_held` names those of the first max(object_haves_max, ancestor_haves_max) it holds, in the asked order.
    #[allow(clippy::too_many_arguments)]
    pub fn source_check(
        &self,
        project: &str,
        repo: &str,
        rev: &str,
        pack_threads: u32,
        object_haves_max: usize,
        ancestor_haves_max: usize,
        objects: &[String],
    ) -> Result<Value, FabError> {
        let bare = self.bare_repo_dir(project, repo)?;
        let path = self.source_path(project, repo, rev)?;
        let _used = self.use_repos(project)?;
        let tree = Self::git_tree_of(&bare, rev);
        let present = tree.is_some() || path.exists();
        let size = if path.exists() { fs::metadata(&path)?.len() } else { 0 };
        let origin = if tree.is_some() { "store" } else { "miss" };
        // Only a miss uploads, so only a miss reads the haves (a job submit's check of a held tip pays nothing).
        let haves = if tree.is_none() { Self::held_tips(&bare, "git", SOURCE_GIT_TIMEOUT) } else { Vec::new() };
        let mut reply = json!({ "project": project, "repo": repo, "rev": rev, "present": present, "size_bytes": size, "tree": tree, "origin": origin, "haves": haves, "pack_threads": pack_threads, "object_haves_max": object_haves_max, "ancestor_haves_max": ancestor_haves_max });
        if tree.is_none() && !objects.is_empty() {
            let asked = &objects[..objects.len().min(object_haves_max.max(ancestor_haves_max))];
            reply["objects_held"] = json!(Self::objects_held(&bare, asked, "git", SOURCE_GIT_TIMEOUT));
        }
        Ok(reply)
    }

    fn objects_held(bare: &Path, asked: &[String], git_exe: &str, timeout: Duration) -> Vec<String> {
        let asked: Vec<&str> = asked.iter().map(String::as_str)
            .filter(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())).collect();
        if asked.is_empty() || !bare.join("HEAD").exists() {
            return Vec::new();
        }
        let input: String = asked.iter().map(|id| format!("{id}\n")).collect();
        let mut cmd = Command::new(git_exe);
        cmd.arg("--git-dir").arg(bare).args(["cat-file", "--batch-check"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_TERMINAL_PROMPT", "0");
        match fleetd_infra::child::capped(&mut cmd, Some(input.as_bytes()), timeout, SOURCE_GIT_MAX_BYTES) {
            Ok(out) if out.finished() && out.ok() => out.out_text().lines()
                .filter_map(|line| line.split_once(' ').filter(|(_, rest)| !rest.starts_with("missing")).map(|(id, _)| id))
                .filter(|id| asked.contains(id))
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn held_tips(bare: &Path, git_exe: &str, timeout: Duration) -> Vec<String> {
        if !bare.join("HEAD").exists() {
            return Vec::new();
        }
        let mut cmd = Command::new(git_exe);
        // Dates from the commit graph the roll-up writes (fleetd_infra::gitstore): `for-each-ref --sort` inflates every tip.
        cmd.arg("--git-dir").arg(bare).args([
            "rev-list",
            "--no-walk=sorted",
            "--ignore-missing",
            &format!("--max-count={SOURCE_HAVES_MAX}"),
            "--glob=refs/fab-tips",
            "--glob=refs/fabd/tips",
        ]);
        match run_git_bounded(&mut cmd, timeout) {
            Ok(out) if out.ok() => out
                .out_text()
                .lines()
                .filter(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn holds_bundle_heads(bare: &Path, bundle: &Path, git_exe: &str, timeout: Duration) -> bool {
        let mut list = Command::new(git_exe);
        list.arg("--git-dir").arg(bare).args(["bundle", "list-heads"]).arg(bundle);
        let Ok(got) = run_git_bounded(&mut list, timeout) else { return false };
        if !got.ok() {
            return false;
        }
        let heads: Vec<String> = String::from_utf8_lossy(&got.out).lines()
            .filter_map(|line| line.split(' ').next().map(str::to_owned)).collect();
        !heads.is_empty() && heads.iter().all(|head| {
            head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit()) && {
                let mut probe = Command::new(git_exe);
                probe.arg("--git-dir").arg(bare).args(["cat-file", "-e", &format!("{head}^{{commit}}")]);
                run_git_bounded(&mut probe, timeout).map(|r| r.ok()).unwrap_or(false)
            }
        })
    }

    pub fn source_put(&self, project: &str, repo: &str, rev: &str, bytes: &[u8]) -> Result<Value, FabError> {
        self.source_put_bounded(project, repo, rev, bytes, "git", SOURCE_GIT_TIMEOUT, SOURCE_UNBUNDLE_TIMEOUT)
    }

    #[allow(clippy::too_many_arguments)]
    fn source_put_bounded(
        &self,
        project: &str,
        repo: &str,
        rev: &str,
        bytes: &[u8],
        git_exe: &str,
        git_timeout: Duration,
        unbundle_timeout: Duration,
    ) -> Result<Value, FabError> {
        let bare = self.bare_repo_dir(project, repo)?;
        let rev = Self::sanitize_segment(rev)?;
        if rev.starts_with('-') {
            return Err(FabError::bad_request(format!("invalid source rev '{rev}'")));
        }
        let _used = self.use_repos(project)?;
        let digest = sha256_hex(bytes);
        if bytes.starts_with(b"# v2 git bundle\n") || bytes.starts_with(b"# v3 git bundle\n") {
            fs::create_dir_all(&bare)?;
            let ingest = LockGuard::exclusive_until(&bare.join("fabd-ingest.lock"), std::time::Instant::now() + unbundle_timeout, Duration::from_millis(50))
                .map_err(|err| FabError::internal(format!("source store busy past {}s: {err}", unbundle_timeout.as_secs())))?;
            if !bare.join("HEAD").exists() {
                let mut init = Command::new(git_exe);
                init.args(["init", "--bare", "--quiet"]).arg(&bare);
                let got = run_git_bounded(&mut init, git_timeout)?;
                if !got.ok() { return Err(FabError::internal("git init --bare failed")); }
            }
            sweep_dead_uploads(&bare);
            let nonce = random_bytes::<8>().map(|b| hex_encode(&b))?;
            let bundle_path = bare.join(format!("upload-{}-{nonce}.bundle", std::process::id()));
            replace_atomic(&bundle_path, bytes, ReplaceOptions { mode: self.file_mode }).map_err(|err| FabError::internal(format!("source bundle write: {err}")))?;
            // a bundle whose every head the store already holds (a resend, a sibling's same commit) is not unbundled again
            let unbundle_res = if Self::holds_bundle_heads(&bare, &bundle_path, git_exe, git_timeout) {
                Ok(None)
            } else {
                let mut unbundle_cmd = Command::new(git_exe);
                unbundle_cmd.arg("--git-dir").arg(&bare).args(["bundle", "unbundle"]).arg(&bundle_path);
                run_git_bounded(&mut unbundle_cmd, unbundle_timeout).map(Some)
            };
            let _ = fs::remove_file(&bundle_path);
            if let Some(unbundle) = unbundle_res? {
                if !unbundle.ok() { return Err(FabError::bad_request(format!("git bundle unbundle failed: {}", unbundle.err_text().trim()))); }
            }
            let tree = Self::git_tree_of_bounded(&bare, rev, git_exe, git_timeout).ok_or_else(|| FabError::bad_request(format!("the bundle does not hold {rev}")))?;
            let mut upd = Command::new(git_exe);
            upd.arg("--git-dir").arg(&bare).args(["update-ref", &format!("refs/fab-tips/{rev}"), rev]);
            let _ = run_git_bounded(&mut upd, git_timeout);
            drop(ingest); // The background graph step must not race its own uploader for this lock.
            compact_later(&bare, git_exe, self.compact_packs);
            return Ok(json!({ "project": project, "repo": repo, "rev": rev, "tip": rev, "sha256": digest, "tree": tree, "size_bytes": bytes.len() }));
        }
        let path = self.source_path(project, repo, rev)?;
        if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
        replace_atomic(&path, bytes, ReplaceOptions { mode: self.file_mode }).map_err(|err| FabError::internal(format!("source pack replace: {err}")))?;
        Ok(json!({ "project": project, "repo": repo, "rev": rev, "tip": rev, "sha256": digest, "tree": "", "size_bytes": bytes.len() }))
    }

    fn blob_paths(&self, project: &str, digest: &str) -> Result<(PathBuf, PathBuf), FabError> {
        let (p, d) = (Self::sanitize_segment(project)?, Self::validate_digest(digest)?);
        let dir = self.inputs_dir.join(p).join("blobs");
        Ok((dir.join(d), dir.join(format!("{d}.part"))))
    }

    fn regular_file_meta(path: &Path) -> Result<Option<fs::Metadata>, FabError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => Ok(Some(meta)),
            Ok(_) => Err(FabError::from(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "blob target is not a regular file",
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn resolve_existing_blob(&self, project: &str, digest: &str) -> Result<Option<(PathBuf, u64)>, FabError> {
        let (path, _) = self.blob_paths(project, digest)?;
        Ok(Self::regular_file_meta(&path)?.map(|meta| (path, meta.len())))
    }

    fn resolve_existing_part(&self, project: &str, digest: &str) -> Result<Option<u64>, FabError> {
        let (_, part) = self.blob_paths(project, digest)?;
        Ok(Self::regular_file_meta(&part)?.map(|meta| meta.len()))
    }

    /// Check which digests are already present or partially uploaded (`.part` offset).
    pub fn input_have(&self, project: &str, digests: &[String]) -> Result<Value, FabError> {
        let (mut have, mut partial, mut missing) = (Vec::new(), BTreeMap::new(), Vec::new());
        for d in digests {
            let held = match self.resolve_existing_blob(project, d)? {
                Some((path, len)) => self.touch(project, d, &path, len)?,
                None => false,
            };
            if held {
                have.push(d.clone());
            } else if let Some(len) = self.resolve_existing_part(project, d)? {
                partial.insert(d.clone(), len);
            } else {
                missing.push(d.clone());
            }
        }
        Ok(json!({ "project": project, "have": have, "partial": partial, "missing": missing }))
    }

    fn check_input_size(&self, bytes: u64) -> Result<(), FabError> {
        if bytes > self.input_max_bytes {
            return Err(FabError::new(ErrorCode::TooLarge, format!("{bytes} bytes exceeds the cap of one input, {}", self.input_max_bytes)));
        }
        Ok(())
    }

    /// Upload a full or ranged chunk into `<digest>.part`, resuming from `offset`.
    pub fn put_blob_range(&self, project: &str, digest: &str, offset: u64, total_size: u64, data: &[u8]) -> Result<Value, FabError> {
        self.check_input_size(total_size)?;
        let (final_path, part_path) = self.blob_paths(project, digest)?;
        if let Some(parent) = final_path.parent() { self.make_input_dir(parent)?; }
        let lock_path = final_path.with_extension("lock");
        let guard = LockGuard::exclusive_until(
            &lock_path,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(5),
        )?;
        match fs::symlink_metadata(&final_path) {
            Ok(meta) if meta.file_type().is_file() => {
                let size = meta.len();
                self.check_input_size(size)?;
                drop(guard);
                self.keep_uploaded(project, digest, &final_path, size)?;
                return Ok(json!({ "digest": digest, "complete": true, "received_bytes": size, "total_size": size, "deduplicated": true }));
            }
            Ok(_) => {
                return Err(FabError::from(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "blob target is not a regular file",
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let current_len = match fs::symlink_metadata(&part_path) {
            Ok(meta) if meta.file_type().is_file() => meta.len(),
            Ok(_) => {
                return Err(FabError::from(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "blob .part target is not a regular file",
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        if offset > current_len {
            return Err(FabError::bad_request(format!(
                "range offset {offset} exceeds current .part length {current_len}"
            )));
        }

        let new_end = offset.saturating_add(data.len() as u64);
        if new_end > total_size { return Err(FabError::bad_request(format!("chunk end {new_end} exceeds declared total_size {total_size}"))); }
        if current_len > total_size { return Err(FabError::bad_request("partial input exceeds declared total_size")); }
        let space = self.keep_disk_floor(&format!("{project}/{digest}"), new_end.saturating_sub(current_len))?;
        {
            let mut opts = OpenOptions::new();
            opts.create(true).read(true).write(true).truncate(false);
            let mut f = open_no_follow(&part_path, &mut opts, true)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        drop(space);
        let received = fs::symlink_metadata(&part_path)?.len();
        if received < total_size {
            return Ok(json!({ "digest": digest, "complete": false, "received_bytes": received, "total_size": total_size }));
        }
        // Hashed a piece at a time: an input is larger than fabd may hold in memory.
        let mut run = Sha256Running::new();
        let mut part = open_no_follow(&part_path, OpenOptions::new().read(true), true)?;
        let mut buf = [0u8; 65_536];
        loop {
            let n = part.read(&mut buf)?;
            if n == 0 { break; }
            run.update(&buf[..n]);
        }
        let actual_digest = run.hexdigest();
        if actual_digest != digest {
            let _ = fs::remove_file(&part_path);
            return Err(FabError::bad_request(format!("blob sha256 mismatch: expected {digest}, computed {actual_digest}")));
        }
        fs::rename(&part_path, &final_path)?;
        drop(guard);
        self.keep_uploaded(project, digest, &final_path, received)?;
        let evicted = self.evict_past_limits(project, digest)?;
        Ok(json!({ "digest": digest, "complete": true, "received_bytes": received, "total_size": total_size, "evicted": evicted }))
    }

    fn manifest_path(&self, project: &str, digest: &str) -> Result<PathBuf, FabError> {
        let (p, d) = (Self::sanitize_segment(project)?, Self::validate_digest(digest)?);
        Ok(self.inputs_dir.join(p).join("manifests").join(format!("{d}.json")))
    }

    fn resolve_manifest_path(&self, project: &str, digest: &str) -> Result<Option<PathBuf>, FabError> {
        let path = self.manifest_path(project, digest)?;
        Ok(Self::regular_file_meta(&path)?.map(|_| path))
    }

    /// Read raw manifest bytes from `inputs/<project>/manifests/<sha>.json`.
    pub fn read_manifest(&self, project: &str, digest: &str) -> Result<Vec<u8>, FabError> {
        let Some(path) = self.resolve_manifest_path(project, digest)? else {
            return Err(FabError::not_found(format!(
                "manifest '{digest}' not found in project '{project}'"
            )));
        };
        match read_regular(&path) {
            Ok(b) => Ok(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(FabError::not_found(format!(
                "manifest '{digest}' not found in project '{project}'"
            ))),
            Err(e) => Err(e.into()),
        }
    }

    pub fn input_have_manifest(&self, project: &str, sha256: &str) -> Result<Value, FabError> {
        let raw = match self.read_manifest(project, sha256) {
            Ok(raw) => raw,
            Err(err) if err.code == crate::ErrorCode::NotFound => {
                return Ok(json!({
                    "manifest": false,
                    "missing": [],
                    "chunk_bytes": DEFAULT_INPUT_CHUNK_BYTES,
                    "blob_ranges": true,
                    "received": {},
                    "busy": [],
                    "writer_timeout_s": DEFAULT_INPUT_READ_TIMEOUT_S,
                }));
            }
            Err(err) => return Err(FabError::internal(format!("read input manifest: {err}"))),
        };
        let files = validate_input_manifest(&raw, self.input_max_bytes)?;
        let (mut missing, mut received) = (Vec::new(), BTreeMap::new());
        for (blob_sha, expected_size) in files {
            if !self.use_blob(project, &blob_sha, expected_size)? {
                missing.push(blob_sha.clone());
                if let Some(have) = self.resolve_existing_part(project, &blob_sha)? {
                    if have > expected_size {
                        return Err(FabError::bad_request(format!(
                            "partial blob {blob_sha} exceeds manifest size {expected_size}"
                        )));
                    }
                    if have > 0 {
                        received.insert(blob_sha, have);
                    }
                }
            }
        }
        Ok(json!({
            "manifest": true,
            "missing": missing,
            "chunk_bytes": DEFAULT_INPUT_CHUNK_BYTES,
            "blob_ranges": true,
            "received": received,
            "busy": [],
            "writer_timeout_s": DEFAULT_INPUT_READ_TIMEOUT_S,
        }))
    }

    /// Store exact raw `fabd-input-2` manifest bytes under `sha256` after verifying digest and entries,
    /// returning the `input.have` state for the stored manifest.
    pub fn put_manifest_raw(&self, project: &str, sha256: &str, raw: &[u8], max_bytes: u64) -> Result<Value, FabError> {
        let sha256 = Self::validate_digest(sha256)?;
        if sha256_hex(raw) != sha256 {
            return Err(FabError::bad_request(format!("these bytes are not sha256 {sha256}")));
        }
        validate_input_manifest(raw, max_bytes.min(self.input_max_bytes))?;
        let path = self.manifest_path(project, sha256)?;
        if let Some(parent) = path.parent() {
            self.make_input_dir(parent)?;
        }
        let space = self.keep_disk_floor(&format!("{project}/{sha256}"), raw.len() as u64)?;
        replace_atomic(&path, raw, ReplaceOptions { mode: self.file_mode })
            .map_err(|err| FabError::internal(format!("input manifest replace: {err}")))?;
        drop(space);
        let mut reply = self.input_have_manifest(project, sha256)?;
        if let Some(obj) = reply.as_object_mut() {
            obj.insert("project".to_owned(), json!(project));
            obj.insert("manifest_id".to_owned(), json!(sha256));
            obj.insert("size_bytes".to_owned(), json!(raw.len()));
        }
        Ok(reply)
    }

    /// Report a completed tar or the offset that `put_blob_range` can actually resume.
    pub fn input_check_tar(&self, project: &str, sha256: &str, size: Option<u64>, cap: u64) -> Result<Value, FabError> {
        let (final_path, part_path) = self.blob_paths(project, sha256)?;
        if let Some(meta) = Self::regular_file_meta(&final_path)? {
            self.check_input_size(meta.len())?;
            if self.touch(project, sha256, &final_path, meta.len())? { return Ok(json!({ "held": true })); }
        }
        let have = Self::regular_file_meta(&part_path)?.map_or(0, |m| m.len());
        if let Some(s) = size {
            check_archive_cap(s, cap)?;
            self.check_input_size(s)?;
        }
        Ok(json!({ "held": false, "have": have, "chunk_bytes": DEFAULT_INPUT_CHUNK_BYTES }))
    }

    pub fn put_manifest(&self, project: &str, manifest: &Value) -> Result<Value, FabError> {
        let p = Self::sanitize_segment(project)?;
        let dir = self.inputs_dir.join(p).join("manifests");
        self.make_input_dir(&dir)?;
        let bytes = serde_json::to_vec(manifest)?;
        // The JSON RPC also accepts legacy metadata. Only a DATA manifest names files to materialize.
        if manifest.get("format").and_then(Value::as_str) == Some(INPUT_MANIFEST_FORMAT) {
            validate_input_manifest(&bytes, self.input_max_bytes)?;
        }
        let digest = sha256_hex(&bytes);
        let _space = self.keep_disk_floor(&format!("{project}/{digest}"), bytes.len() as u64)?;
        replace_atomic(
            &dir.join(format!("{digest}.json")),
            &bytes,
            ReplaceOptions { mode: self.file_mode },
        )
        .map_err(|err| FabError::internal(format!("input manifest replace: {err}")))?;
        Ok(json!({ "project": project, "manifest_id": digest, "size_bytes": bytes.len() }))
    }

    fn touch(&self, project: &str, digest: &str, path: &Path, size_bytes: u64) -> Result<bool, FabError> {
        let mut guard = self.index.lock().map_err(|_| FabError::internal("lru lock poisoned"))?;
        let now = now_ms();
        match open_no_follow(path, OpenOptions::new().read(true), true).and_then(|f| f.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(now))) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        guard.blobs.entry(format!("{project}/{digest}"))
            .and_modify(|m| m.last_access_ms = now)
            .or_insert_with(|| BlobMeta { digest: digest.to_owned(), project: project.to_owned(), size_bytes, last_access_ms: now });
        Ok(true)
    }

    /// Whether a manifest's file is held at the size it names, marked used if so.
    fn use_blob(&self, project: &str, digest: &str, size: u64) -> Result<bool, FabError> {
        match self.resolve_existing_blob(project, digest)? {
            Some((path, len)) if len == size => self.touch(project, digest, &path, len),
            _ => Ok(false),
        }
    }

    fn keep_uploaded(&self, project: &str, digest: &str, path: &Path, size_bytes: u64) -> Result<(), FabError> {
        if self.touch(project, digest, path, size_bytes)? { return Ok(()); }
        Err(FabError::not_found(format!("blob '{digest}' of project '{project}' was evicted as its upload ended; send it again")))
    }

    fn evict_past_limits(&self, project: &str, digest: &str) -> Result<Vec<String>, FabError> {
        let current_key = format!("{project}/{digest}");
        let now = now_ms();
        let cutoff = now.saturating_sub(self.retention_ms);
        let expired = |k: &String, m: &BlobMeta| self.retention_ms > 0 && *k != current_key && m.last_access_ms < cutoff;
        let manifests_due = self.manifest_sweep_due(now);
        {
            let guard = self.index.lock().map_err(|_| FabError::internal("lru lock poisoned"))?;
            if !manifests_due && guard.blobs.values().map(|b| b.size_bytes).sum::<u64>() <= self.store_max_bytes && !guard.blobs.iter().any(|(k, m)| expired(k, m)) {
                return Ok(Vec::new());
            }
        }
        let Ok(fence) = self.eviction_guard()? else {
            if manifests_due { *self.manifests_swept_ms.lock().map_err(|_| FabError::internal("manifest sweep lock poisoned"))? = 0; }
            return Ok(Vec::new());
        };
        let held = &fence.held;
        if manifests_due { self.sweep_manifests(held, cutoff); }
        let mut guard = self.index.lock().map_err(|_| FabError::internal("lru lock poisoned"))?;
        let mut total: u64 = guard.blobs.values().map(|b| b.size_bytes).sum();
        let mut evicted = Vec::new();
        let mut candidates: Vec<_> = guard.blobs.iter().filter(|(k, _)| *k != &current_key && !held.contains(*k))
            .map(|(k, m)| (m.last_access_ms, k.clone())).collect();
        candidates.sort_unstable();
        for (_, key) in candidates {
            let m = &guard.blobs[&key];
            if total <= self.store_max_bytes && !expired(&key, m) { break; }
            let Some(unlinked) = self.unlink_blob(m) else { continue };
            total = total.saturating_sub(m.size_bytes);
            if unlinked { evicted.push(m.digest.clone()); }
            guard.blobs.remove(&key);
        }
        Ok(evicted)
    }

    /// A manifest drop keeps blobs named by other manifests. A leaf drop must stop at the first reference.
    /// Walk again at finalization: a new manifest can arrive while the submit fence spans node I/O.
    fn check_drop_references(
        &self, project: &str, mdir: &HeldDirectory, base: &EntryStat, target: DropTarget<'_>,
    ) -> Result<BTreeSet<String>, FabError> {
        let mut other_refs = BTreeSet::new();
        for entry in mdir.read_dir()? {
            let file = entry?.file_name();
            let Some(other_dig) = file.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
            if matches!(target, DropTarget::Manifest(d) if d == other_dig) || Self::validate_digest(other_dig).is_err() { continue; }
            let st = match mdir.stat_child(&file) {
                Ok(st) => st,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if st.kind() != "regular file" || !st.matches_mount(base.dev, base.mnt_id) { continue; }
            let other_raw = self.read_manifest(project, other_dig)?;
            let other_files = validate_input_manifest(&other_raw, u64::MAX)?;
            match target {
                DropTarget::Manifest(_) => other_refs.extend(other_files.into_keys()),
                DropTarget::Leaf(digest) if other_files.contains_key(digest) => {
                    return Err(FabError::new(
                        ErrorCode::Conflict,
                        format!("input blob '{digest}' in project '{project}' is referenced by manifest '{other_dig}'; drop that manifest instead"),
                    ));
                }
                DropTarget::Leaf(_) => {}
            }
        }
        Ok(other_refs)
    }

    /// Inspect and plan ending one kept input (`digest`) in `project` WITHOUT unlinking anything on the hub,
    /// returning an RAII [`DropInputGuard`] that blocks concurrent `hold_input_for_submit` (and duplicate drops)
    /// across remote node drop I/O without holding any mutex.
    /// Refuses live/pending job holds and referenced leaf blobs with `Conflict`, and excludes any blob or tar
    /// held by another project (either in active job fences or stored on disk under another project's hub store).
    pub fn plan_drop_input(&self, project: &str, digest: &str) -> Result<(DropInputPlan, DropInputGuard<'_>), FabError> {
        self.plan_drop(project, digest, true)
    }

    /// [`Self::plan_drop_input`] for an answer only: nothing is fenced, so no submit is refused for it.
    pub fn preview_drop_input(&self, project: &str, digest: &str) -> Result<DropInputPlan, FabError> {
        self.plan_drop(project, digest, false).map(|(plan, _)| plan)
    }

    fn plan_drop(&self, project: &str, digest: &str, hold: bool) -> Result<(DropInputPlan, DropInputGuard<'_>), FabError> {
        let project = Self::sanitize_segment(project)?;
        let digest = Self::validate_digest(digest)?;
        let mut fence = match self.eviction_guard()? {
            Ok(fence) => fence,
            Err(why) => return Err(FabError::new(ErrorCode::Conflict, format!("input drop deferred: {why}"))),
        };
        let key = format!("{project}/{digest}");
        if fence.held.contains(&key) {
            return Err(FabError::new(
                ErrorCode::Conflict,
                format!("input '{digest}' in project '{project}' is held by a live or pending job"),
            ));
        }
        let root_pair = (project.to_owned(), digest.to_owned());
        if fence._pending.dropping.contains(&root_pair) {
            return Err(FabError::new(
                ErrorCode::Conflict,
                format!("input '{digest}' in project '{project}' is already being dropped"),
            ));
        }
        let held_on_other: BTreeSet<String> = fence
            .held
            .iter()
            .filter_map(|k| k.split_once('/'))
            .filter(|(p, _)| *p != project)
            .map(|(_, d)| d.to_owned())
            .collect();

        let root = HeldDirectory::open(&self.inputs_dir)?;
        let base = root.stat()?;
        let proj_dir = Self::child_dir(&root, project, &base)?;
        let manifests_dir = match proj_dir.as_ref() {
            Some(pd) => Self::child_dir(pd, "manifests", &base)?,
            None => None,
        };
        let blobs_dir = match proj_dir.as_ref() {
            Some(pd) => Self::child_dir(pd, "blobs", &base)?,
            None => None,
        };
        let manifest_file = format!("{digest}.json");
        let has_manifest = manifests_dir.as_ref().is_some_and(|dir| {
            dir.stat_child(manifest_file.as_ref())
                .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id))
        });

        let (plan, mut drop_keys) = if has_manifest {
            let mdir = manifests_dir.as_ref().expect("checked");
            let raw = self.read_manifest(project, digest)?;
            let target_files = validate_input_manifest(&raw, u64::MAX)?;
            let other_refs = self.check_drop_references(project, mdir, &base, DropTarget::Manifest(digest))?;
            let mut candidate_blobs = Vec::new();
            let mut shared_blobs_kept = 0usize;
            for blob_sha in target_files.into_keys() {
                let bkey = format!("{project}/{blob_sha}");
                if other_refs.contains(&blob_sha) || fence.held.contains(&bkey) {
                    shared_blobs_kept += 1;
                } else {
                    candidate_blobs.push(blob_sha);
                }
            }
            let shared_other = Self::other_projects_held_digests(&root, &base, project, &held_on_other, &candidate_blobs)?;
            let node_blobs: Vec<String> = candidate_blobs.iter().filter(|b| !shared_other.contains(*b)).cloned().collect();
            let mut keys = vec![root_pair.clone()];
            for b in &candidate_blobs {
                let pair = (project.to_owned(), b.clone());
                if fence._pending.dropping.contains(&pair) {
                    return Err(FabError::new(
                        ErrorCode::Conflict,
                        format!("input '{digest}' in project '{project}' shares blob '{b}' with an in-flight drop"),
                    ));
                }
                keys.push(pair);
            }
            (
                DropInputPlan {
                    found_on_hub: true,
                    shared_blobs_kept,
                    node_blobs,
                    node_tars: Vec::new(),
                },
                keys,
            )
        } else {
            let (mut has_blob, mut has_part) = (false, false);
            if let Some(ref bdir) = blobs_dir {
                has_blob = bdir
                    .stat_child(digest.as_ref())
                    .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id));
                let part_name = format!("{digest}.part");
                has_part = bdir
                    .stat_child(part_name.as_ref())
                    .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id));
                if has_blob || has_part {
                    if let Some(ref mdir) = manifests_dir {
                        self.check_drop_references(project, mdir, &base, DropTarget::Leaf(digest))?;
                    }
                }
            }

            let one = [digest.to_owned()];
            let shared_other = Self::other_projects_held_digests(&root, &base, project, &held_on_other, &one)?;
            let (node_blobs, node_tars) = if shared_other.contains(digest) {
                (Vec::new(), Vec::new())
            } else {
                (vec![digest.to_owned()], vec![digest.to_owned()])
            };
            (
                DropInputPlan {
                    found_on_hub: has_blob || has_part,
                    shared_blobs_kept: 0,
                    node_blobs,
                    node_tars,
                },
                vec![root_pair.clone()],
            )
        };

        drop_keys.sort();
        drop_keys.dedup();
        let mut node_digests: Vec<String> = plan
            .node_blobs
            .iter()
            .chain(plan.node_tars.iter())
            .cloned()
            .collect();
        node_digests.sort();
        node_digests.dedup();
        if !hold { (drop_keys, node_digests) = (Vec::new(), Vec::new()); }
        for k in &drop_keys {
            fence._pending.dropping.insert(k.clone());
        }
        for d in &node_digests {
            *fence._pending.dropping_node_digests.entry(d.clone()).or_insert(0) += 1;
        }
        drop(fence);
        let guard = DropInputGuard {
            pending: &self.pending_inputs,
            keys: drop_keys,
            node_digests,
        };
        Ok((plan, guard))
    }

    /// Return the subset of `candidates` held by any project other than `skip_project`, checking both active
    /// job fences (`held_on_other`) and on-disk blobs/manifests stored under sibling project directories.
    fn other_projects_held_digests(
        root: &HeldDirectory,
        base: &EntryStat,
        skip_project: &str,
        held_on_other: &BTreeSet<String>,
        candidates: &[String],
    ) -> Result<BTreeSet<String>, FabError> {
        let mut shared: BTreeSet<String> = candidates
            .iter()
            .filter(|d| held_on_other.contains(*d))
            .cloned()
            .collect();
        if shared.len() == candidates.len() {
            return Ok(shared);
        }
        for entry in root.read_dir()? {
            let entry = entry?;
            let fname = entry.file_name();
            let Some(other_proj) = fname.to_str() else { continue };
            if other_proj == skip_project || other_proj.starts_with('.') { continue; }
            let Some(other_dir) = Self::child_dir(root, other_proj, base)? else { continue };
            let other_blobs = Self::child_dir(&other_dir, "blobs", base)?;
            let other_manifests = Self::child_dir(&other_dir, "manifests", base)?;
            for cand in candidates {
                if shared.contains(cand) { continue; }
                let has_blob = other_blobs.as_ref().is_some_and(|dir| {
                    dir.stat_child(cand.as_ref())
                        .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id))
                });
                let has_manifest = !has_blob && other_manifests.as_ref().is_some_and(|dir| {
                    let mf = format!("{cand}.json");
                    dir.stat_child(mf.as_ref())
                        .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id))
                });
                if has_blob || has_manifest {
                    shared.insert(cand.clone());
                }
            }
            if shared.len() == candidates.len() {
                break;
            }
        }
        Ok(shared)
    }

    /// End one kept input (`digest`) in `project` immediately: refuses while any live or pending job holds it,
    /// removes its manifest (and blobs unreferenced by any other manifest in `project`) or its direct tar/blob,
    /// and reports which blobs were dropped so callers can drop them from node hot stores too.
    pub fn drop_input(&self, project: &str, digest: &str) -> Result<DropInputOutcome, FabError> {
        let project = Self::sanitize_segment(project)?;
        let digest = Self::validate_digest(digest)?;
        let fence = match self.eviction_guard()? {
            Ok(fence) => fence,
            Err(why) => return Err(FabError::new(ErrorCode::Conflict, format!("input drop deferred: {why}"))),
        };
        let key = format!("{project}/{digest}");
        if fence.held.contains(&key) {
            return Err(FabError::new(
                ErrorCode::Conflict,
                format!("input '{digest}' in project '{project}' is held by a live or pending job"),
            ));
        }
        let held_blobs_on_other_projects: BTreeSet<String> = fence
            .held
            .iter()
            .filter_map(|k| k.split_once('/'))
            .filter(|(p, _)| *p != project)
            .map(|(_, d)| d.to_owned())
            .collect();

        let root = HeldDirectory::open(&self.inputs_dir)?;
        let base = root.stat()?;
        let Some(proj_dir) = Self::child_dir(&root, project, &base)? else {
            return Ok(DropInputOutcome {
                found_on_hub: false,
                manifest_removed: false,
                tar_removed: false,
                dropped_blobs: Vec::new(),
                shared_blobs_kept: 0,
                held_blobs_on_other_projects,
            });
        };

        let manifests_dir = Self::child_dir(&proj_dir, "manifests", &base)?;
        let blobs_dir = Self::child_dir(&proj_dir, "blobs", &base)?;
        let manifest_file = format!("{digest}.json");
        let has_manifest = manifests_dir.as_ref().is_some_and(|dir| {
            dir.stat_child(manifest_file.as_ref())
                .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id))
        });

        if has_manifest {
            let mdir = manifests_dir.as_ref().expect("checked");
            let raw = self.read_manifest(project, digest)?;
            let target_files = validate_input_manifest(&raw, u64::MAX)?;
            let other_refs = self.check_drop_references(project, mdir, &base, DropTarget::Manifest(digest))?;
            mdir.unlink_child(manifest_file.as_ref(), false)?;
            if let Ok(mut cache) = self.held_manifests.lock() {
                cache.remove(&key);
            }
            let mut dropped_blobs = Vec::new();
            let mut shared_blobs_kept = 0usize;
            let mut guard = self.index.lock().map_err(|_| FabError::internal("lru lock poisoned"))?;
            for blob_sha in target_files.into_keys() {
                let bkey = format!("{project}/{blob_sha}");
                if other_refs.contains(&blob_sha) || fence.held.contains(&bkey) {
                    shared_blobs_kept += 1;
                    continue;
                }
                if let Some(ref bdir) = blobs_dir {
                    Self::unlink_regular_in_dir(bdir, &blob_sha, &base)?;
                    Self::unlink_regular_in_dir(bdir, &format!("{blob_sha}.part"), &base)?;
                }
                guard.blobs.remove(&bkey);
                dropped_blobs.push(blob_sha);
            }
            return Ok(DropInputOutcome {
                found_on_hub: true,
                manifest_removed: true,
                tar_removed: false,
                dropped_blobs,
                shared_blobs_kept,
                held_blobs_on_other_projects,
            });
        }

        if let Some(ref bdir) = blobs_dir {
            let has_blob = bdir
                .stat_child(digest.as_ref())
                .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id));
            let part_name = format!("{digest}.part");
            let has_part = bdir
                .stat_child(part_name.as_ref())
                .is_ok_and(|st| st.kind() == "regular file" && st.matches_mount(base.dev, base.mnt_id));
            if has_blob || has_part {
                if let Some(ref mdir) = manifests_dir {
                    self.check_drop_references(project, mdir, &base, DropTarget::Leaf(digest))?;
                }
                if has_blob { Self::unlink_regular_in_dir(bdir, digest, &base)?; }
                if has_part { Self::unlink_regular_in_dir(bdir, &part_name, &base)?; }
                let mut guard = self.index.lock().map_err(|_| FabError::internal("lru lock poisoned"))?;
                guard.blobs.remove(&key);
                return Ok(DropInputOutcome {
                    found_on_hub: true,
                    manifest_removed: false,
                    tar_removed: has_blob,
                    dropped_blobs: Vec::new(),
                    shared_blobs_kept: 0,
                    held_blobs_on_other_projects,
                });
            }
        }

        Ok(DropInputOutcome {
            found_on_hub: false,
            manifest_removed: false,
            tar_removed: false,
            dropped_blobs: Vec::new(),
            shared_blobs_kept: 0,
            held_blobs_on_other_projects,
        })
    }

    fn unlink_regular_in_dir(dir: &HeldDirectory, name: &str, base: &EntryStat) -> Result<bool, FabError> {
        let os = std::ffi::OsStr::new(name);
        let st = match dir.stat_child(os) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if st.kind() != "regular file" || !st.matches_mount(base.dev, base.mnt_id) {
            return Ok(false);
        }
        match dir.unlink_child(os, false) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

}

enum DropTarget<'a> {
    Manifest(&'a str),
    Leaf(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropInputPlan {
    pub found_on_hub: bool,
    pub shared_blobs_kept: usize,
    pub node_blobs: Vec<String>,
    pub node_tars: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropInputOutcome {
    pub found_on_hub: bool,
    pub manifest_removed: bool,
    pub tar_removed: bool,
    pub dropped_blobs: Vec<String>,
    pub shared_blobs_kept: usize,
    pub held_blobs_on_other_projects: BTreeSet<String>,
}

pub fn data_host_rpc_error(host: &str, rpc: &str, timed_out: bool, caller_timeout_s: Option<u64>, ssh_timeout_s: u64, detail: &str) -> FabError {
    if timed_out {
        let deadline = match caller_timeout_s { Some(s) if s > 0 => format!("caller SSH deadline ({s}s)"), _ => format!("ssh.timeout_s ({ssh_timeout_s}s)") };
        FabError::new(ErrorCode::DataHostTimeout, format!("data host {host} (node.data_host): {rpc} did not finish before {deadline}; remote completion unknown"))
    } else {
        FabError::new(ErrorCode::DataHostUnavailable, format!("data host {host} (node.data_host): {detail}"))
    }
}

pub fn check_archive_cap(bytes: u64, cap_bytes: u64) -> Result<(), FabError> {
    if cap_bytes == 0 { return Err(FabError::bad_request("pack_max_bytes must be a positive integer")); }
    if bytes > cap_bytes {
        return Err(FabError::new(ErrorCode::TooLarge, format!("archive of {bytes} bytes exceeds pack_max_bytes cap ({cap_bytes}); refusing upload without shortening window")));
    }
    Ok(())
}


impl SourceStore {
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier};

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-fab-sources-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn concurrent_put_blob_range_same_digest_does_not_race_on_part() {
        let dir = scratch("blob-race");
        let store = Arc::new(
            SourceStore::new(dir.join("repos"), dir.join("inputs"), 64 * 1024 * 1024, 0o600).unwrap(),
        );
        for round in 0..16u32 {
            let payload = vec![(round & 0xff) as u8; 32 * 1024];
            let digest = sha256_hex(&payload);
            let barrier = Arc::new(Barrier::new(8));
            let mut handles = Vec::new();
            for _ in 0..8 {
                let s = Arc::clone(&store);
                let b = Arc::clone(&barrier);
                let d = digest.clone();
                let p = payload.clone();
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    s.put_blob_range("proj", &d, 0, p.len() as u64, &p)
                        .expect("concurrent same-digest upload must succeed cleanly");
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_blob_refuses_symlinked_blob_file() {
        let dir = scratch("blob-symlink");
        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1024 * 1024, 0o600).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SECRET").unwrap();
        let digest = sha256_hex(b"SECRET");
        let (final_path, _) = store.blob_paths("proj", &digest).unwrap();
        fs::create_dir_all(final_path.parent().unwrap()).unwrap();
        symlink(&victim, &final_path).unwrap();
        assert!(store.resolve_existing_blob("proj", &digest).is_err(), "a symlinked blob is refused");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hang_timeout_wave2_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    fn kill_pid_if_present(pid_file: &Path) {
        if let Ok(text) = fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
    }

    fn wait_pid(pid_file: &Path, limit: Duration) -> Option<i32> {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if let Some(pid) = fs::read_to_string(pid_file).ok().and_then(|t| t.trim().parse().ok()) {
                return Some(pid);
            }
            thread::park_timeout(Duration::from_millis(5));
        }
        None
    }

    fn proc_dead(pid: i32, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            let state = fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                return true;
            }
            thread::park_timeout(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn sources_put_bounds_stalling_git_and_kills_grandchild() {
        let dir = std::env::temp_dir().join(format!("sources-wave2-sentinel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("git.pid");
        let stub = dir.join("fake-git");
        fs::write(
            &stub,
            format!("#!/bin/sh\nsleep 60 & echo $! > {}\nwait\n", pid_file.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&stub, perms).unwrap();
        let stub_str = stub.to_string_lossy().into_owned();

        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 20, 0o600).unwrap();
        let stub_c = stub_str.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(store.source_put_bounded(
                "proj",
                "repo",
                "abc123",
                b"# v2 git bundle\nfake\n",
                &stub_c,
                Duration::from_millis(250),
                Duration::from_millis(250),
            ));
        });
        // The wait is for the result itself; the 250 ms bounds inside bound how long it takes, never the test's patience.
        let res = match crate::testwait::seen(|| rx.try_recv().ok()) {
            Some(r) => r,
            None => {
                kill_pid_if_present(&pid_file);
                let _ = fs::remove_dir_all(&dir);
                panic!("SourceStore::source_put_bounded never ended on stalling git (a wait lasts crate::testwait::HANG)");
            }
        };
        let pid = wait_pid(&pid_file, Duration::from_secs(1)).expect("grandchild pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert!(res.is_err(), "stalling git must fail, got {res:?}");
        assert!(dead, "stalling git grandchild {pid} must be killed");

        let bare = dir.join("repos/proj/repo.git");
        fs::create_dir_all(&bare).unwrap();
        fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let _ = fs::remove_file(&pid_file);
        let tree = SourceStore::git_tree_of_bounded(&bare, "abc123", &stub_str, Duration::from_millis(250));
        let pid2 = wait_pid(&pid_file, Duration::from_secs(1)).expect("rev-parse grandchild pid recorded");
        let dead2 = proc_dead(pid2, Duration::from_secs(1));
        if !dead2 {
            let _ = Command::new("kill").args(["-9", &pid2.to_string()]).status();
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(tree.is_none(), "stalling rev-parse must return None, got {tree:?}");
        assert!(dead2, "stalling rev-parse grandchild {pid2} must be killed");
    }
}

#[cfg(test)]
mod source_compact_tests {
    use super::*;
    use std::time::Instant;

    const BAR: usize = 32;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(cwd).env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn uploads_past_compact_packs_roll_the_store_up_and_keep_every_tip() {
        assert_eq!(SOURCE_COMPACT_PACKS, BAR);
        const TEST_BAR: usize = 4;
        let dir = std::env::temp_dir().join(format!("fab-source-compact-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 20, 0o600)
            .unwrap()
            .with_compact_packs(TEST_BAR);
        let mut tips = Vec::new();
        for i in 0..=TEST_BAR {
            fs::write(src.join(format!("f{i}.txt")), format!("upload {i}\n")).unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "-q", "-m", &format!("c{i}")]);
            let tip = git(&src, &["rev-parse", "HEAD"]);
            let bundle = dir.join(format!("b{i}.bundle"));
            git(&src, &["bundle", "create", &bundle.to_string_lossy(), "main"]);
            store.source_put("p", "r", &tip, &fs::read(&bundle).unwrap()).expect("source_put");
            tips.push(tip);
        }
        let bare = store.bare_repo_dir("p", "r").unwrap();
        let pack_count = |bare: &Path| fs::read_dir(bare.join("objects").join("pack")).unwrap()
            .filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().ends_with(".pack")).count();
        // One deadline for the whole wait, and the pack-count loop burns it: on a loaded node the loop runs to expiry and
        // the lock wait behind it is already expired, so `exclusive_until` takes its one immediate attempt, finds the
        // roll-up still holding the lock and the assert reads a store mid-repack. Each wait gets its own full deadline
        // instead.
        let deadline = Instant::now() + Duration::from_secs(30);
        while pack_count(&bare) > TEST_BAR && Instant::now() < deadline {
            std::thread::park_timeout(Duration::from_millis(10));
        }
        // the roll-up holds its lock until git is done: wait for it before reading the store
        let _quiet = LockGuard::exclusive_until(&bare.join("fabd-compact.lock"), Instant::now() + Duration::from_secs(30), Duration::from_millis(50)).unwrap();
        let packs = pack_count(&bare);
        assert!(packs <= 2, "{} uploads left {packs} packs; the store was never rolled up", TEST_BAR + 1);
        for tip in &tips {
            git(&bare, &["cat-file", "-e", &format!("{tip}^{{commit}}")]);
        }
        assert_eq!(fs::read_dir(bare.join("refs/fab-tips")).map_or(0, |d| d.count()), 0, "a tip still lies in a file of its own");
        assert!(bare.join("objects/info/commit-graphs").is_dir(), "no commit graph was written");
        let mut held = SourceStore::held_tips(&bare, "git", SOURCE_GIT_TIMEOUT);
        held.sort();
        tips.sort();
        assert_eq!(held, tips, "the haves name every packed tip");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resent_bundle_whose_heads_the_store_holds_adds_no_pack() {
        let dir = std::env::temp_dir().join(format!("fab-source-resend-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        fs::write(src.join("a.txt"), "a\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "a"]);
        let tip = git(&src, &["rev-parse", "HEAD"]);
        let bundle = dir.join("a.bundle");
        git(&src, &["bundle", "create", &bundle.to_string_lossy(), "main"]);
        let bytes = fs::read(&bundle).unwrap();
        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 20, 0o600).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let store = std::sync::Arc::new(store);
        let handles: Vec<_> = (0..4).map(|_| {
            let (s, b, t, by) = (std::sync::Arc::clone(&store), std::sync::Arc::clone(&barrier), tip.clone(), bytes.clone());
            std::thread::spawn(move || { b.wait(); s.source_put("p", "r", &t, &by).expect("source_put") })
        }).collect();
        for h in handles {
            assert_eq!(h.join().unwrap()["tip"], tip);
        }
        let bare = store.bare_repo_dir("p", "r").unwrap();
        assert_eq!(fleetd_infra::gitstore::pack_count(&bare), 1, "four puts of one held tip, at once, must unbundle it once");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The next ingest under the store's lock removes every upload bundle it finds there, and still takes its own tip.
    #[test]
    fn an_ingest_removes_upload_bundles_a_dead_ingest_left_in_the_store() {
        let dir = std::env::temp_dir().join(format!("fab-source-orphans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 20, 0o600).unwrap();
        let put = |i: usize| {
            fs::write(src.join(format!("f{i}.txt")), format!("upload {i}\n")).unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "-q", "-m", &format!("c{i}")]);
            let tip = git(&src, &["rev-parse", "HEAD"]);
            let bundle = dir.join(format!("o{i}.bundle"));
            git(&src, &["bundle", "create", &bundle.to_string_lossy(), "main"]);
            store.source_put("p", "r", &tip, &fs::read(&bundle).unwrap()).expect("source_put");
            tip
        };
        put(0);
        let bare = store.bare_repo_dir("p", "r").unwrap();
        let orphans = [bare.join("upload-4135666-5b832b9399dc680b.bundle"), bare.join("upload-284806-7cf4759a5cda8048.bundle")];
        for o in &orphans {
            fs::write(o, b"# v2 git bundle\n").unwrap();
        }
        let tip = put(1);
        for o in &orphans {
            assert!(!o.exists(), "{} outlived the next ingest under the store's lock", o.display());
        }
        git(&bare, &["cat-file", "-e", &format!("{tip}^{{commit}}")]);
        let left: Vec<_> = fs::read_dir(&bare).unwrap().filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".bundle")).collect();
        assert!(left.is_empty(), "bundles left in the store: {left:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod source_haves_tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn source_check_names_held_tips_so_a_child_uploads_as_its_delta() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("fab-source-haves-{}-{nanos}", std::process::id()));
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "--quiet"]);
        // About 1 MB that does not compress: the history a store already holds.
        let mut bulk = String::new();
        let mut seed = sha256_hex(b"bulk");
        for _ in 0..16_000 {
            seed = sha256_hex(seed.as_bytes());
            bulk.push_str(&seed);
            bulk.push('\n');
        }
        fs::write(work.join("bulk.txt"), &bulk).unwrap();
        git(&work, &["add", "bulk.txt"]);
        git(&work, &["commit", "--quiet", "-m", "parent"]);
        let parent = git(&work, &["rev-parse", "HEAD"]);
        fs::write(work.join("child.txt"), "one small change\n").unwrap();
        git(&work, &["add", "child.txt"]);
        git(&work, &["commit", "--quiet", "-m", "child"]);
        let child = git(&work, &["rev-parse", "HEAD"]);

        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 20, 0o600).unwrap();
        let full = dir.join("full.bundle");
        git(&work, &["update-ref", "refs/fabc/parent", &parent]);
        git(&work, &["bundle", "create", "--quiet", full.to_str().unwrap(), "refs/fabc/parent"]);
        let full_bytes = fs::read(&full).unwrap();
        store.source_put("p", "r", &parent, &full_bytes).expect("first upload");

        // What fabclient ShipSource does: ask, then bundle the tip past every have its checkout holds.
        let check = store.source_check("p", "r", &child, 1, 0, 0, &[]).unwrap();
        assert!(check["tree"].is_null(), "the child is not held yet: {check}");
        let haves: Vec<String> = check["haves"].as_array().expect("haves is a list").iter().filter_map(|h| h.as_str().map(str::to_owned)).collect();
        assert_eq!(haves, vec![parent.clone()], "source.check must name the tips the store holds");
        let thin = dir.join("thin.bundle");
        let ref_name = format!("refs/fabc/{child}");
        git(&work, &["update-ref", &ref_name, &child]);
        let mut args = vec!["bundle".to_owned(), "create".to_owned(), "--quiet".to_owned(), thin.to_str().unwrap().to_owned(), ref_name];
        args.extend(haves.iter().map(|h| format!("^{h}")));
        git(&work, &args.iter().map(String::as_str).collect::<Vec<_>>());
        let thin_bytes = fs::read(&thin).unwrap();
        assert!(
            thin_bytes.len() * 20 < full_bytes.len(),
            "the child's upload must be its delta: {} bytes against a whole bundle of {}",
            thin_bytes.len(),
            full_bytes.len()
        );
        let put = store.source_put("p", "r", &child, &thin_bytes).expect("the store resolves the thin bundle's prerequisite");
        assert_eq!(put["tree"], json!(git(&work, &["rev-parse", &format!("{child}^{{tree}}")])));

        // A held tip asks for nothing, and the next miss names both tips, newest first.
        assert_eq!(store.source_check("p", "r", &child, 1, 0, 0, &[]).unwrap()["haves"], json!([]));
        let miss = store.source_check("p", "r", &"0".repeat(40), 1, 0, 0, &[]).unwrap();
        let named: Vec<&str> = miss["haves"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(named.len(), 2, "{miss}");
        assert!(named.contains(&child.as_str()) && named.contains(&parent.as_str()), "{miss}");
        let _ = fs::remove_dir_all(&dir);
    }
    // It answers that now, bounded by its settings.
    #[test]
    fn source_check_answers_which_asked_ancestors_the_store_holds() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("fab-source-ancestors-{}-{nanos}", std::process::id()));
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "--quiet"]);
        let store = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 20, 0o600).unwrap();
        let put = |name: &str, rev: &str| {
            let bundle = dir.join(format!("{name}.bundle"));
            git(&work, &["update-ref", &format!("refs/fabc/{name}"), rev]);
            git(&work, &["bundle", "create", "--quiet", bundle.to_str().unwrap(), &format!("refs/fabc/{name}")]);
            store.source_put("p", "r", rev, &fs::read(&bundle).unwrap()).expect("upload");
        };
        // The old ancestor, committed long ago, so every later tip outranks it among the haves.
        fs::write(work.join("old.txt"), "old\n").unwrap();
        git(&work, &["add", "old.txt"]);
        let old_tree = git(&work, &["write-tree"]);
        let dated = Command::new("git").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"]).arg(&work)
            .args(["commit-tree", "-m", "old", &old_tree]).output().expect("git runs");
        assert!(dated.status.success(), "{}", String::from_utf8_lossy(&dated.stderr));
        let old = String::from_utf8_lossy(&dated.stdout).trim().to_owned();
        put("old", &old);
        // More unrelated tips than one check names, each newer than the ancestor.
        for n in 0..SOURCE_HAVES_MAX + 1 {
            fs::write(work.join("old.txt"), format!("unrelated {n}\n")).unwrap();
            git(&work, &["add", "old.txt"]);
            let tree = git(&work, &["write-tree"]);
            let tip = git(&work, &["commit-tree", "-m", &format!("unrelated {n}"), &tree]);
            put(&format!("unrelated-{n}"), &tip);
        }
        let child = git(&work, &["commit-tree", "-p", &old, "-m", "child", &old_tree]);
        let grandchild = git(&work, &["commit-tree", "-p", &child, "-m", "grandchild", &old_tree]);

        let asked = vec![child.clone(), old.clone(), "not-a-sha".to_owned(), "0".repeat(40)];
        let check = store.source_check("p", "r", &grandchild, 1, 0, 16, &asked).unwrap();
        let haves: Vec<&str> = check["haves"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(haves.len(), SOURCE_HAVES_MAX, "{check}");
        assert!(!haves.contains(&old.as_str()), "the ancestor is outside the newest haves: {check}");
        assert_eq!(check["objects_held"], json!([old]), "the store names the asked ancestor it holds: {check}");
        assert_eq!(check["ancestor_haves_max"], json!(16));
        // The settings bound what is read: one asked object, the child, which the store lacks.
        let bounded = store.source_check("p", "r", &grandchild, 1, 0, 1, &asked).unwrap();
        assert_eq!(bounded["objects_held"], json!([]), "{bounded}");
        // Asked nothing, it answers no objects_held; a held tip reads nothing.
        assert!(store.source_check("p", "r", &grandchild, 1, 0, 16, &[]).unwrap().get("objects_held").is_none());
        assert!(store.source_check("p", "r", &old, 1, 0, 16, &asked).unwrap().get("objects_held").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod input_holds_teeth {
    use super::*;

    fn store(label: &str) -> (PathBuf, SourceStore) {
        let dir = std::env::temp_dir().join(format!("fab_input_holds_{label}_{}", hex_encode(&random_bytes::<6>().unwrap())));
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 100, 0o600).expect("store");
        (dir, s)
    }

    fn put(s: &SourceStore, bytes: &[u8]) -> String {
        let d = sha256_hex(bytes);
        s.put_blob_range("p", &d, 0, bytes.len() as u64, bytes).expect("put blob");
        d
    }

    fn has(s: &SourceStore, d: &str) -> bool {
        s.resolve_existing_blob("p", d).expect("resolve").is_some()
    }

    #[test]
    fn a_live_jobs_input_blobs_outlive_the_lru_budget_and_a_lacking_input_refuses_the_submit() {
        for hold in [false, true] {
            let (dir, s) = store(if hold { "live" } else { "unheld" });
            let x = put(&s, &[b'x'; 60]);
            let raw = json!({ "format": INPUT_MANIFEST_FORMAT, "entries": [["a.txt", "file", 0o644, x, 60]] }).to_string();
            let m = sha256_hex(raw.as_bytes());
            s.put_manifest_raw("p", &m, raw.as_bytes(), 1 << 20).expect("manifest");
            drop(s.hold_input_for_submit("p", &m).expect("the submit finds its input whole"));
            if hold {
                let held = m.clone();
                s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), held.clone())])));
            }
            let y = put(&s, &[b'y'; 60]);
            assert!(has(&s, &y), "the new blob stays");
            assert_eq!(has(&s, &x), hold, "120 bytes of a 100 budget: x goes only when no live job's input names it (hold {hold})");
            let again = s.hold_input_for_submit("p", &m);
            if hold {
                drop(again.expect("held: a resubmit finds its input whole"));
            } else {
                let err = again.expect_err("x was evicted: the submit refuses at once");
                assert!(err.message.contains("INPUT_MISSING: fabd lacks 1 file(s) of input"), "{}", err.message);
            }
            let err = s.hold_input_for_submit("p", &"0".repeat(64)).expect_err("no such input");
            assert!(err.message.contains("INPUT_MISSING: fabd holds no input"), "{}", err.message);
            assert!(s.pending_inputs.lock().unwrap().entries.is_empty(), "a refused submit must release its hold");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_restart_defers_eviction_until_a_live_manifest_can_be_read_again() {
        let (dir, s) = store("restart-held");
        let x = put(&s, &[b'x'; 60]);
        let raw = json!({ "format": INPUT_MANIFEST_FORMAT, "entries": [["a.txt", "file", 0o644, x, 60]] }).to_string();
        let m = sha256_hex(raw.as_bytes());
        s.put_manifest_raw("p", &m, raw.as_bytes(), 1 << 20).unwrap();
        drop(s.hold_input_for_submit("p", &m).unwrap());
        let path = s.resolve_manifest_path("p", &m).unwrap().unwrap();
        drop(s);

        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 100, 0o600).unwrap();
        let held = m.clone();
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), held.clone())])));
        fs::rename(&path, dir.join("offline")).unwrap();
        let y = put(&s, &[b'y'; 60]);
        assert!(has(&s, &x), "a missing manifest is not evidence of a direct blob hold");
        let why = s.deferred.lock().unwrap().clone().expect("a deferred sweep says so");
        assert!(why.contains(&format!("p/{m}")), "the cause names the project and the digest: {why}");
        let s = s.with_free_probe(1000, Arc::new(|_| Some((1 << 40, 1060))));
        let refused = s.keep_disk_floor("other/incoming", 61).map(|_| ()).expect_err("the floor holds");
        assert!(refused.message.contains("eviction deferred"));
        for text in [&refused.message, &format!("{:?}", refused.details)] {
            assert!(!text.contains(" p/") && !text.contains(&m), "an uploader never sees another project's identity: {text}");
        }
        assert!(!s.note_deferral(Some(&why)), "one cause is said once, not on every upload");
        fs::rename(dir.join("offline"), &path).unwrap();
        put(&s, &[b'z'; 60]);
        assert!(!has(&s, &y), "eviction resumes once the live hold expands");
        assert!(s.deferred.lock().unwrap().is_none(), "the end of a deferral clears its cause");
        drop(s.hold_input_for_submit("p", &m).expect("the live input is still complete"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unavailable_live_snapshot_defers_budget_and_floor_eviction_until_recovery() {
        let (dir, s) = store("snapshot");
        let s = s.with_free_probe(1000, Arc::new(|_| Some((1 << 40, 1060))));
        let x = put(&s, &[b'x'; 60]);
        let live = Arc::new(Mutex::new(None));
        let jobs = Arc::clone(&live);
        s.set_input_holds(Arc::new(move || jobs.lock().unwrap().clone()));

        let y = put(&s, &[b'y'; 60]);
        assert!(has(&s, &x), "over budget is not permission to evict without a snapshot");
        let refused = s.keep_disk_floor("incoming", 61).map(|_| ()).expect_err("the floor holds");
        assert_eq!(refused.code, ErrorCode::Backpressure);
        assert!(refused.message.contains("eviction deferred: the live jobs could not be read"), "{}", refused.message);
        assert!(has(&s, &x) && has(&s, &y), "the floor must refuse without unlinking");

        *live.lock().unwrap() = Some(Vec::new());
        put(&s, &[b'z'; 60]);
        assert!(!has(&s, &x) && !has(&s, &y), "a known empty snapshot allows eviction again");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_index_entry_whose_blob_is_gone_leaves_the_index_and_spares_the_other_blobs() {
        let (dir, s) = store("gone");
        let x = put(&s, &[b'x'; 60]);
        s.index.lock().unwrap().blobs.get_mut(&format!("p/{x}")).unwrap().last_access_ms = 0;
        fs::remove_file(s.blob_paths("p", &x).unwrap().0).unwrap();
        let y = put(&s, &[b'y'; 30]);
        assert!(!s.index.lock().unwrap().blobs.contains_key(&format!("p/{x}")), "the vanished blob leaves the index");
        put(&s, &[b'z'; 30]);
        assert!(has(&s, &y), "60 live bytes of a 100 budget: no phantom bytes may evict y");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_manifest_blobs_stay_until_the_last_admission_releases_them() {
        let (dir, s) = store("pending-holds");
        let x = put(&s, &[b'x'; 60]);
        let raw = json!({ "format": INPUT_MANIFEST_FORMAT, "entries": [["a.txt", "file", 0o644, x, 60]] }).to_string();
        let m = sha256_hex(raw.as_bytes());
        s.put_manifest_raw("p", &m, raw.as_bytes(), 1 << 20).expect("manifest");

        let first = s.hold_input_for_submit("p", &m).expect("first admission");
        let second = s.hold_input_for_submit("p", &m).expect("second admission");
        drop(first);
        let y = put(&s, &[b'y'; 60]);
        put(&s, &[b'z'; 60]);
        assert!(has(&s, &x), "a pending submit still needs its manifest's blob");
        assert!(!has(&s, &y), "unheld blobs remain evictable during admissions");

        drop(second);
        put(&s, &[b'w'; 60]);
        assert!(!has(&s, &x), "the last release makes the input evictable again");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_upload_defers_eviction_when_a_submit_publishes_after_its_snapshot() {
        use std::sync::mpsc;
        let (dir, s) = store("pending-handoff");
        let x = put(&s, &[b'x'; 60]);
        let live = Arc::new(Mutex::new(Vec::new()));
        let (snapshot_ready, ready) = mpsc::channel();
        let (resume, finish_snapshot) = mpsc::channel();
        let pause_once = Mutex::new(Some((snapshot_ready, finish_snapshot)));
        let jobs = Arc::clone(&live);
        let timeout = Duration::from_secs(15);
        s.set_input_holds(Arc::new(move || {
            let snapshot = jobs.lock().unwrap().clone();
            if let Some((snapshot_ready, finish_snapshot)) = pause_once.lock().unwrap().take() {
                snapshot_ready.send(()).expect("tell the submitter the upload has its snapshot");
                finish_snapshot.recv_timeout(timeout).expect("submit publishes before eviction resumes");
            }
            Some(snapshot)
        }));

        let y = std::thread::scope(|scope| {
            let upload = scope.spawn(|| put(&s, &[b'y'; 60]));
            ready.recv_timeout(timeout).expect("upload took its live-job snapshot");
            let admission = s.hold_input_for_submit("p", &x).expect("whole input at validation");
            live.lock().unwrap().push(("p".to_owned(), x.clone()));
            drop(admission);
            resume.send(()).expect("resume upload");
            upload.join().expect("upload finishes")
        });
        assert!(has(&s, &x) && has(&s, &y), "a stale snapshot must not evict even after the admission releases");
        put(&s, &[b'z'; 60]);
        assert!(has(&s, &x) && !has(&s, &y), "the next upload uses the published hold and can evict again");
        live.lock().unwrap().clear();
        put(&s, &[b'w'; 60]);
        assert!(!has(&s, &x), "a finished job no longer holds its input");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod input_retention_teeth {
    use super::*;

    fn store(label: &str) -> (PathBuf, SourceStore) {
        let dir = std::env::temp_dir().join(format!("fab_input_retention_{label}_{}", hex_encode(&random_bytes::<6>().unwrap())));
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), crate::DEFAULT_INPUT_BLOB_STORE_MAX_BYTES, 0o600).expect("store");
        (dir, s)
    }

    fn put(s: &SourceStore, bytes: &[u8]) -> String {
        let d = sha256_hex(bytes);
        s.put_blob_range("p", &d, 0, bytes.len() as u64, bytes).expect("put blob");
        d
    }

    fn age(s: &SourceStore, d: &str, ms: u64) {
        s.index.lock().unwrap().blobs.get_mut(&format!("p/{d}")).expect("indexed").last_access_ms = now_ms() - ms;
    }

    fn has(s: &SourceStore, d: &str) -> bool {
        s.resolve_existing_blob("p", d).expect("resolve").is_some()
    }

    fn hub_load(s: &SourceStore) {
        let mut g = s.index.lock().unwrap();
        for i in 0..44u64 {
            let d = format!("{i:064x}");
            g.blobs.insert(format!("q/{d}"), BlobMeta { digest: d, project: "q".to_owned(), size_bytes: 100_000_000, last_access_ms: now_ms() - i * 44_000 });
        }
    }

    #[test]
    fn a_blob_an_hour_old_under_the_store_max_survives_and_one_past_retention_goes() {
        let (dir, s) = store("hour");
        let x = put(&s, b"an input named an hour ago");
        age(&s, &x, 3_600_000);
        let old = put(&s, b"an input no submit named for 8 days");
        age(&s, &old, 8 * 24 * 3_600_000);
        hub_load(&s);
        put(&s, b"the next upload runs the sweep");
        assert!(has(&s, &x), "4.4 GB of a {} byte store: the hour-old input stays", crate::DEFAULT_INPUT_BLOB_STORE_MAX_BYTES);
        assert!(!has(&s, &old), "past input.retention_min {} min it goes, whatever the budget", crate::DEFAULT_INPUT_RETENTION_MIN);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn under_retention_only_a_store_past_its_max_evicts() {
        let dir = std::env::temp_dir().join(format!("fab_input_retention_max_{}", hex_encode(&random_bytes::<6>().unwrap())));
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 100, 0o600).expect("store");
        let x = put(&s, &[b'x'; 60]);
        age(&s, &x, 3_600_000);
        put(&s, &[b'y'; 60]);
        assert!(!has(&s, &x), "120 bytes of a 100 byte store: the least recently named goes though it is under retention");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_limit_counts_manifest_paths_before_dedup_and_on_reuse() {
        let (dir, s) = store("tree_cap");
        let s = s.with_input_limits(5, 0, 0);
        let d = put(&s, b"abc");
        let doc = json!({"format": INPUT_MANIFEST_FORMAT, "entries": [["a", "file", 0o644, d, 3], ["b", "file", 0o644, d, 3]]});
        let raw = doc.to_string();
        let m = sha256_hex(raw.as_bytes());
        assert_eq!(s.put_manifest_raw("p", &m, raw.as_bytes(), 100).expect_err("six bytes exceed five").code, ErrorCode::TooLarge);
        assert_eq!(s.put_manifest("p", &doc).unwrap_err().code, ErrorCode::TooLarge);
        assert!(s.resolve_manifest_path("p", &m).unwrap().is_none());
        let s = s.with_input_limits(6, 0, 0);
        assert_eq!(s.put_manifest_raw("p", &m, raw.as_bytes(), 5).unwrap_err().code, ErrorCode::TooLarge);
        s.put_manifest_raw("p", &m, raw.as_bytes(), 100).unwrap();
        drop(s.hold_input_for_submit("p", &m).unwrap());
        let held = m.clone();
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), held.clone())])));
        let s = s.with_input_limits(5, 0, 0);
        assert_eq!(s.input_have_manifest("p", &m).unwrap_err().code, ErrorCode::TooLarge);
        assert_eq!(s.hold_input_for_submit("p", &m).unwrap_err().code, ErrorCode::TooLarge);
        assert!(s.held_blob_keys(BTreeSet::new()).unwrap().contains(&format!("p/{d}")), "an already live job keeps its blobs");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn input_limit_matches_tar_preflight_upload_and_cached_submit() {
        let (dir, s) = store("tar_cap");
        let d = sha256_hex(b"abc");
        let s = s.with_input_limits(2, 0, 0);
        assert_eq!(s.input_check_tar("p", &d, Some(3), 100).unwrap_err().code, ErrorCode::TooLarge);
        assert_eq!(s.put_blob_range("p", &d, 0, 3, b"a").unwrap_err().code, ErrorCode::TooLarge);
        let s = s.with_input_limits(3, 0, 0);
        assert_eq!(put(&s, b"abc"), d);
        drop(s.hold_input_for_submit("p", &d).unwrap());
        let s = s.with_input_limits(2, 0, 0);
        assert_eq!(s.input_check_tar("p", &d, None, 100).unwrap_err().code, ErrorCode::TooLarge);
        assert_eq!(s.put_blob_range("p", &d, 0, 3, b"abc").unwrap_err().code, ErrorCode::TooLarge);
        assert_eq!(s.hold_input_for_submit("p", &d).unwrap_err().code, ErrorCode::TooLarge);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn age_sweep_spares_live_inputs_and_zero_disables_age_only() {
        let (dir, s) = store("age_holds");
        let d = put(&s, b"live");
        let held = d.clone();
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), held.clone())])));
        age(&s, &d, 8 * 24 * 3_600_000);
        put(&s, b"sweep");
        assert!(has(&s, &d));
        s.set_input_holds(Arc::new(|| Some(Vec::new())));
        let s = s.with_input_limits(100, 0, 0);
        put(&s, b"no age limit");
        assert!(has(&s, &d));
        let s = s.with_input_limits(100, 1, 0);
        put(&s, b"age limit");
        assert!(!has(&s, &d));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod input_store_floor_teeth {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn put(s: &SourceStore, bytes: &[u8]) -> Result<String, FabError> {
        let d = sha256_hex(bytes);
        s.put_blob_range("p", &d, 0, bytes.len() as u64, bytes).map(|_| d)
    }

    fn has(s: &SourceStore, d: &str) -> bool {
        s.resolve_existing_blob("p", d).expect("resolve").is_some()
    }

    fn manifest(s: &SourceStore, blob: &str, path: &str) -> String {
        let raw = json!({ "format": INPUT_MANIFEST_FORMAT, "entries": [[path, "file", 0o644, blob, 1]] }).to_string();
        let m = sha256_hex(raw.as_bytes());
        s.put_manifest_raw("p", &m, raw.as_bytes(), 1 << 20).expect("manifest");
        m
    }

    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("fab_input_floor_{label}_{}", hex_encode(&random_bytes::<6>().unwrap())))
    }

    #[test]
    fn an_expired_manifest_goes_while_a_held_one_and_a_fresh_one_stay() {
        let dir = scratch("manifests");
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).expect("store");
        let b = put(&s, b"b").expect("blob");
        let (held, old, fresh) = (manifest(&s, &b, "held.txt"), manifest(&s, &b, "old.txt"), manifest(&s, &b, "fresh.txt"));
        let eight_days = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        for m in [&held, &old] {
            let path = s.resolve_manifest_path("p", m).unwrap().unwrap();
            let mut opts = OpenOptions::new();
            opts.write(true);
            open_no_follow(&path, &mut opts, true).unwrap().set_modified(eight_days).unwrap();
        }
        let h = held.clone();
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), h.clone())])));
        *s.manifests_swept_ms.lock().unwrap() = 0;
        put(&s, b"an upload runs the sweep").expect("upload");
        let present = |m: &str| s.resolve_manifest_path("p", m).unwrap().is_some();
        assert!(!present(&old), "a manifest no submit named for 8 days goes (input.retention_min 10080)");
        assert!(present(&held), "a live job's manifest stays however old");
        assert!(present(&fresh), "a fresh manifest stays");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_upload_that_would_cross_the_floor_evicts_down_to_it_or_refuses_naming_the_setting() {
        let dir = scratch("floor");
        let free = Arc::new(AtomicU64::new(1100));
        let probe_free = Arc::clone(&free);
        let path = dir.join("inputs/p/blobs").join(sha256_hex(&[b'x'; 60]));
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).expect("store")
            .with_free_probe(1000, Arc::new(move |_: &Path| {
                let avail = probe_free.load(Ordering::SeqCst);
                Some((1 << 40, if avail == 1040 && !path.exists() { 1100 } else { avail }))
            }));
        let x = put(&s, &[b'x'; 60]).expect("1100 free, 60 in: 1040 keeps the 1000 floor");
        free.store(1040, Ordering::SeqCst);
        let y = put(&s, &[b'y'; 60]).expect("the floor evicts x to make room");
        assert!(!has(&s, &x), "x went so y keeps the disk at its floor");
        assert!(has(&s, &y));
        free.store(2000, Ordering::SeqCst);
        let m = manifest(&s, &y, "y.bin");
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), m.clone())])));
        free.store(980, Ordering::SeqCst);
        let err = put(&s, &[b'z'; 60]).expect_err("only held inputs are left: the upload refuses");
        assert!(err.message.contains("input.store_min_free_gb"), "{}", err.message);
        assert!(has(&s, &y), "the held input stays");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_floor_is_never_more_than_3_pct_of_a_small_disk() {
        let dir = scratch("small");
        let gib = 1u64 << 30;
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).expect("store")
            .with_free_probe(crate::DEFAULT_INPUT_STORE_MIN_FREE_GB * gib, Arc::new(move |_: &Path| Some((16 * gib, 16 * gib))));
        put(&s, b"a 16 GiB tmpfs under the 55 GiB default").expect("the floor is 3% of 16 GiB there, not 55 GiB");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn floor_does_not_credit_missing_or_unreleased_bytes() {
        for missing in [false, true] {
            let dir = scratch("no_gain");
            let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).unwrap();
            let x = put(&s, &[b'x'; 60]).unwrap();
            let path = s.blob_paths("p", &x).unwrap().0;
            if missing { fs::remove_file(path).unwrap(); } else { fs::hard_link(path, dir.join("other-link")).unwrap(); }
            let s = s.with_free_probe(1000, Arc::new(|_| Some((1 << 40, 1040))));
            let y = [b'y'; 60];
            assert_eq!(put(&s, &y).expect_err("the disk did not gain space").code, ErrorCode::Backpressure);
            assert!(!has(&s, &sha256_hex(&y)));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn floor_applies_to_manifest_uploads_even_without_blobs() {
        let dir = scratch("manifest_floor");
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).unwrap()
            .with_free_probe(1000, Arc::new(|_| Some((1 << 40, 1000))));
        let doc = json!({"format": INPUT_MANIFEST_FORMAT, "entries": []});
        let raw = doc.to_string();
        let m = sha256_hex(raw.as_bytes());
        assert_eq!(s.put_manifest_raw("p", &m, raw.as_bytes(), 100).unwrap_err().code, ErrorCode::Backpressure);
        assert_eq!(s.put_manifest("p", &doc).unwrap_err().code, ErrorCode::Backpressure);
        assert!(s.resolve_manifest_path("p", &m).unwrap().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sweep_skips_links_to_manifest_directories_and_projects() {
        let dir = scratch("links");
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).unwrap();
        let outside = dir.join("sibling");
        fs::create_dir_all(&outside).unwrap();
        let legit = s.inputs_dir.join("p/manifests");
        fs::create_dir_all(&legit).unwrap();
        fs::create_dir_all(outside.join("manifests")).unwrap();
        let file = format!("{}.json", "1".repeat(64));
        let old = legit.join(&file);
        let direct = outside.join(&file);
        let nested = outside.join("manifests").join(&file);
        for path in [&old, &direct, &nested] { fs::write(path, b"fixture").unwrap(); }
        std::os::unix::fs::symlink(&outside, s.inputs_dir.join("q")).unwrap();
        fs::create_dir_all(s.inputs_dir.join("r")).unwrap();
        std::os::unix::fs::symlink(&outside, s.inputs_dir.join("r/manifests")).unwrap();
        s.sweep_manifests(&BTreeSet::new(), u64::MAX);
        assert!(!old.exists(), "a real old manifest still expires");
        assert!(direct.exists() && nested.exists(), "linked directories are not sweep targets");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn floor_rejects_unknown_space_and_overlapping_reservations() {
        let dir = scratch("inflight");
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).unwrap()
            .with_free_probe(1000, Arc::new(|_| None));
        assert_eq!(put(&s, b"no probe").unwrap_err().code, ErrorCode::Backpressure);
        let s = s.with_free_probe(1000, Arc::new(|_| Some((1 << 40, 1100))));
        let _first = s.keep_disk_floor("first", 60).unwrap();
        assert!(matches!(s.keep_disk_floor("second", 60), Err(e) if e.code == ErrorCode::Backpressure));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_input_must_not_exceed_a_smaller_final_declaration() {
        let dir = scratch("resized");
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).unwrap();
        let d = sha256_hex(b"abc");
        s.put_blob_range("p", &d, 0, 4, b"abc").unwrap();
        let s = s.with_input_limits(2, 0, 0);
        assert!(s.put_blob_range("p", &d, 0, 2, b"ab").is_err(), "do not publish a longer partial");
        assert!(!has(&s, &d));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pending_submit_protects_manifest_and_blob_from_floor_and_age() {
        let dir = scratch("pending");
        let free = Arc::new(AtomicU64::new(2000));
        let probe = Arc::clone(&free);
        let s = SourceStore::new(dir.join("repos"), dir.join("inputs"), 1 << 30, 0o600).unwrap()
            .with_free_probe(1000, Arc::new(move |_| Some((1 << 40, probe.load(Ordering::SeqCst)))));
        let d = put(&s, b"x").unwrap();
        let m = manifest(&s, &d, "held");
        let admission = s.hold_input_for_submit("p", &m).unwrap();
        let path = s.resolve_manifest_path("p", &m).unwrap().unwrap();
        open_no_follow(&path, OpenOptions::new().write(true), true).unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        free.store(1000, Ordering::SeqCst);
        assert_eq!(put(&s, b"y").unwrap_err().code, ErrorCode::Backpressure);
        assert!(has(&s, &d));
        *s.manifests_swept_ms.lock().unwrap() = 0;
        free.store(2000, Ordering::SeqCst);
        put(&s, b"z").unwrap();
        assert!(path.exists());
        drop(admission);
        *s.manifests_swept_ms.lock().unwrap() = 0;
        put(&s, b"w").unwrap();
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod input_index_teeth {
    use super::*;

    const HOUR_MS: u64 = 3_600_000;

    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("fab_input_index_{label}_{}", hex_encode(&random_bytes::<6>().unwrap())))
    }

    fn open(dir: &Path, budget: u64) -> SourceStore {
        SourceStore::new(dir.join("repos"), dir.join("inputs"), budget, 0o600).expect("store")
    }

    /// A file under `inputs` last used `age_ms` ago, as a store that keeps no index knows it.
    fn plant(dir: &Path, rel: &str, body: &[u8], age_ms: u64) {
        let path = dir.join("inputs").join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        fs::File::open(&path).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_millis(age_ms)).unwrap();
    }

    /// Uploads `body` and names what that evicted.
    fn put(s: &SourceStore, body: &[u8]) -> String {
        let reply = s.put_blob_range("p", &sha256_hex(body), 0, body.len() as u64, body).expect("upload");
        reply["evicted"].as_array().expect("evicted").iter().map(|d| d.as_str().unwrap()).collect::<Vec<_>>().join(" ")
    }

    fn has(s: &SourceStore, d: &str) -> bool {
        s.resolve_existing_blob("p", d).expect("resolve").is_some()
    }

    /// Bytes this thread has passed to write calls: every file the store writes, whatever its name.
    fn wrote() -> u64 {
        let io = fs::read_to_string("/proc/thread-self/io").expect("this thread's io counters");
        io.lines().find_map(|l| l.strip_prefix("wchar: ")).expect("wchar").parse().unwrap()
    }

    #[test]
    fn a_request_writes_for_the_files_it_names_never_the_index_once_per_file() {
        let dir = scratch("writes");
        let mut rows = BTreeMap::new();
        let mut row = |project: &str, digest: &str| {
            rows.insert(format!("{project}/{digest}"), json!({ "digest": digest, "project": project, "size_bytes": 1, "last_access_ms": now_ms() }));
        };
        for i in 0..1_900 {
            let d = sha256_hex(format!("filler {i}").as_bytes());
            plant(&dir, &format!("q/blobs/{d}"), b"f", 0);
            row("q", &d);
        }
        let mut entries = Vec::new();
        for i in 0..200 {
            let body = format!("file {i}");
            let d = sha256_hex(body.as_bytes());
            plant(&dir, &format!("p/blobs/{d}"), body.as_bytes(), 0);
            row("p", &d);
            entries.push(json!([format!("f{i}"), "file", 0o644, d, body.len()]));
        }
        let raw = json!({ "format": INPUT_MANIFEST_FORMAT, "entries": entries }).to_string();
        let m = sha256_hex(raw.as_bytes());
        plant(&dir, &format!("p/manifests/{m}.json"), raw.as_bytes(), 0);
        plant(&dir, "lru_index.json", json!({ "blobs": rows }).to_string().as_bytes(), 0);

        let began = std::time::Instant::now();
        let s = open(&dir, crate::DEFAULT_INPUT_BLOB_STORE_MAX_BYTES);
        let opened = began.elapsed();
        assert_eq!(s.index.lock().unwrap().blobs.len(), 2_100, "the store opens on every blob");

        let start = wrote();
        assert_eq!(s.input_have_manifest("p", &m).expect("have")["missing"], json!([]));
        let have = wrote() - start;
        drop(s.hold_input_for_submit("p", &m).expect("submit"));
        let submit = wrote() - start - have;
        let (start, mut payload) = (wrote(), 0);
        for i in 0..200 {
            let body = format!("new blob {i}");
            payload += body.len() as u64;
            put(&s, body.as_bytes());
        }
        let uploads = wrote() - start;
        eprintln!("opened 2100 blobs in {opened:?}; bytes written: have {have}, submit {submit}, 200 uploads {uploads} ({payload} of payload)");
        assert!(have <= 4096 && submit <= 4096 && uploads <= payload + 4096,
            "have {have}, submit {submit} of 200 files, 200 uploads of {payload} bytes wrote {uploads}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_upload_after_restart_keeps_a_live_blob_if_its_manifest_cannot_be_read() {
        let dir = scratch("live_blob");
        let body = [b'a'; 60];
        let a = sha256_hex(&body);
        let raw = json!({"format": INPUT_MANIFEST_FORMAT, "entries": [["one", "file", 0o644, a, 60]]}).to_string();
        let m = sha256_hex(raw.as_bytes());
        plant(&dir, &format!("p/blobs/{a}"), &body, HOUR_MS);
        plant(&dir, &format!("p/manifests/{m}.json"), raw.as_bytes(), HOUR_MS);
        drop(open(&dir, 100).hold_input_for_submit("p", &m).expect("complete before restart"));
        let s = open(&dir, 100);
        let held = m.clone();
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), held.clone())])));
        let path = s.manifest_path("p", &m).unwrap();
        let away = dir.join("temporarily-unavailable");
        fs::rename(&path, &away).unwrap();
        let evicted = put(&s, &[b'b'; 60]);
        fs::rename(&away, &path).unwrap();
        assert!(has(&s, &a), "lost a live input on the first upload: {evicted}");
        drop(s.hold_input_for_submit("p", &m).expect("retry sees the live input whole"));
        assert_eq!(put(&s, &[b'c'; 60]), sha256_hex(&[b'b'; 60]), "a readable hold lets unrelated eviction resume");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_restart_keeps_the_order_of_use_and_no_blob_on_disk_is_past_eviction() {
        let dir = scratch("restart");
        let bodies = [[b'a'; 30], [b'b'; 30], [b'c'; 30], [b'd'; 30]];
        let [a, b, c, d] = bodies.map(|x| sha256_hex(&x));
        plant(&dir, &format!("p/blobs/{a}"), &bodies[0], 5 * HOUR_MS);
        plant(&dir, &format!("p/blobs/{b}"), &bodies[1], 4 * HOUR_MS);
        plant(&dir, &format!("p/blobs/{c}"), &bodies[2], 3 * HOUR_MS);
        plant(&dir, &format!("p/blobs/{d}"), &bodies[3], 2 * HOUR_MS);
        let outside = dir.join("outside");
        fs::create_dir_all(outside.join("blobs")).unwrap();
        fs::write(outside.join("blobs").join(&a), b"not this store's").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("inputs/linked")).unwrap();

        assert!(open(&dir, 120).use_blob("p", &a, 30).unwrap(), "a is the oldest file, and now the last used");
        let s = open(&dir, 120);
        for d in [&a, &b, &c, &d] { assert!(has(&s, d), "all blobs resolve after a restart"); }
        assert_eq!(put(&s, &[b'1'; 30]), b, "the least recently used blob goes first");
        assert_eq!(put(&s, &[b'2'; 30]), c, "then the next oldest blob");
        let s = open(&dir, 120);
        assert_eq!(put(&s, &[b'3'; 30]), d, "then, after another restart, the older blob");
        assert_eq!(put(&s, &[b'4'; 30]), a, "a, read before the first restart, outlived them all");
        for d in [&a, &b, &c, &d] { assert!(!has(&s, d), "an evicted blob's bytes are gone from the disk"); }
        assert!(outside.join("blobs").join(&a).exists(), "a linked directory is not this store's");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_older_releases_index_file_still_counts_as_use_and_is_left_as_it_was() {
        let dir = scratch("upgrade");
        let (used, idle) = (sha256_hex(b"used"), sha256_hex(b"idle"));
        plant(&dir, &format!("p/blobs/{used}"), b"used", 8 * 24 * HOUR_MS);
        plant(&dir, &format!("p/blobs/{idle}"), b"idle", 8 * 24 * HOUR_MS);
        let index = json!({ "blobs": { format!("p/{used}"): { "digest": used, "project": "p", "size_bytes": 4, "last_access_ms": now_ms() - HOUR_MS } } }).to_string();
        plant(&dir, "lru_index.json", index.as_bytes(), 0);
        let s = open(&dir, 1 << 30);
        assert_eq!(put(&s, b"new"), idle, "8 days unused, and the old index never listed it: it could not be evicted");
        assert!(has(&s, &used), "the older release saw it used an hour ago");
        assert!(s.use_blob("p", &used, 4).unwrap());
        assert_eq!(fs::read_to_string(dir.join("inputs/lru_index.json")).unwrap(), index, "a rollback finds its index file");
        fs::remove_dir_all(dir).unwrap();
    }

    // danger: secret: a dropped input must be removed from hub without breaking shared blobs or live jobs.
    #[test]
    fn drop_input_refuses_live_hold_and_keeps_shared_blobs() {
        let dir = scratch("drop_input");
        let s = open(&dir, 1 << 20);
        let (shared, only_a, only_b) = (sha256_hex(b"shared"), sha256_hex(b"only-a"), sha256_hex(b"only-b"));
        for bytes in [b"shared".as_slice(), b"only-a".as_slice(), b"only-b".as_slice()] {
            s.put_blob_range("p", &sha256_hex(bytes), 0, bytes.len() as u64, bytes).unwrap();
        }
        let mk_m = |f: &str, d: &str| {
            let raw = json!({"format": INPUT_MANIFEST_FORMAT, "entries": [["s", "file", 0o644, shared, 6], [f, "file", 0o644, d, 6]]}).to_string();
            let dig = sha256_hex(raw.as_bytes());
            s.put_manifest_raw("p", &dig, raw.as_bytes(), 1 << 20).unwrap();
            dig
        };
        // A manifest may arrive while the node drop is in flight. The hub must check again under the guard.
        let (_, guard) = s.plan_drop_input("p", &shared).unwrap();
        let (m1, m2) = (mk_m("a", &only_a), mk_m("b", &only_b));
        assert_eq!(s.drop_input("p", &shared).unwrap_err().code, ErrorCode::Conflict);
        assert!(has(&s, &shared));
        drop(guard);
        assert!(matches!(s.plan_drop_input("p", &shared), Err(e) if e.code == ErrorCode::Conflict));

        let held_m1 = m1.clone();
        s.set_input_holds(Arc::new(move || Some(vec![("p".to_owned(), held_m1.clone())])));
        assert_eq!(s.drop_input("p", &m1).unwrap_err().code, ErrorCode::Conflict);
        assert!(has(&s, &only_a) && has(&s, &shared));

        s.set_input_holds(Arc::new(|| Some(Vec::new())));
        let out = s.drop_input("p", &m1).unwrap();
        assert_eq!((out.found_on_hub, out.manifest_removed, out.tar_removed, out.shared_blobs_kept, out.dropped_blobs), (true, true, false, 1, vec![only_a.clone()]));
        assert!(!has(&s, &only_a) && has(&s, &shared));
        assert_eq!((&s.input_have_manifest("p", &m1).unwrap()["manifest"], &s.input_have_manifest("p", &m2).unwrap()["missing"]), (&json!(false), &json!([])));
        assert_eq!(s.drop_input("p", &shared).unwrap_err().code, ErrorCode::Conflict);

        let out2 = s.drop_input("p", &m2).unwrap();
        assert!(out2.manifest_removed && out2.shared_blobs_kept == 0 && !has(&s, &shared) && !has(&s, &only_b));
        assert!(!s.drop_input("p", &m1).unwrap().found_on_hub);

        let tar = sha256_hex(b"legacy-tar-bytes");
        s.put_blob_range("p", &tar, 0, 16, b"legacy-tar-bytes").unwrap();
        let tar_out = s.drop_input("p", &tar).unwrap();
        assert!(tar_out.found_on_hub && tar_out.tar_removed && !has(&s, &tar));
        fs::remove_dir_all(dir).unwrap();
    }
}
