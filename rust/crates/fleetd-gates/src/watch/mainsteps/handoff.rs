//! The predecessor's private state, lock and bare cache.

use super::{is_oid, Pending, BODY_BYTES};
use fleetd_infra::{child, crypto::sha256_hex, fs as io_fs, json::decode_strict, pyjson};
use serde_json::{json, Value};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MAIN: &str = "refs/heads/main";
pub(super) const FETCHED: &str = "refs/current-main-watch/fetched";
const RECORD_BYTES: u64 = 4096;
const PENDING_BYTES: u64 = 2 * BODY_BYTES as u64 + 1024;
const PACK_BYTES: usize = 64 * 1024 * 1024;
const IDLE_RACY_NS: i128 = 2_000_000_000;
const NANOS_PER_SEC: i128 = 1_000_000_000;

#[cfg(test)]
static TEST_IDLE_NOW_SHIFT_NS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// One holder of the test idle-clock shift at a time: with two tests shifting the same process-global clock in
/// parallel, the second's save/restore dropped the first's shift back to 0 mid-test (the first then saw an
/// unshifted, racy clock and its idle pass spawned git). Serialized here rather than saved/restored per test.
#[cfg(test)]
static TEST_IDLE_CLOCK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(super) struct IdleClockShiftGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: i64,
}

