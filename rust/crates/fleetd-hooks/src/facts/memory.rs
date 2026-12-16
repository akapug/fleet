//! `memory.duplicates`: which notes of a repo memory folder a write repeats, scored as gen3's `memorygc.duplicates`
//! scores them (fleetd/memorygc.py, carried by fleetd-housekeeping `memory_gc::telling_words`), for rules/memory_stamp.ts.
//!
//! WHY A FACT. The rule used to list the folder and read every sibling through `path.listdir`, `path.stat` and
//! `path.read`, then split and tokenize each one in QuickJS on every PostToolUse write. That is O(folder) script work
//! per call: 12-07 on live hot20 it stopped 52 times in a day past its 50 ms budget (hooks-unanswered.jsonl
//! 'memory-stamp (wall)'), on folders of 51 to 1,039 notes (the hub's largest memory folder holds 5.7 MB).
//! Here each sibling's telling words are kept for the life of the process, keyed by the file's identity and change
//! stamp (dev, ino, size, mtime, ctime), so a call stats the folder and tokenizes only the notes that changed since a
//! call last saw them: O(change) reads, O(folder) stats. The score and its bar are the rule's; only the pairs at or
//! past the bar come back.
//!
//! What a sibling is, as the rule read it: a name ending .md that is not an index (`memory_gc::is_index`), not
//! `only` (the file written, whose text the rule hands over), an lstat'd regular file with one link, at most the
//! reader's `path_read_max_bytes`, valid UTF-8. A folder that will not list, or lists more than `cap` entries,
//! answers `{ok: false}` and the rule scores no sibling.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_housekeeping::memory_gc::{is_index, visit_telling_words};
use serde_json::{json, Value};

use super::{LiveFactContext, LiveReader};

pub(crate) static READERS: &[(&str, LiveReader)] = &[("memory.duplicates", read_duplicates)];

/// The most sibling word sets the process keeps, over every folder: past it the cache starts over (12-07 the hub's
/// memory folders held about 4,000 notes in all).
const KEPT_MAX: usize = 32_768;
/// The most distinct folder entries kept, so churned directories cannot grow the outer table without bound.
const KEPT_FOLDERS_MAX: usize = 4_096;
/// The most cached word hashes across all folders (4M * 8 B = 32 MiB ceiling against many large notes).
const KEPT_WORDS_MAX: usize = 4_000_000;

/// A file's identity and change stamp: a note whose stamp still reads the same still holds the same words.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// One sibling as last seen: its stamp, and its telling words as sorted hashes (none: it will not read as a note).
#[derive(Clone)]
struct Seen {
    stamp: Stamp,
    words: Option<Arc<[u64]>>,
}

type Folder = HashMap<String, Seen>;

#[derive(Default)]
struct Cache {
    folders: HashMap<PathBuf, Arc<Folder>>,
    entries: usize,
    words: usize,
    meta_bytes: usize,
}

fn folder_words(folder: &Folder) -> usize {
    folder.values().map(|s| s.words.as_deref().map_or(0, <[u64]>::len)).sum()
}

fn folder_meta_bytes(key: &Path, folder: &Folder) -> usize {
    std::mem::size_of::<(PathBuf, Arc<Folder>)>()
        .saturating_add(key.as_os_str().len())
        .saturating_add(folder.capacity().saturating_mul(std::mem::size_of::<(String, Seen)>()))
        .saturating_add(folder.keys().map(String::capacity).sum::<usize>())
}

impl Cache {
    fn get(&self, key: &Path) -> Option<Arc<Folder>> {
        self.folders.get(key).cloned()
    }

    #[cfg(test)]
    fn contains_key(&self, key: &Path) -> bool {
        self.folders.contains_key(key)
    }

