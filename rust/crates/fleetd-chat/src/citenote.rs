//! Read-time movement notes for `path:line` citations. A note is derived from git at display time and never changes
//! the stored row, a receipt, or whether the row prints.
//!
//! goal/12: a cite's answer is a pure function of `(repo object store, origin/main tip, row ts,
//! path, line)` — the tip resolves from the ref files with no spawn, the `rev-list --before` base
//! and the `base..tip` diff are immutable once their commits are, and `cat-file --batch` answers
//! both blobs in one spawn. [`NOTE_CACHE`] holds the finished per-cite part across reads keyed on
//! exactly those inputs, so a repeated read spawns no git at all; a moved `origin/main` is a new
//! `tip` in the key and misses on its own. Only answers computed with every git read complete are
//! held — a timeout or failed read is retried on the next read, never served stale.

use crate::citations::citation_lines;
use crate::citeanchor::recover_line;
use crate::gitread::{git, git_stdin};
use crate::lineremap::{parse_hunk_headers, remap_line_through_hunks, DiffHunkWire, RemappedLineWire};
use crate::render::{field, Row};
use fleetd_infra::heap::Reading;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_CITES_PER_ROW: usize = 3;
const MAX_LOOKUPS_PER_READ: usize = 24;
/// Resident per-cite answers held across reads (LRU, oldest half evicted at the cap).
const NOTE_CACHE_CAP: usize = 8192;

/// What one cached citation answer is a function of: the shared object store (the common gitdir,
/// so linked worktrees of one repo share entries), the `origin/main` tip it was computed against,
/// the row's own timestamp (its `rev-list --before` base), and the cite itself.
#[derive(Clone, PartialEq, Eq, Hash)]
struct NoteKey {
    repo: PathBuf,
    tip: String,
    ts: String,
    path: String,
    line: u32,
}

#[derive(Default)]
struct NoteCache {
    seq: u64,
    /// (lru seq, the cite's display part — `None` is a proven "no note").
    entries: HashMap<NoteKey, (u64, Option<String>)>,
}

static NOTE_CACHE: OnceLock<Mutex<NoteCache>> = OnceLock::new();

fn note_cache() -> &'static Mutex<NoteCache> {
    NOTE_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![note_cache_census()]));
        Mutex::new(NoteCache::default())
    })
}

fn note_cache_census() -> Reading {
    let r = Reading::new(
        "chat.citenote.notes",
        "citenote.rs:NOTE_CACHE",
        "NOTE_CACHE_CAP (8192) resident cite-note answers",
    )
    .bound(NOTE_CACHE_CAP);
    let Some(cache) = NOTE_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, held| {
        let bytes: usize = held
            .entries
            .iter()
            .map(|(k, (_, v))| {
                k.repo.as_os_str().len()
                    + k.tip.capacity()
                    + k.ts.capacity()
                    + k.path.capacity()
                    + v.as_ref().map_or(0, String::capacity)
                    + 160
            })
            .sum();
        r.entries(held.entries.len()).bytes(bytes as u64)
    })
}

pub(crate) fn census() -> Vec<Reading> {
    vec![note_cache_census()]
}

fn note_cache_get(key: &NoteKey) -> Option<Option<String>> {
    let mut held = note_cache().lock().unwrap_or_else(|p| p.into_inner());
    let hit = held.entries.get(key).map(|(_, v)| v.clone());
    if hit.is_some() {
        held.seq = held.seq.wrapping_add(1);
        let seq = held.seq;
        if let Some(slot) = held.entries.get_mut(key) {
            slot.0 = seq;
        }
    }
    hit
}

