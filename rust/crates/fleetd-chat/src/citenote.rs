//! Read-time movement notes for `path:line` citations. A note is derived from git at display time and never changes
//! the stored row, a receipt, or whether the row prints.

use crate::citations::citation_lines;
use crate::citeanchor::recover_line;
use crate::gitread::git;
use crate::lineremap::{parse_hunk_headers, remap_line_through_hunks, DiffHunkWire, RemappedLineWire};
use crate::render::{field, Row};
use std::collections::HashMap;
use std::path::Path;

const MAX_CITES_PER_ROW: usize = 3;
const MAX_LOOKUPS_PER_READ: usize = 24;

pub(crate) struct CitationNotes {
    root: Option<String>,
    tip: Option<Option<String>>,
    bases: HashMap<String, Option<String>>,
    diffs: HashMap<(String, String), Option<Vec<DiffHunkWire>>>,
    blobs: HashMap<(String, String), Option<String>>,
    lookups: usize,
}

impl CitationNotes {
    pub(crate) fn new(root: Option<&Path>) -> Self {
        Self {
            root: root.and_then(|p| p.to_str().map(str::to_owned)),
            tip: None,
            bases: HashMap::new(),
            diffs: HashMap::new(),
            blobs: HashMap::new(),
            lookups: 0,
        }
    }

    fn tip(&mut self) -> Option<String> {
        if self.tip.is_none() {
            let answer = self.root.as_deref().and_then(|root| {
                let (rc, out) = git(root, &["rev-parse", "origin/main"]);
                (rc == Some(0)).then(|| String::from_utf8_lossy(&out).trim().to_owned()).filter(|s| !s.is_empty())
            });
            self.tip = Some(answer);
        }
        self.tip.clone().flatten()
    }

    fn base(&mut self, ts: &str) -> Option<String> {
        if let Some(got) = self.bases.get(ts) {
            return got.clone();
        }
        let got = self.root.as_deref().and_then(|root| {
            let before = format!("--before={ts}");
            let (rc, out) = git(root, &["rev-list", "-1", "--first-parent", &before, "origin/main"]);
            (rc == Some(0)).then(|| String::from_utf8_lossy(&out).trim().to_owned()).filter(|s| !s.is_empty())
        });
        self.bases.insert(ts.to_owned(), got.clone());
        got
    }

    fn hunks(&mut self, base: &str, tip: &str, path: &str) -> Option<Vec<DiffHunkWire>> {
        let key = (format!("{base}:{tip}"), path.to_owned());
        if let Some(got) = self.diffs.get(&key) {
            return got.clone();
        }
        let got = self.root.as_deref().and_then(|root| {
            let range = format!("{base}..{tip}");
            let (rc, out) = git(root, &["diff", "--no-color", "--no-ext-diff", "--unified=0", &range, "--", path]);
            (rc == Some(0)).then(|| parse_hunk_headers(&String::from_utf8_lossy(&out)))
        });
        self.diffs.insert(key, got.clone());
        got
    }

    /// `git show REV:PATH` blob text, cached per (rev, path); `None` when the path is absent at
    /// that rev or the blob is not UTF-8 (recovery is text-only, like sig-v2's orphaned arm).
    fn blob(&mut self, rev: &str, path: &str) -> Option<String> {
        let key = (rev.to_owned(), path.to_owned());
        if let Some(got) = self.blobs.get(&key) {
            return got.clone();
        }
        let got = self.root.as_deref().and_then(|root| {
            let spec = format!("{rev}:{path}");
            let (rc, out) = git(root, &["show", &spec]);
            (rc == Some(0)).then(|| String::from_utf8(out).ok()).flatten()
        });
        self.blobs.insert(key, got.clone());
        got
    }

    /// A cite the hunk algebra marked `modified`/`deleted`: ask where the cited *content* went
    /// (sig-v2 anchor stages 3 `Edited` + 5 `Fuzzy` via `citeanchor::recover_line`), printing
    /// `-> :N (edited|fuzzy s.NN)` on recovery and the honest dead note otherwise. Costs at most
    /// two cached `git show` reads plus one file scan per dead cite — inside the same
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
        let (Some(origin), Some(target)) = (self.blob(base, path), self.blob(tip, path)) else {
            return dead;
        };
        let Some(rec) = recover_line(&origin, &target, line, hunks) else { return dead };
        let how = match (rec.kind, rec.bps) {
            ("edited", 10_000) => "edited".to_owned(),
            (kind, bps) => format!("{kind} {:.2}", f64::from(bps) / 10_000.0),
        };
        format!("{path}:{line} -> :{} ({how})", rec.line)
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
            let Some(base) = self.base(&ts) else { continue };
            if base == tip {
                continue;
            }
            let Some(hunks) = self.hunks(&base, &tip, &path) else { continue };
            let got = remap_line_through_hunks(line, &hunks);
            let part = match got.status {
                "exact" => None,
                "shifted" => Some(format!("{path}:{line} -> :{}", got.line)),
                "modified" | "deleted" => {
                    Some(self.dead_or_recovered(&base, &tip, &path, line, &got, &hunks))
                }
                _ => None,
            };
            if let Some(part) = part.filter(|p| !parts.contains(p)) {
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
}