    fn store(&mut self, key: PathBuf, now: Folder, max_entries: usize, max_folders: usize, max_words: usize) {
        if let Some(old) = self.folders.remove(&key) {
            self.entries = self.entries.saturating_sub(old.len());
            self.words = self.words.saturating_sub(folder_words(&old));
            self.meta_bytes = self.meta_bytes.saturating_sub(folder_meta_bytes(&key, &old));
        }
        if now.is_empty() {
            return;
        }
        let now_entries = now.len();
        let now_words = folder_words(&now);
        let now_meta = folder_meta_bytes(&key, &now);
        if now_entries > max_entries || now_words > max_words || max_folders == 0 {
            return;
        }
        if self.entries.saturating_add(now_entries) > max_entries
            || self.folders.len().saturating_add(1) > max_folders
            || self.words.saturating_add(now_words) > max_words
        {
            *self = Self::default();
        }
        self.entries += now_entries;
        self.words += now_words;
        self.meta_bytes = self.meta_bytes.saturating_add(now_meta);
        self.folders.insert(key, Arc::new(now));
    }
    fn stats_json(&self) -> Value {
        let word_bytes = std::mem::size_of::<u64>() as u64;
        let total_bytes = (self.words as u64).saturating_mul(word_bytes).saturating_add(self.meta_bytes as u64);
        json!({
            "folders": self.folders.len(),
            "entries": self.entries,
            "words": self.words,
            "bytes": total_bytes,
            "bound_folders": KEPT_FOLDERS_MAX,
            "bound_entries": KEPT_MAX,
            "bound_words": KEPT_WORDS_MAX,
            "bound_bytes": (KEPT_WORDS_MAX as u64).saturating_mul(word_bytes),
            "skipped": false,
        })
    }
}

fn kept() -> &'static Mutex<Cache> {
    static KEPT: OnceLock<Mutex<Cache>> = OnceLock::new();
    KEPT.get_or_init(|| Mutex::new(Cache::default()))
}

fn cache_stats_of(lock: &Mutex<Cache>) -> Value {
    match lock.try_lock() {
        Ok(c) => c.stats_json(),
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().stats_json(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let word_bytes = std::mem::size_of::<u64>() as u64;
            json!({
                "folders": 0,
                "entries": 0,
                "words": 0,
                "bytes": 0,
                "bound_folders": KEPT_FOLDERS_MAX,
                "bound_entries": KEPT_MAX,
                "bound_words": KEPT_WORDS_MAX,
                "bound_bytes": (KEPT_WORDS_MAX as u64).saturating_mul(word_bytes),
                "skipped": true,
            })
        }
    }
}

/// Non-blocking live census of the process-global `memory.duplicates` cache for `hook.stats`.
pub(crate) fn cache_stats() -> Value {
    cache_stats_of(kept())
}

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    Stamp {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
    }
}

/// Fast 64-bit hash (FNV-1a with SplitMix64 finalizer) for in-memory word set intersection.
/// Never persisted or used as a HashMap key: sets are sorted `Arc<[u64]>` slices merged linearly.
fn word_hash(word: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in word.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Reusable per-call buffers so a cold 1,000-note folder scan avoids per-word and per-file heap churn.
#[derive(Default)]
struct Scratch {
    bytes: Vec<u8>,
    words: Vec<u64>,
}

/// A note's telling words as sorted, deduplicated hashes: a set the score can intersect by merging.
fn words_of_into(text: &str, buf: &mut Vec<u64>) -> Arc<[u64]> {
    buf.clear();
    visit_telling_words(text, |w| buf.push(word_hash(w)));
    buf.sort_unstable();
    buf.dedup();
    Arc::from(buf.as_slice())
}

fn common(a: &[u64], b: &[u64]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

/// One sibling's words, read again only when its stamp moved; `fresh` counts the reads. Returns `None` when the entry
/// is no longer a single-link regular file at open time (`O_NOFOLLOW | O_NONBLOCK`).
fn sibling_with_scratch(
    path: &Path,
    meta: &std::fs::Metadata,
    held: Option<&Seen>,
    max_bytes: u64,
    fresh: &mut usize,
    scratch: &mut Scratch,
) -> Option<Seen> {
    let lstat_stamp = stamp_of(meta);
    if let Some(seen) = held.filter(|s| s.stamp == lstat_stamp) {
        return Some(seen.clone());
    }
    *fresh += 1;
    if meta.size() > max_bytes {
        return Some(Seen { stamp: lstat_stamp, words: None });
    }
    // A sibling that will not read is left out of the duplicate note, as the rule's path.read error left it out.
    // fail-open-allow: the duplicate note is advisory; the stamp and the refusals never read a sibling
    let mut file = match fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Some(Seen { stamp: lstat_stamp, words: None });
        }
        Err(_) => return None,
    };
    let Ok(fmeta) = file.metadata() else { return None };
    if !fmeta.file_type().is_file() || fmeta.nlink() != 1 {
        return None;
    }
    let stamp = stamp_of(&fmeta);
    if fmeta.size() > max_bytes {
        return Some(Seen { stamp, words: None });
    }
    scratch.bytes.clear();
    scratch.bytes.reserve((fmeta.size() as usize).min(max_bytes as usize));
    let words = match file
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut scratch.bytes)
    {
        Ok(_) if scratch.bytes.len() as u64 <= max_bytes => {
            std::str::from_utf8(&scratch.bytes)
                .ok()
                .map(|t| words_of_into(t, &mut scratch.words))
        }
        _ => None,
    };
    Some(Seen { stamp, words })
}