#[cfg(test)]
impl Drop for IdleClockShiftGuard {
    fn drop(&mut self) {
        TEST_IDLE_NOW_SHIFT_NS.store(self.prev, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(super) fn shift_idle_clock_ns(shift_ns: i64) -> IdleClockShiftGuard {
    let lock = TEST_IDLE_CLOCK_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prev = TEST_IDLE_NOW_SHIFT_NS.swap(shift_ns, std::sync::atomic::Ordering::SeqCst);
    IdleClockShiftGuard { _lock: lock, prev }
}

fn idle_now_ns() -> Option<i128> {
    let base = fleetd_infra::time::unix_now_ns()?;
    #[cfg(test)]
    let base = base.saturating_add(i128::from(
        TEST_IDLE_NOW_SHIFT_NS.load(std::sync::atomic::Ordering::SeqCst),
    ));
    Some(base)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    uid: u32,
    mode: u32,
    nlink: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl FileStamp {
    fn from_meta(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            uid: m.uid(),
            mode: m.mode(),
            nlink: m.nlink(),
            mtime_ns: i128::from(m.mtime()) * NANOS_PER_SEC + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * NANOS_PER_SEC + i128::from(m.ctime_nsec()),
        }
    }

    fn is_settled(&self, now_ns: i128) -> bool {
        now_ns - self.mtime_ns.max(self.ctime_ns) >= IDLE_RACY_NS
    }
}

fn regular_stamp(path: &Path) -> Option<FileStamp> {
    let m = path.symlink_metadata().ok()?;
    m.is_file().then(|| FileStamp::from_meta(&m))
}

fn opt_regular_stamp(path: &Path) -> Option<Option<FileStamp>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Some(Some(FileStamp::from_meta(&m))),
        Err(e) if e.kind() == ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

fn dir_stamp(path: &Path) -> Option<FileStamp> {
    let m = path.symlink_metadata().ok()?;
    m.is_dir().then(|| FileStamp::from_meta(&m))
}

fn opt_dir_stamp(path: &Path) -> Option<Option<FileStamp>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => Some(Some(FileStamp::from_meta(&m))),
        Err(e) if e.kind() == ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

/// Filesystem-verified idle snapshot of a settled `main-steps` handoff (`tip == cursor == fetched`,
/// no pending work, no legacy pager failure). When every checked path's ownership, permissions,
/// absence invariants, and settled stat stamps still match under the exclusive lock, an unchanged
/// wakeup proves idle with zero `git` subprocess spawns; any mismatch or racy timestamp falls
/// straight through to the full `Handoff::open` + `Handoff::mirror` path.
#[derive(Clone, Debug)]
pub(super) struct VerifiedIdle {
    dir: PathBuf,
    source: PathBuf,
    trunk_ref: String,
    tip: String,
    uid: u32,
    cursor_file: FileStamp,
    source_config: FileStamp,
    cache_config: FileStamp,
    fetched_loose: Option<FileStamp>,
    packed_refs: Option<FileStamp>,
    objects_pack_dir: FileStamp,
    fetched_dir: Option<FileStamp>,
}

fn digest(value: &Value) -> String {
    sha256_hex(pyjson::dumps_value(value, None, false).as_bytes())
}

pub(super) fn sweep_key(scope: &str, start: &str, end: &str) -> String {
    format!("current-main-sweep:{}", &digest(&json!([scope, start, end]))[..48])
}

// This is not the former pager's scope. Either watcher refuses a pending row it does not own until
// the producing sender acknowledges it. After acknowledgement either can read the same cursor.
fn native_pager_scope() -> String {
    digest(&json!(["fleetd", "auto-land", super::ROOM]))
}

fn say(what: &str, e: impl std::fmt::Display) -> String {
    format!("main-steps {what}: {e}")
}

fn private_file(m: &fs::Metadata, uid: u32) -> bool {
    m.is_file() && m.nlink() == 1 && m.uid() == uid && m.mode() & 0o077 == 0
}

fn record(dir: &Path, name: &str, cap: u64, uid: u32) -> Result<Option<Value>, String> {
    match io_fs::read_no_follow_meta(&dir.join(name), cap, false) {
        Ok((data, _, meta)) if private_file(&meta, uid) => decode_strict(&data).map(Some).map_err(|e| say(name, e)),
        Ok(_) => Err(say(name, "not a private regular state file")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(say(name, e)),
    }
}

fn absent(path: &Path) -> Result<(), String> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(say("git topology", e)),
        Ok(_) => Err(say("git topology", "redirected Git directories, alternate objects or grafts are not supported")),
    }
}

fn save(dir: &Path, name: &str, record: Value) -> Result<(), String> {
    let bytes = format!("{record}\n");
    io_fs::replace_atomic(&dir.join(name), bytes.as_bytes(), io_fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| say(name, e))
}

fn read_cursor(doc: &Value, scope: &str) -> Result<String, String> {
    doc.as_object().filter(|o| o.len() == 3 && doc["version"].as_u64() == Some(1) && doc["scope"].as_str() == Some(scope))
        .and_then(|_| doc["commit"].as_str()).filter(|s| is_oid(s)).map(str::to_owned)
        .ok_or_else(|| say("cursor.json", "invalid cursor or watched origin changed; manual reconciliation required"))
}

fn read_pending(v: &Value, scope: &str, cursor: &str) -> Result<Pending, String> {
    let invalid = || say("pending.json", "invalid pending sweep; manual reconciliation required");
    let field = |k: &str| v[k].as_str().ok_or_else(invalid);
    let (from, to, key, body, pager_scope) = (field("from")?, field("to")?, field("id")?, field("body")?, field("pager_scope")?);
    if !v.as_object().is_some_and(|o| o.len() == 8) || v["version"].as_u64() != Some(1) || field("scope")? != scope
        || !is_oid(from) || !is_oid(to) || from.len() != to.len() || from == to || (cursor != from && cursor != to)
        || key != sweep_key(scope, from, to) || body.is_empty() || !body.is_ascii() || body.len() > BODY_BYTES
        || field("body_digest")? != digest(&json!(body)) || pager_scope.len() != 64
        || !pager_scope.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    if cursor == from && pager_scope != native_pager_scope() {
        return Err(say("pending.json", "predecessor sweep is not acknowledged; manual reconciliation required"));
    }
    Ok(Pending { from: from.into(), to: to.into(), key: key.into(), text: body.into() })
}

/// Every Git command gets the lesser of the clock's remaining wall and the watch's Git wall. The object
/// transfer does not use any transport: it packs just tip minus fetched and indexes the bounded pack locally.
pub(super) struct Git {
    deadline: Instant,
    per_call: Duration,
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_HANDOFF_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static TEST_CONFIG_AFTER_ORIGIN: std::cell::Cell<Option<PathBuf>> = const { std::cell::Cell::new(None) };
}

impl Git {
    pub(super) fn new(per_call: Duration, job_until: Option<Instant>) -> Self {
        let until = Instant::now() + per_call;
        Self { deadline: job_until.map_or(until, |job| job.min(until)), per_call }
    }

    fn run(&self, git_dir: &Path, args: &[&str], stdin: Option<&[u8]>, cap: usize) -> Result<child::Bounded, String> {
        #[cfg(test)]
        TEST_HANDOFF_GIT_CALLS.with(|c| c.set(c.get() + 1));
        let left = self.deadline.saturating_duration_since(Instant::now()).min(self.per_call);
        if left.is_zero() {
            return Err(say("local Git", "watch deadline expired"));
        }
        let mut cmd = Command::new("git");
        cmd.args(child::QUIET_GIT).args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsync=objects,reference", "--git-dir"]).arg(git_dir).args(args);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(name);
            }
        }
        cmd.envs([
            ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_NO_REPLACE_OBJECTS", "1"),
            ("GIT_TERMINAL_PROMPT", "0"), ("GIT_ALLOW_PROTOCOL", ""), ("GIT_NO_LAZY_FETCH", "1"),
        ]);
        child::capped(&mut cmd, stdin, left, cap).map_err(|e| say("local Git", e))
    }

