//! The predecessor's private state, lock and bare cache. Keep its cursor and pending wire shape so one
//! acknowledged interval has one cursor, including when the sender changes at cutover.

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
const FETCHED: &str = "refs/gen5-main-watch/fetched";
const RECORD_BYTES: u64 = 4096;
const PENDING_BYTES: u64 = 2 * BODY_BYTES as u64 + 1024;
const PACK_BYTES: usize = 64 * 1024 * 1024;

fn digest(value: &Value) -> String {
    sha256_hex(pyjson::dumps_value(value, None, false).as_bytes())
}

pub(super) fn sweep_key(scope: &str, start: &str, end: &str) -> String {
    format!("gen5-main-sweep:{}", &digest(&json!([scope, start, end]))[..48])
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

impl Git {
    pub(super) fn new(per_call: Duration, job_until: Option<Instant>) -> Self {
        let until = Instant::now() + per_call;
        Self { deadline: job_until.map_or(until, |job| job.min(until)), per_call }
    }

    fn run(&self, git_dir: &Path, args: &[&str], stdin: Option<&[u8]>, cap: usize) -> Result<child::Bounded, String> {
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
                && v["event"].as_str().is_some_and(|e| e.starts_with("gen5-main:"))
        }) {
            return Err(say("pager-failure.json", "unconfirmed legacy notification; manual reconciliation required"));
        }
        let cache = dir.join("cache.git");
        let m = cache.symlink_metadata().map_err(|e| say("cache", e))?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o022 != 0 {
            return Err(say("cache", "expected the predecessor's owned cache directory"));
        }
        absent(&cache.join("commondir"))?;
        for component in ["objects", "objects/pack", "refs", "refs/gen5-main-watch"] {
            match cache.join(component).symlink_metadata() {
                Ok(m) if m.is_dir() && m.uid() == uid => (),
                Err(e) if component == "refs/gen5-main-watch" && e.kind() == ErrorKind::NotFound => (),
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