#[cfg(test)]
fn sibling(path: &Path, meta: &std::fs::Metadata, held: Option<&Seen>, max_bytes: u64, fresh: &mut usize) -> Option<Seen> {
    let mut scratch = Scratch::default();
    sibling_with_scratch(path, meta, held, max_bytes, fresh, &mut scratch)
}

/// `{folder, only, text, bar, cap, index_names}` -> `{ok: true, pairs: [[name, score]], listed, fresh}` in name order,
/// each score unrounded; `{ok: false, overflow}` when the folder will not list or lists past `cap`.
fn read_duplicates(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let want = "memory.duplicates wants {folder, only, text, bar, cap, index_names}";
    let obj = args.as_object().ok_or_else(|| want.to_string())?;
    let folder = obj.get("folder").and_then(Value::as_str).ok_or_else(|| want.to_string())?;
    let folder = super::checked_abs("memory.duplicates", folder)?;
    let only = obj.get("only").and_then(Value::as_str).ok_or_else(|| want.to_string())?;
    let text = obj.get("text").and_then(Value::as_str).ok_or_else(|| want.to_string())?;
    let bar = obj.get("bar").and_then(Value::as_f64).ok_or_else(|| want.to_string())?;
    let cap = obj.get("cap").and_then(Value::as_u64).ok_or_else(|| want.to_string())? as usize;
    let patterns: Vec<String> = obj
        .get("index_names")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();

    let Ok(iter) = std::fs::read_dir(folder) else {
        return Ok(json!({"ok": false, "overflow": false}));
    };
    let mut names = Vec::new();
    for entry in iter {
        let Ok(entry) = entry else {
            return Ok(json!({"ok": false, "overflow": false}));
        };
        if names.len() >= cap {
            return Ok(json!({"ok": false, "overflow": true}));
        }
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();

    let key = PathBuf::from(folder);
    let held: Option<Arc<Folder>> = kept().lock().ok().and_then(|k| k.get(&key));
    let max_bytes = ctx.caps.path_read_max_bytes;
    let mut scratch = Scratch::default();
    let mine = words_of_into(text, &mut scratch.words);
    let (mut now, mut fresh, mut pairs) = (Folder::with_capacity(names.len()), 0usize, Vec::new());
    for name in &names {
        if name == only || !name.ends_with(".md") || is_index(name, &patterns) {
            continue;
        }
        let path = key.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() || meta.nlink() != 1 {
            continue;
        }
        let Some(seen) = sibling_with_scratch(
            &path,
            &meta,
            held.as_deref().and_then(|h| h.get(name)),
            max_bytes,
            &mut fresh,
            &mut scratch,
        ) else {
            continue;
        };
        if let Some(theirs) = &seen.words {
            let (la, lb) = (mine.len(), theirs.len());
            let mut score = 0.0;
            let mut scored = true;
            if la > 0 && lb > 0 {
                if (la.min(lb) as f64) < bar * (la.max(lb) as f64) - 1e-9 {
                    scored = false;
                } else {
                    let c = common(&mine, theirs);
                    score = c as f64 / (la + lb - c) as f64;
                }
            }
            if scored && score >= bar {
                pairs.push(json!([name, score]));
            }
        }
        now.insert(name.clone(), seen);
    }
    if let Ok(mut k) = kept().lock() {
        k.store(key, now, KEPT_MAX, KEPT_FOLDERS_MAX, KEPT_WORDS_MAX);
    }
    Ok(json!({"ok": true, "pairs": pairs, "listed": names.len(), "fresh": fresh}))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use crate::facts::{FactCaps, Scalars};

    fn ctx() -> LiveFactContext {
        let scalars = Scalars { event: Value::Null, tool: Value::Null, command: None, cwd: None, seat: None, target: None };
        LiveFactContext::new(PathBuf::new(), PathBuf::new(), scalars, serde_json::Map::new(), BTreeMap::new(), BTreeMap::new(), FactCaps::default(), None)
    }

    fn note(i: usize) -> String {
        let body: Vec<String> = (0..120).map(|w| format!("n{i}w{w}")).collect();
        format!("---\nname: note {i}\ntype: circumstance\n---\n{}\n", body.join(" "))
    }

    fn ask(ctx: &LiveFactContext, folder: &std::path::Path, text: &str) -> Value {
        read_duplicates(ctx, &json!({"folder": folder.to_str().unwrap(), "only": "mine.md", "text": text, "bar": 0.5, "cap": 4096, "index_names": ["*_index.md"]})).unwrap()
    }

    /// A write reads only the siblings that changed since the last call saw the folder: the first call reads all 300,
    /// the next none, a rewrite of one note one, and the duplicate it repeats is named every time.
    #[test]
    fn a_call_reads_only_the_siblings_that_changed_since_the_last() {
        let root = std::env::temp_dir().join(format!("g5-memdup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join("projects/-slug/memory");
        fs::create_dir_all(&folder).unwrap();
        for i in 0..300 {
            fs::write(folder.join(format!("note-{i:03}.md")), note(i)).unwrap();
        }
        fs::write(folder.join("MEMORY.md"), note(7)).unwrap();
        fs::write(folder.join("a_index.md"), note(7)).unwrap();
        fs::write(folder.join("mine.md"), "stale text the rule's own text replaces").unwrap();
        fs::hard_link(folder.join("note-007.md"), root.join("linked.md")).unwrap();
        let ctx = ctx();
        let mine = note(7);

        let first = ask(&ctx, &folder, &mine);
        assert_eq!(first["fresh"], 299, "{first}");
        assert_eq!(first["pairs"], json!([]), "a note with two links is no sibling: {first}");
        fs::remove_file(root.join("linked.md")).unwrap();

        let second = ask(&ctx, &folder, &mine);
        assert_eq!(second["fresh"], 1, "only the note whose link count moved is read again: {second}");
        assert_eq!(second["pairs"], json!([["note-007.md", 1.0]]), "{second}");

        let third = ask(&ctx, &folder, &mine);
        assert_eq!(third["fresh"], 0, "an unchanged folder is read from what the last call kept: {third}");
        assert_eq!(third["pairs"], second["pairs"]);

        fs::write(folder.join("note-123.md"), note(7) + "one more line\n").unwrap();
        let fourth = ask(&ctx, &folder, &mine);
        assert_eq!(fourth["fresh"], 1, "{fourth}");
        assert_eq!(fourth["pairs"].as_array().unwrap().len(), 2, "the rewritten note now repeats the write: {fourth}");

        let tight = read_duplicates(&ctx, &json!({"folder": folder.to_str().unwrap(), "only": "mine.md", "text": mine, "bar": 0.5, "cap": 10, "index_names": []})).unwrap();
        assert_eq!(tight, json!({"ok": false, "overflow": true}));
        let _ = fs::remove_dir_all(&root);
    }

    /// Empty or single-note folders must not accumulate unbounded keys in the global cache, and deleting the last
    /// sibling of a cached folder must drop that folder from the cache.
    #[test]
    fn empty_and_cleared_folders_are_not_retained_in_cache() {
        let root = std::env::temp_dir().join(format!("g5-memdup-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let empty = root.join("projects/-empty/memory");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("mine.md"), note(1)).unwrap();
        let ctx = ctx();

        let ans = ask(&ctx, &empty, &note(1));
        assert_eq!(ans["ok"], true);
        assert!(!kept().lock().unwrap().contains_key(&empty), "empty folder must not stay in KEPT");

        let cleared = root.join("projects/-cleared/memory");
        fs::create_dir_all(&cleared).unwrap();
        fs::write(cleared.join("mine.md"), note(1)).unwrap();
        fs::write(cleared.join("other.md"), note(1)).unwrap();
        let first = ask(&ctx, &cleared, &note(1));
        assert_eq!(first["fresh"], 1);
        assert!(kept().lock().unwrap().contains_key(&cleared));

        fs::remove_file(cleared.join("other.md")).unwrap();
        let second = ask(&ctx, &cleared, &note(1));
        assert_eq!(second["pairs"], json!([]));
        assert!(!kept().lock().unwrap().contains_key(&cleared), "cleared folder must be removed from KEPT");
        let _ = fs::remove_dir_all(&root);
    }

    /// Even if a sibling is swapped between lstat and read, `sibling` must never follow a symlink, block on a FIFO,
    /// read a multi-link file, or read past `max_bytes` on a 0-st_size file.
    #[test]
    fn sibling_refuses_symlink_fifo_and_hardlink_without_following_or_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("g5-memdup-safe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let reg = root.join("reg.md");
        fs::write(&reg, note(9)).unwrap();
        let reg_meta = fs::symlink_metadata(&reg).unwrap();

        // 1. Symlink substituted after lstat: must not follow.
        let link = root.join("link.md");
        std::os::unix::fs::symlink(&reg, &link).unwrap();
        let mut fresh = 0;
        let got_link = sibling(&link, &reg_meta, None, 1 << 20, &mut fresh);
        assert!(got_link.is_none(), "sibling followed a symlink substituted after lstat");

        // 2. Hardlink (nlink == 2) substituted after lstat: must not read.
        let hard = root.join("hard.md");
        fs::write(&hard, note(9)).unwrap();
        let hard_meta_1 = fs::symlink_metadata(&hard).unwrap();
        fs::hard_link(&hard, root.join("hard-alias.md")).unwrap();
        let got_hard = sibling(&hard, &hard_meta_1, None, 1 << 20, &mut fresh);
        assert!(got_hard.is_none(), "sibling read a file whose nlink grew to 2 after lstat");

        // 3. FIFO substituted after lstat: must return promptly (O_NONBLOCK), never hang the hook thread.
        let fifo = root.join("pipe.md");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        let fifo_r = fifo.clone();
        let meta_r = reg_meta.clone();
        let handle = std::thread::spawn(move || {
            let mut f = 0;
            let s = sibling(&fifo_r, &meta_r, None, 1 << 20, &mut f);
            let _ = tx.send(s.is_none());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(is_none) => {
                handle.join().unwrap();
                assert!(is_none, "FIFO must produce no sibling");
            }
            Err(_) => {
                let _unblock = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&root);
                panic!("sibling blocked on a FIFO substituted after lstat");
            }
        }

        // 4. 0-st_size file whose bytes exceed max_bytes (/proc/self/status) is bounded and yields no words.
        let status = Path::new("/proc/self/status");
        if let Ok(smeta) = fs::symlink_metadata(status) {
            let got = sibling(status, &smeta, None, 16, &mut fresh);
            assert!(got.and_then(|s| s.words).is_none(), "0-stat file over max_bytes must yield no words");
        }

        // 5. Binary/non-UTF-8 and oversized files in a folder are skipped cleanly without panicking.
        let folder = root.join("projects/-mixed/memory");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("mine.md"), note(9)).unwrap();
        fs::write(folder.join("binary.md"), [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
        fs::write(folder.join("huge.md"), "a".repeat((1 << 20) + 64)).unwrap();
        fs::write(folder.join("good.md"), note(9)).unwrap();
        let ans = ask(&ctx(), &folder, &note(9));
        assert_eq!(ans["ok"], true);
        assert_eq!(ans["pairs"], json!([["good.md", 1.0]]), "{ans}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Cache bounds entries, distinct folders, and total word hashes; updating an existing large folder does not
    /// double-count itself into evicting sibling folders, and a single oversized folder is never stored past the cap.
    #[test]
    fn cache_bounds_entries_folders_words_and_avoids_self_eviction() {
        let make = |n: usize, words_each: usize| -> Folder {
            let stamp = Stamp { dev: 1, ino: 1, size: 1, mtime: (1, 1), ctime: (1, 1) };
            (0..n)
                .map(|i| {
                    let w: Arc<[u64]> = (0..words_each as u64).collect::<Vec<_>>().into();
                    (format!("n{i}.md"), Seen { stamp, words: Some(w) })
                })
                .collect()
        };

        let mut cache = Cache::default();
        let a = PathBuf::from("/mem/a");
        let b = PathBuf::from("/mem/b");
        let c = PathBuf::from("/mem/c");

        // Replacing `a` (6 entries, > half of cap 10) must NOT double-count and evict `b` (3 entries).
        cache.store(a.clone(), make(6, 2), 10, 4, 100);
        cache.store(b.clone(), make(3, 2), 10, 4, 100);
        assert_eq!((cache.folders.len(), cache.entries, cache.words), (2, 9, 18));
        cache.store(a.clone(), make(6, 2), 10, 4, 100);
        assert!(cache.contains_key(&b), "updating folder a must not self-evict folder b");
        assert_eq!((cache.folders.len(), cache.entries, cache.words), (2, 9, 18));

        // A single folder past max_entries or max_words is never inserted past the bound.
        cache.store(c.clone(), make(11, 1), 10, 4, 100);
        assert!(!cache.contains_key(&c), "oversized entry folder must not bypass max_entries");
        cache.store(c.clone(), make(2, 60), 10, 4, 100);
        assert!(!cache.contains_key(&c), "oversized word folder must not bypass max_words");
        assert!(cache.contains_key(&a) && cache.contains_key(&b));

        // Exceeding max_folders or max_words across folders resets the cache cleanly.
        cache.store(c.clone(), make(1, 2), 10, 2, 100);
        assert_eq!((cache.folders.len(), cache.entries, cache.words), (1, 1, 2));
        assert!(cache.contains_key(&c) && !cache.contains_key(&a));

        // Census reports live counters and bounds.
        let stats = cache_stats();
        assert_eq!(stats["bound_entries"], KEPT_MAX);
        assert_eq!(stats["bound_folders"], KEPT_FOLDERS_MAX);
        assert_eq!(stats["bound_words"], KEPT_WORDS_MAX);
        assert_eq!(stats["bound_bytes"], (KEPT_WORDS_MAX as u64) * 8);
    }

    #[test]
    fn cache_stats_bytes_includes_metadata_overhead_above_word_hashes() {
        let root = std::env::temp_dir().join(format!("g5-memdup-meta-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join("projects/-meta/memory");
        fs::create_dir_all(&folder).unwrap();
        for i in 0..8 {
            fs::write(folder.join(format!("note-{i:03}.md")), note(i)).unwrap();
        }
        let ans = ask(&ctx(), &folder, &note(0));
        assert_eq!(ans["ok"], true);
        let stats = kept().lock().unwrap_or_else(|e| e.into_inner()).stats_json();
        let words = stats["words"].as_u64().unwrap();
        let bytes = stats["bytes"].as_u64().unwrap();
        assert_eq!(stats["skipped"], json!(false), "{stats}");
        assert!(words > 0, "{stats}");
        assert!(
            bytes > words * 8,
            "cache_stats bytes must include folder/filename/struct overhead above raw word hashes: {stats}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_stats_reports_skipped_when_cache_lock_is_held() {
        let stamp = Stamp { dev: 1, ino: 1, size: 1, mtime: (1, 1), ctime: (1, 1) };
        let mut folder = Folder::new();
        folder.insert("n0.md".into(), Seen { stamp, words: Some(Arc::from([1u64, 2, 3])) });
        let mut cache = Cache::default();
        cache.store(PathBuf::from("/mem/locked"), folder, KEPT_MAX, KEPT_FOLDERS_MAX, KEPT_WORDS_MAX);
        let local = Mutex::new(cache);

        let unlocked = cache_stats_of(&local);
        assert_eq!(unlocked["skipped"], json!(false), "{unlocked}");
        assert_eq!(unlocked["words"], json!(3), "{unlocked}");
        assert!(unlocked["bytes"].as_u64().unwrap() > 3 * 8, "{unlocked}");

        let _guard = local.lock().unwrap();
        let skipped = cache_stats_of(&local);
        assert_eq!(skipped["skipped"], json!(true), "{skipped}");
        assert_eq!(skipped["folders"], json!(0), "{skipped}");
        assert_eq!(skipped["entries"], json!(0), "{skipped}");
        assert_eq!(skipped["words"], json!(0), "{skipped}");
        assert_eq!(skipped["bytes"], json!(0), "{skipped}");
        assert_eq!(skipped["bound_words"], json!(KEPT_WORDS_MAX), "{skipped}");
    }

    #[test]
    fn words_of_into_matches_telling_words_across_reused_scratch() {
        use fleetd_housekeeping::memory_gc::telling_words;

        let a = "---\nname: Alpha Note\ndescription: Shared Context\n---\nFoo_bar baz-123 repeated foo_bar the memory\n";
        let b = "---\nmetadata:\n  name: alpha note\n  description: shared context\n---\nFOO_BAR baz-123 extra_token\n";
        let mut buf = Vec::new();
        let wa = words_of_into(a, &mut buf);
        let wb = words_of_into(b, &mut buf);
        let ta = telling_words(a);
        let tb = telling_words(b);
        assert_eq!(wa.len(), ta.len());
        assert_eq!(wb.len(), tb.len());
        assert_eq!(common(&wa, &wb), ta.intersection(&tb).count());
    }
}