    pub(super) fn evidence(&self, dir: &Path, args: &[&str]) -> crate::land::git::Ran {
        const READ_BYTES: usize = 32 * 1024 * 1024;
        let error = |why: String| crate::land::git::Ran { code: -1, out: String::new(), err: why };
        match self.run(dir, args, None, READ_BYTES + 1) {
            Ok(r) if r.out.len() <= READ_BYTES => crate::land::git::Ran {
                code: r.code().unwrap_or(-1), out: String::from_utf8_lossy(&r.out).into_owned(), err: String::new(),
            },
            Ok(_) => error(say(args[0], "evidence output exceeds bound")),
            Err(why) => error(why),
        }
    }

    fn check(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
        let ran = self.run(dir, args, None, 4097)?;
        if ran.code() == Some(0) && ran.out.len() <= 4096 {
            Ok(ran.out)
        } else {
            // Git can include a configured URL in stderr; do not emit it or its environment.
            Err(say(args[0], format_args!("local Git refused or timed out (exit {:?})", ran.code())))
        }
    }

    fn oid(&self, dir: &Path, name: &str) -> Result<String, String> {
        let out = self.check(dir, &["rev-parse", "--verify", "--end-of-options", name])?;
        let oid = std::str::from_utf8(&out).ok().and_then(|s| s.strip_suffix('\n')).filter(|s| is_oid(s));
        oid.map(str::to_owned).ok_or_else(|| say("local Git", "expected one full object id"))
    }

    fn ancestor(&self, dir: &Path, ancestor: &str, tip: &str) -> Result<(), String> {
        self.check(dir, &["merge-base", "--is-ancestor", ancestor, tip]).map(|_| ())
            .map_err(|_| say("cache", "lost history, lagging source, or a non-fast-forward; neither ref nor cursor advanced"))
    }

    fn full(&self, dir: &Path) -> Result<(), String> {
        if self.check(dir, &["rev-parse", "--is-shallow-repository"])? != b"false\n" {
            return Err(say("git topology", "requires full history"));
        }
        for file in ["objects/info/alternates", "info/grafts"] {
            absent(&dir.join(file))?;
        }
        Ok(())
    }

    pub(super) fn origin(&self, source: &Path, ref_name: &str) -> Result<String, String> {
        let remote = ref_name.strip_prefix("refs/remotes/").and_then(|r| r.strip_suffix("/main"))
            .filter(|r| !r.is_empty() && !r.contains('/')).ok_or_else(|| say("source", "expected a remote's main ref"))?;
        let out = self.check(source, &["remote", "get-url", "--all", "--end-of-options", remote])?;
        #[cfg(test)]
        if let Some(replacement) = TEST_CONFIG_AFTER_ORIGIN.with(std::cell::Cell::take) {
            std::fs::rename(replacement, source.join("config")).unwrap();
        }
        std::str::from_utf8(&out).ok().and_then(|s| s.strip_suffix('\n'))
            .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control()))
            .map(str::to_owned).ok_or_else(|| say("source", "expected one remote URL"))
    }
}

pub(super) struct Handoff {
    dir: PathBuf,
    cache: PathBuf,
    pub scope: String,
    pub cursor: String,
    pub pending: Option<Pending>,
    _lock: io_fs::LockGuard,
}

fn fetched_dir_rel() -> &'static Path {
    Path::new(FETCHED).parent().unwrap_or_else(|| Path::new("refs"))
}

