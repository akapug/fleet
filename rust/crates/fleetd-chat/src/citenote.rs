//! Read-time movement notes for `path:line` citations. A note is derived from git at display time and never changes
//! the stored row, a receipt, or whether the row prints.

use crate::citations::citation_lines;
use crate::gitread::git;
use crate::lineremap::{parse_hunk_headers, remap_line_through_hunks, DiffHunkWire};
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
    lookups: usize,
}

impl CitationNotes {
    pub(crate) fn new(root: Option<&Path>) -> Self {
        Self {
            root: root.and_then(|p| p.to_str().map(str::to_owned)),
            tip: None,
            bases: HashMap::new(),
            diffs: HashMap::new(),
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
                "modified" => Some(format!("{path}:{line} dead (modified near :{})", got.line)),
                "deleted" => Some(format!("{path}:{line} dead (deleted near :{})", got.line)),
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

    #[test]
    fn a_shifted_citation_gets_a_read_time_note_in_a_real_checkout() {
        let dir = std::env::temp_dir().join(format!("fleet-citenote-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        run(&dir, &["init", "-q", "-b", "main"], None);
        fs::write(dir.join("src/a.rs"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        run(&dir, &["add", "src/a.rs"], None);
        run(&dir, &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-qm", "base"], Some("2026-01-01T00:00:00Z"));
        run(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"], None);
        fs::write(dir.join("src/a.rs"), "one\ninserted\ninserted\ntwo\nthree\nfour\nfive\n").unwrap();
        run(&dir, &["add", "src/a.rs"], None);
        run(&dir, &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-qm", "tip"], Some("2026-01-03T00:00:00Z"));
        run(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"], None);

        let mut row = Map::new();
        row.insert("text".into(), Value::String("see src/a.rs:4 for the answer".into()));
        row.insert("ts".into(), Value::String("2026-01-02T00:00:00Z".into()));
        let note = CitationNotes::new(Some(&dir)).note(&row);
        let _ = fs::remove_dir_all(&dir);
        assert!(note.contains("src/a.rs:4 -> :6"), "{note}");
    }
}