fn note_cache_put(key: NoteKey, val: Option<String>) {
    let mut held = note_cache().lock().unwrap_or_else(|p| p.into_inner());
    if !held.entries.contains_key(&key) && held.entries.len() >= NOTE_CACHE_CAP {
        let mut by_age: Vec<(u64, NoteKey)> = held.entries.iter().map(|(k, (s, _))| (*s, k.clone())).collect();
        by_age.sort_unstable_by_key(|(s, _)| *s);
        let drop_n = by_age.len() / 2;
        for (_, old) in by_age.into_iter().take(drop_n) {
            held.entries.remove(&old);
        }
    }
    held.seq = held.seq.wrapping_add(1);
    let seq = held.seq;
    held.entries.insert(key, (seq, val));
}

/// What `rev-list --before` answered for a row ts: the base commit, a proven-empty walk (no note is
/// possible — deterministic, cacheable), or a read that did not complete (never held).
#[derive(Clone)]
enum BaseAnswer {
    Commit(String),
    Empty,
    Failed,
}

/// The `base..tip` hunk headers for one path, or a read that did not complete.
#[derive(Clone)]
enum DiffAnswer {
    Hunks(Vec<DiffHunkWire>),
    Failed,
}

/// One side of a dead cite's blob pair: the blob's text, git's own `missing` (the path is absent at
/// that rev, or the blob is not UTF-8 — both immutable answers, recovery is text-only), or a read
/// that did not complete.
#[derive(Clone)]
enum BlobAnswer {
    Text(String),
    Missing,
    Failed,
}

/// One `cat-file --batch` record: a blob's bytes, another object's header (its body was consumed;
/// the answer defers to the `git show` read it always was), or git's own `missing`.
enum BatchObj {
    Blob(Vec<u8>),
    Other,
    Missing,
}

/// The two records `git cat-file --batch` prints for the pair's specs, in request order. `None` when
/// the stream does not parse — the caller treats both sides as failed reads and retries next read.
fn parse_blob_batch(raw: &[u8]) -> Option<[BatchObj; 2]> {
    let mut pos = 0usize;
    let mut out = [BatchObj::Missing, BatchObj::Missing];
    for slot in out.iter_mut() {
        let nl = raw.get(pos..)?.iter().position(|&b| b == b'\n')? + pos;
        let header = std::str::from_utf8(raw.get(pos..nl)?).ok()?;
        pos = nl + 1;
        let mut parts = header.split_whitespace();
        let (Some(_name), Some(kind)) = (parts.next(), parts.next()) else {
            return None;
        };
        match kind {
            "missing" => *slot = BatchObj::Missing,
            "blob" | "tree" | "commit" | "tag" => {
                let size: usize = parts.next()?.parse().ok()?;
                if parts.next().is_some() {
                    return None;
                }
                let body = raw.get(pos..pos.checked_add(size)?)?;
                pos += size;
                if pos < raw.len() && raw[pos] == b'\n' {
                    pos += 1;
                }
                *slot = if kind == "blob" { BatchObj::Blob(body.to_vec()) } else { BatchObj::Other };
            }
            _ => return None,
        }
    }
    Some(out)
}

/// The pre-goal/12 `git show REV:PATH` read, kept for the non-blob objects `cat-file --batch`
/// reports (a cited path carries a file extension, so a tree or gitlink is the pathological case —
/// its note must not change).
fn show_answer(root: &str, spec: &str) -> BlobAnswer {
    let (rc, out) = git(root, &["show", spec]);
    if rc != Some(0) {
        return BlobAnswer::Failed;
    }
    match String::from_utf8(out) {
        Ok(text) => BlobAnswer::Text(text),
        Err(_) => BlobAnswer::Missing,
    }
}

pub(crate) struct CitationNotes {
    root: Option<String>,
    /// The common gitdir, resolved lazily: the resident cache's repo key (None outer = unresolved).
    repo: Option<Option<PathBuf>>,
    tip: Option<Option<String>>,
    bases: HashMap<String, BaseAnswer>,
    diffs: HashMap<(String, String), DiffAnswer>,
    pairs: HashMap<(String, String, String), (BlobAnswer, BlobAnswer)>,
    lookups: usize,
    /// Set whenever a git read inside the cite being computed did not complete; only clean answers
    /// reach [`NOTE_CACHE`].
    cite_failed: bool,
}