impl Handoff {
    pub(super) fn open(dir: &Path, git: &Git, origin: &str, uid: u32) -> Result<Self, String> {
        let meta = dir.symlink_metadata().map_err(|e| say("handover directory", e))?;
        if !dir.is_absolute() || !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0
            || dir.canonicalize().map_err(|e| say("handover directory", e))? != dir
        {
            return Err(say("handover directory", "expected the absolute, private, non-symlink predecessor state directory"));
        }
        let lock_path = dir.join("lock");
        let lock = io_fs::LockGuard::try_existing(&lock_path).map_err(|e| say("predecessor lock", e))?;
        let opened = lock.metadata().map_err(|e| say("predecessor lock", e))?;
        if !private_file(&opened, uid) {
            return Err(say("predecessor lock", "expected a private regular lock"));
        }
        if !lock.names(&lock_path).map_err(|e| say("predecessor lock", e))? {
            return Err(say("predecessor lock", "lock changed while opening"));
        }
        let doc = record(dir, "cursor.json", RECORD_BYTES, uid)?.ok_or_else(|| say("cursor.json", "missing acknowledged Python cursor"))?;
        // Keep the predecessor's exact spelling for its scope, pending keys and cache check below.
        // Only try GitHub's other HTTPS spelling if the cursor does not match the current one.
        let mut scope = digest(&json!([origin, MAIN]));
        let alternate = if doc["scope"].as_str() == Some(&scope) { None } else { super::github_alternate(origin) };
        if let Some(other) = &alternate {
            scope = digest(&json!([other, MAIN]));
        }
        let origin = alternate.as_deref().unwrap_or(origin);
        let cursor = read_cursor(&doc, &scope)?;
        let pending = record(dir, "pending.json", PENDING_BYTES, uid)?.as_ref().map(|p| read_pending(p, &scope, &cursor)).transpose()?;
        if pending.is_none() && record(dir, "pager-failure.json", RECORD_BYTES, uid)?.is_some_and(|v| {
            v["scope"].as_str() == Some(scope.as_str()) && v["cursor"].as_str() == Some(cursor.as_str())
                && v["event"].as_str().is_some_and(|e| e.starts_with("current-main:"))
        }) {
            return Err(say("pager-failure.json", "unconfirmed legacy notification; manual reconciliation required"));
        }
        let cache = dir.join("cache.git");
        let m = cache.symlink_metadata().map_err(|e| say("cache", e))?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o022 != 0 {
            return Err(say("cache", "expected the predecessor's owned cache directory"));
        }
        absent(&cache.join("commondir"))?;
        for component in ["objects", "objects/pack", "refs", "refs/current-main-watch"] {
            match cache.join(component).symlink_metadata() {
                Ok(m) if m.is_dir() && m.uid() == uid => (),
                Err(e) if component == "refs/current-main-watch" && e.kind() == ErrorKind::NotFound => (),
                _ => return Err(say("cache", "Git objects and refs must stay inside the dedicated cache")),
            }
        }
        if git.check(&cache, &["rev-parse", "--is-bare-repository"])? != b"true\n"
            || git.check(&cache, &["remote", "get-url", "--all", "origin"])? != format!("{origin}\n").as_bytes()
        {
            return Err(say("cache", "expected the predecessor's bare repository for the same origin"));
        }
        git.full(&cache)?;
        Ok(Self { dir: dir.into(), cache, scope, cursor, pending, _lock: lock })
    }

    /// This runs before settle and before the room door, even while a native post is pending. No branch,
    /// tag, FETCH_HEAD or source ref moves; only the dedicated cache ref is published, with its old id as CAS.
    pub(super) fn mirror(&self, git: &Git, source: &Path, tip: &str) -> Result<bool, String> {
        if source == self.cache.as_path() || !is_oid(tip) {
            return Err(say("source", "invalid or aliases the dedicated cache"));
        }
        let symbolic = git.run(&self.cache, &["symbolic-ref", "--quiet", FETCHED], None, 4097)?;
        if symbolic.code() != Some(1) {
            return Err(say("cache ref", "expected a direct ref"));
        }
        let old = git.oid(&self.cache, FETCHED)?;
        if git.check(&self.cache, &["cat-file", "-t", &old])? != b"commit\n"
            || git.check(&self.cache, &["cat-file", "-t", &self.cursor])? != b"commit\n"
        {
            return Err(say("cache", "fetched ref and acknowledged cursor must name commits"));
        }
        git.ancestor(&self.cache, &self.cursor, &old)?;
        if let Some(p) = &self.pending {
            git.ancestor(&self.cache, &p.from, &p.to)?;
            git.ancestor(&self.cache, &p.to, &old)?;
        }
        if old == tip {
            return Ok(false);
        }
        git.full(source)?;
        if git.check(source, &["cat-file", "-t", tip])? != b"commit\n" {
            return Err(say("source", "pinned tip is not a commit"));
        }
        git.ancestor(source, &old, tip)?;
        let revs = format!("{tip}\n^{old}\n");
        let pack = git.run(source, &["pack-objects", "--revs", "--stdout", "--quiet", "--threads=1", "--window-memory=16m"], Some(revs.as_bytes()), PACK_BYTES + 1)?;
        if pack.code() != Some(0) || pack.out.len() > PACK_BYTES || !pack.out.starts_with(b"PACK") {
            return Err(say("cache", "pack refused, timed out or exceeds the 64 MiB local transfer bound"));
        }
        let got = git.run(&self.cache, &["index-pack", "--stdin", "--strict", "--max-input-size=67108864"], Some(&pack.out), 4097)?;
        if got.code() != Some(0) {
            return Err(say("cache", "local pack failed verification or timed out"));
        }
        let exclude = format!("^{old}");
        git.check(&self.cache, &["rev-list", "--objects", "--quiet", "--missing=error", tip, &exclude])?;
        git.ancestor(&self.cache, &old, tip)?;
        git.check(&self.cache, &["update-ref", "--no-deref", FETCHED, tip, &old])?;
        Ok(true)
    }

    pub(super) fn repo(&self) -> &Path {
        &self.cache
    }

    pub(super) fn source_config_stamp(source: &Path) -> Option<FileStamp> {
        regular_stamp(&source.join("config"))
    }

    pub(super) fn capture_idle(
        dir: &Path,
        source: &Path,
        trunk_ref: &str,
        tip: &str,
        uid: u32,
        before_origin: Option<FileStamp>,
    ) -> Option<VerifiedIdle> {
        let cache = dir.join("cache.git");
        if absent(&dir.join("pending.json")).is_err()
            || absent(&dir.join("pager-failure.json")).is_err()
            || absent(&cache.join("commondir")).is_err()
            || absent(&cache.join("objects/info/alternates")).is_err()
            || absent(&cache.join("info/grafts")).is_err()
            || absent(&cache.join("shallow")).is_err()
            || absent(&cache.join("reftable")).is_err()
        {
            return None;
        }
        Some(VerifiedIdle {
            dir: dir.to_path_buf(),
            source: source.to_path_buf(),
            trunk_ref: trunk_ref.to_owned(),
            tip: tip.to_owned(),
            uid,
            cursor_file: regular_stamp(&dir.join("cursor.json"))?,
            // Never pair an already validated origin with a replacement config.
            source_config: Self::source_config_stamp(source).filter(|stamp| Some(*stamp) == before_origin)?,
            cache_config: regular_stamp(&cache.join("config"))?,
            fetched_loose: opt_regular_stamp(&cache.join(FETCHED))?,
            packed_refs: opt_regular_stamp(&cache.join("packed-refs"))?,
            objects_pack_dir: dir_stamp(&cache.join("objects/pack"))?,
            fetched_dir: opt_dir_stamp(&cache.join(fetched_dir_rel()))?,
        })
    }