impl CitationNotes {
    pub(crate) fn new(root: Option<&Path>) -> Self {
        Self {
            root: root.and_then(|p| p.to_str().map(str::to_owned)),
            repo: None,
            tip: None,
            bases: HashMap::new(),
            diffs: HashMap::new(),
            pairs: HashMap::new(),
            lookups: 0,
            cite_failed: false,
        }
    }

    /// The common gitdir both this read's git calls and the resident cache key on, so linked
    /// worktrees of one repository share answers. `None` when the root is no readable checkout —
    /// the cite then computes uncached, exactly as before.
    fn repo(&mut self) -> Option<PathBuf> {
        if self.repo.is_none() {
            self.repo = Some(self.root.as_deref().and_then(|root| {
                let dir = Path::new(root);
                fleetd_infra::revlist_cache::gitdirs_no_spawn(dir)
                    .map(|(_, common)| common)
                    .or_else(|| std::fs::canonicalize(dir).ok())
            }));
        }
        self.repo.clone().flatten()
    }

    fn tip(&mut self) -> Option<String> {
        if self.tip.is_none() {
            let answer = self.root.as_deref().and_then(|root| {
                // goal/12: the ref files answer in-process — fresh on every read, zero spawn —
                // and only an ambiguous or unreadable layout falls back to the rev-parse spawn.
                crate::gitread::rev_parse_no_spawn(root, "origin/main").or_else(|| {
                    let (rc, out) = git(root, &["rev-parse", "origin/main"]);
                    (rc == Some(0))
                        .then(|| String::from_utf8_lossy(&out).trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
            });
            self.tip = Some(answer);
        }
        self.tip.clone().flatten()
    }

    /// The first-parent commit on `tip`'s history before the row's `ts`, asked against the tip sha
    /// this read already resolved rather than the moving ref name — the same answer, and the
    /// `(tip, ts)` pair is what the resident cache keys on.
    fn base(&mut self, ts: &str, tip: &str) -> BaseAnswer {
        if let Some(got) = self.bases.get(ts).cloned() {
            if matches!(got, BaseAnswer::Failed) {
                self.cite_failed = true;
            }
            return got;
        }
        let got = self
            .root
            .as_deref()
            .map(|root| {
                let before = format!("--before={ts}");
                let (rc, out) = git(root, &["rev-list", "-1", "--first-parent", &before, tip]);
                if rc != Some(0) {
                    return BaseAnswer::Failed;
                }
                let sha = String::from_utf8_lossy(&out).trim().to_owned();
                if sha.is_empty() { BaseAnswer::Empty } else { BaseAnswer::Commit(sha) }
            })
            .unwrap_or(BaseAnswer::Failed);
        if matches!(got, BaseAnswer::Failed) {
            self.cite_failed = true;
        }
        self.bases.insert(ts.to_owned(), got.clone());
        got
    }

    fn hunks(&mut self, base: &str, tip: &str, path: &str) -> DiffAnswer {
        let key = (format!("{base}:{tip}"), path.to_owned());
        if let Some(got) = self.diffs.get(&key).cloned() {
            if matches!(got, DiffAnswer::Failed) {
                self.cite_failed = true;
            }
            return got;
        }
        let got = self
            .root
            .as_deref()
            .map(|root| {
                let range = format!("{base}..{tip}");
                let (rc, out) = git(root, &["diff", "--no-color", "--no-ext-diff", "--unified=0", &range, "--", path]);
                if rc != Some(0) {
                    return DiffAnswer::Failed;
                }
                DiffAnswer::Hunks(parse_hunk_headers(&String::from_utf8_lossy(&out)))
            })
            .unwrap_or(DiffAnswer::Failed);
        if matches!(got, DiffAnswer::Failed) {
            self.cite_failed = true;
        }
        self.diffs.insert(key, got.clone());
        got
    }

    /// The two blobs a dead cite's recovery reads — `base:path` then `tip:path` — in ONE
    /// `git cat-file --batch` spawn (goal/12), where two `git show` spawns ran before. git's own
    /// `missing` record is the definitive absent answer; a non-blob object keeps the `git show`
    /// read it always was so the printed note cannot change.
    fn blob_pair(&mut self, base: &str, tip: &str, path: &str) -> (BlobAnswer, BlobAnswer) {
        let key = (base.to_owned(), tip.to_owned(), path.to_owned());
        if let Some(got) = self.pairs.get(&key).cloned() {
            if matches!(got.0, BlobAnswer::Failed) || matches!(got.1, BlobAnswer::Failed) {
                self.cite_failed = true;
            }
            return got;
        }
        let specs = [format!("{base}:{path}"), format!("{tip}:{path}")];
        let input = format!("{}\n{}\n", specs[0], specs[1]);
        let mut answers = [BlobAnswer::Failed, BlobAnswer::Failed];
        if let Some(root) = self.root.clone() {
            let (rc, out) = git_stdin(&root, &["cat-file", "--batch"], input.as_bytes());
            if rc == Some(0) {
                if let Some(objs) = parse_blob_batch(&out) {
                    for (i, obj) in objs.iter().enumerate() {
                        answers[i] = match obj {
                            BatchObj::Missing => BlobAnswer::Missing,
                            BatchObj::Blob(bytes) => match String::from_utf8(bytes.clone()) {
                                Ok(text) => BlobAnswer::Text(text),
                                Err(_) => BlobAnswer::Missing,
                            },
                            BatchObj::Other => show_answer(&root, &specs[i]),
                        };
                    }
                }
            }
        }
        if matches!(answers[0], BlobAnswer::Failed) || matches!(answers[1], BlobAnswer::Failed) {
            self.cite_failed = true;
        }
        let pair = (answers[0].clone(), answers[1].clone());
        self.pairs.insert(key, pair.clone());
        pair
    }

    /// A cite the hunk algebra marked `modified`/`deleted`: ask where the cited *content* went
    /// (sig-v2 anchor stages 3 `Edited` + 5 `Fuzzy` via `citeanchor::recover_line`), printing
    /// `-> :N (edited|fuzzy s.NN)` on recovery and the honest dead note otherwise. Costs at most
    /// one `cat-file --batch` read plus one file scan per dead cite — inside the same
    /// `MAX_CITES_PER_ROW`/`MAX_LOOKUPS_PER_READ` bounds as the cite itself.
    fn dead_or_recovered(
        &mut self,
        base: &str,
        tip: &str,
        path: &str,
        line: u32,
        got: &RemappedLineWire,
        hunks: &[DiffHunkWire],
    ) -> String {
        let dead = format!("{path}:{line} dead ({} near :{})", got.status, got.line);
        let (origin, target) = self.blob_pair(base, tip, path);
        let (BlobAnswer::Text(origin), BlobAnswer::Text(target)) = (origin, target) else {
            return dead;
        };
        let Some(rec) = recover_line(&origin, &target, line, hunks) else { return dead };
        let how = match (rec.kind, rec.bps) {
            ("edited", 10_000) => "edited".to_owned(),
            (kind, bps) => format!("{kind} {:.2}", f64::from(bps) / 10_000.0),
        };
        format!("{path}:{line} -> :{} ({how})", rec.line)
    }

    /// One cite's display part against the already-resolved `tip`, or `None` when no move is
    /// proven. Every git read inside marks `cite_failed` on failure, so only complete answers are
    /// held by [`NOTE_CACHE`].
    fn compute_part(&mut self, ts: &str, tip: &str, path: &str, line: u32) -> Option<String> {
        let base = match self.base(ts, tip) {
            BaseAnswer::Commit(b) => b,
            _ => return None,
        };
        if base == tip {
            return None;
        }
        let hunks = match self.hunks(&base, tip, path) {
            DiffAnswer::Hunks(h) => h,
            DiffAnswer::Failed => return None,
        };
        let got = remap_line_through_hunks(line, &hunks);
        match got.status {
            "exact" => None,
            "shifted" => Some(format!("{path}:{line} -> :{}", got.line)),
            "modified" | "deleted" => {
                Some(self.dead_or_recovered(&base, tip, path, line, &got, &hunks))
            }
            _ => None,
        }
    }

    /// The cite's part through the resident cache: a hit answers with no git at all; a miss computes
    /// and holds the answer only when every git read inside completed.
    fn part(&mut self, ts: &str, tip: &str, path: &str, line: u32) -> Option<String> {
        let key = self.repo().map(|repo| NoteKey {
            repo,
            tip: tip.to_owned(),
            ts: ts.to_owned(),
            path: path.to_owned(),
            line,
        });
        if let Some(k) = &key {
            if let Some(hit) = note_cache_get(k) {
                return hit;
            }
        }
        self.cite_failed = false;
        let got = self.compute_part(ts, tip, path, line);
        if !self.cite_failed {
            if let Some(k) = key {
                note_cache_put(k, got.clone());
            }
        }
        got
    }

    /// The display-only suffix for `row`'s moved citations, empty when none can be proven moved.
    pub(crate) fn note(&mut self, row: &Row) -> String {
        let text = field(row, "text", "");
        let ts = field(row, "ts", "");
        if text.is_empty() || ts.is_empty() {
            return String::new();
        }
        let mut cited: Vec<(String, u32)> = Vec::new();
        for item in citation_lines(&text) {
            if !cited.contains(&item) {
                cited.push(item);
            }
        }
        if cited.is_empty() {
            return String::new();
        }
        let Some(tip) = self.tip() else { return String::new() };
        let mut parts = Vec::new();
        for (path, line) in cited.into_iter().take(MAX_CITES_PER_ROW) {
            if self.lookups >= MAX_LOOKUPS_PER_READ {
                break;
            }
            self.lookups += 1;
            if let Some(part) = self.part(&ts, &tip, &path, line).filter(|p| !parts.contains(p)) {
                parts.push(part);
            }
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" [citations on origin/main: {}]", parts.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value};
    use std::fs;
    use std::process::Command;

    fn run(dir: &Path, args: &[&str], at: Option<&str>) {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(args);
        if let Some(at) = at {
            cmd.env("GIT_AUTHOR_DATE", at).env("GIT_COMMITTER_DATE", at);
        }
        let out = cmd.output().expect("git runs");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn checkout(tag: &str, base: &str, tip: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleet-citenote-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        run(&dir, &["init", "-q", "-b", "main"], None);
        for (text, msg, at) in [(base, "base", "2026-01-01T00:00:00Z"), (tip, "tip", "2026-01-03T00:00:00Z")] {
            fs::write(dir.join("src/a.rs"), text).unwrap();
            run(&dir, &["add", "src/a.rs"], None);
            run(&dir, &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-qm", msg], Some(at));
            run(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"], None);
        }
        dir
    }

    fn note_for(dir: &Path, cite: &str) -> String {
        let mut row = Map::new();
        row.insert("text".into(), Value::String(format!("see {cite} for the answer")));
        row.insert("ts".into(), Value::String("2026-01-02T00:00:00Z".into()));
        CitationNotes::new(Some(dir)).note(&row)
    }

    #[test]
    fn a_shifted_citation_gets_a_read_time_note_in_a_real_checkout() {
        let dir = checkout(
            "shifted",
            "one\ntwo\nthree\nfour\nfive\n",
            "one\ninserted\ninserted\ntwo\nthree\nfour\nfive\n",
        );
        let note = note_for(&dir, "src/a.rs:4");
        let _ = fs::remove_dir_all(&dir);
        assert!(note.contains("src/a.rs:4 -> :6"), "{note}");
    }

    #[test]
    fn an_edited_citation_recovers_to_its_new_line() {
        // Edited stage accepts on entropy-qualified neighbor lines (anchor.rs:565-632).
        let dir = checkout(
            "edited",
            "quick brown fox\ntarget = find_the_needle();\nlazy dog sleeps well\npack my box now\n",
            "quick brown fox\ntarget = find_the_needle_v2();\nlazy dog sleeps well\npack my box now\n",
        );
        let note = note_for(&dir, "src/a.rs:2");
        let _ = fs::remove_dir_all(&dir);
        assert!(note.contains("src/a.rs:2 -> :2 (edited"), "{note}");
    }

    #[test]
    fn a_citation_moved_far_from_its_hunk_recovers_by_content() {
        // Verbatim content re-added at the tail is outside the hunk neighborhood: Fuzzy only.
        let dir = checkout(
            "fuzzy",
            "l01\nkeep = find_the_needle_value();\nl03\n",
            "l01\nxxxxx qqqqq zzzzz\nl03\nkeep = find_the_needle_value();\n",
        );
        let note = note_for(&dir, "src/a.rs:2");
        let _ = fs::remove_dir_all(&dir);
        assert!(note.contains("src/a.rs:2 -> :4 (fuzzy"), "{note}");
    }

    #[test]
    fn a_deleted_citation_recovers_by_content() {
        // A pure-deletion hunk has no Edited hull; the Fuzzy scan finds the moved text.
        let dir = checkout(
            "deleted",
            "h1\nh2\nmoved cited content survives\nx\ny\nf1\nf2\n",
            "h1\nh2\nf1\nf2\nmoved cited content survives\n",
        );
        let note = note_for(&dir, "src/a.rs:3");
        let _ = fs::remove_dir_all(&dir);
        assert!(note.contains("src/a.rs:3 -> :5 (fuzzy"), "{note}");
    }

    // danger: false-green: without the recovery guards a rewritten cite could print `-> :N`
    // for content that is gone — the read would claim a proven move that never happened.
    #[test]
    fn a_rewritten_citation_stays_dead() {
        let dir = checkout(
            "dead",
            "alpha one\nbeta two cited marker xyzzy\ngamma three\ndelta four\n",
            "alpha one\nqqqq wwww eeee rrrr\ngamma three\ndelta four\n",
        );
        let note = note_for(&dir, "src/a.rs:2");
        let _ = fs::remove_dir_all(&dir);
        assert!(note.contains("src/a.rs:2 dead (modified near :2)"), "{note}");
    }

    /// goal/12: the cite's answer is a pure function of (repo, tip, ts, path, line), so the
    /// resident cache answers a second identical read — a fresh `CitationNotes`, as every
    /// `chat.read` builds — with zero git spawns. The dead cite's first read pays only the base
    /// rev-list, the path diff and ONE `cat-file --batch` for both blobs (two `git show` spawns
    /// ran before); the tip resolves from the ref files with no spawn.
    #[test]
    fn a_second_identical_read_spawns_no_git() {
        let dir = checkout(
            "resident",
            "h1\ntarget = find_the_needle();\nh3\n",
            "h1\nxxxxx qqqqq zzzzz\nh3\ntarget = find_the_needle();\n",
        );
        let before_first = crate::gitread::execs();
        let first = note_for(&dir, "src/a.rs:2");
        let first_spawns = crate::gitread::execs() - before_first;
        assert!(first.contains("src/a.rs:2 -> :4 (fuzzy"), "{first}");
        assert_eq!(first_spawns, 3, "first read: rev-list + diff + one batched blob pair");

        let before_second = crate::gitread::execs();
        let second = note_for(&dir, "src/a.rs:2");
        let second_spawns = crate::gitread::execs() - before_second;
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(second, first);
        assert_eq!(second_spawns, 0, "a repeated read must spawn no git");
    }
}