    pub(super) fn verify_idle(
        cached: &VerifiedIdle,
        dir: &Path,
        source: &Path,
        trunk_ref: &str,
        tip: &str,
        uid: u32,
    ) -> bool {
        if cached.dir != dir
            || cached.source != source
            || cached.trunk_ref != trunk_ref
            || cached.tip != tip
            || cached.uid != uid
            || !is_oid(tip)
        {
            return false;
        }
        let Some(now_ns) = idle_now_ns() else {
            return false;
        };
        let Ok(meta) = dir.symlink_metadata() else { return false };
        if !dir.is_absolute()
            || !meta.is_dir()
            || meta.uid() != uid
            || meta.mode() & 0o077 != 0
            || dir.canonicalize().ok().as_deref() != Some(dir)
        {
            return false;
        }
        let lock_path = dir.join("lock");
        let Ok(lock) = io_fs::LockGuard::try_existing(&lock_path) else { return false };
        let Ok(opened) = lock.metadata() else { return false };
        if !private_file(&opened, uid) || !lock.names(&lock_path).unwrap_or(false) {
            return false;
        }
        let cache = dir.join("cache.git");
        if source == cache.as_path() {
            return false;
        }
        let Ok(cm) = cache.symlink_metadata() else { return false };
        if !cm.is_dir() || cm.uid() != uid || cm.mode() & 0o022 != 0 {
            return false;
        }
        if absent(&dir.join("pending.json")).is_err()
            || absent(&dir.join("pager-failure.json")).is_err()
            || absent(&cache.join("commondir")).is_err()
            || absent(&cache.join("objects/info/alternates")).is_err()
            || absent(&cache.join("info/grafts")).is_err()
            || absent(&cache.join("shallow")).is_err()
            || absent(&cache.join("reftable")).is_err()
        {
            return false;
        }
        for component in [Path::new("objects"), Path::new("objects/pack"), Path::new("refs"), fetched_dir_rel()] {
            match cache.join(component).symlink_metadata() {
                Ok(m) if m.is_dir() && m.uid() == uid => (),
                Err(e) if component == fetched_dir_rel() && e.kind() == ErrorKind::NotFound => (),
                _ => return false,
            }
        }
        let check_req = |path: &Path, want: FileStamp| -> bool {
            regular_stamp(path).is_some_and(|got| got == want && got.is_settled(now_ns))
        };
        let check_opt = |path: &Path, want: Option<FileStamp>| -> bool {
            match (opt_regular_stamp(path), want) {
                (Some(None), None) => true,
                (Some(Some(got)), Some(w)) => got == w && got.is_settled(now_ns),
                _ => false,
            }
        };
        let check_dir = |path: &Path, want: FileStamp| -> bool {
            dir_stamp(path).is_some_and(|got| got == want && got.is_settled(now_ns))
        };
        let check_opt_dir = |path: &Path, want: Option<FileStamp>| -> bool {
            match (opt_dir_stamp(path), want) {
                (Some(None), None) => true,
                (Some(Some(got)), Some(w)) => got == w && got.is_settled(now_ns),
                _ => false,
            }
        };
        // cursor.json must still be a private regular file owned by uid.
        if cached.cursor_file.uid != uid
            || cached.cursor_file.nlink != 1
            || cached.cursor_file.mode & 0o077 != 0
        {
            return false;
        }
        check_req(&dir.join("cursor.json"), cached.cursor_file)
            && check_req(&source.join("config"), cached.source_config)
            && check_req(&cache.join("config"), cached.cache_config)
            && check_opt(&cache.join(FETCHED), cached.fetched_loose)
            && check_opt(&cache.join("packed-refs"), cached.packed_refs)
            && check_dir(&cache.join("objects/pack"), cached.objects_pack_dir)
            && check_opt_dir(&cache.join(fetched_dir_rel()), cached.fetched_dir)
    }

    pub(super) fn store(&self, p: &Pending) -> Result<(), String> {
        save(&self.dir, "pending.json", json!({"version":1, "scope":self.scope, "pager_scope":native_pager_scope(),
            "from":p.from, "to":p.to, "id":p.key, "body":p.text, "body_digest":digest(&json!(&p.text))}))
    }

    pub(super) fn acknowledge(&mut self, p: &Pending) -> Result<(), String> {
        save(&self.dir, "cursor.json", json!({"version":1, "scope":self.scope, "commit":p.to}))?;
        self.cursor.clone_from(&p.to);
        self.clear_pending()
    }

    pub(super) fn sync_pending(&self) -> Result<(), String> {
        io_fs::sync_dir(&self.dir).map_err(|e| say("handover directory", e))
    }

    pub(super) fn clear_pending(&self) -> Result<(), String> {
        // A previous cursor rename may have reported a sync failure. Make it durable before clearing the debt.
        io_fs::sync_dir(&self.dir).map_err(|e| say("handover directory", e))?;
        for name in ["pager-failure.json", "pending.json"] {
            match fs::remove_file(self.dir.join(name)) {
                Ok(()) => (),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(say(name, e)),
            }
        }
        io_fs::sync_dir(&self.dir).map_err(|e| say("handover directory", e))
    }
}
