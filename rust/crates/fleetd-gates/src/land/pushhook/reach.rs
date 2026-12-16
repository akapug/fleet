//! Reachability census for the export check's graph half (gen3 land/reach.py, hotfix 15ff51d56b93).
//!
//! A text node asks the facts cache (`t:<blob_sha>:<rel>`) BEFORE reading its blob from git, so a warm census spawns 0
//! `git cat-file` blob reads for text nodes it already holds facts for while reaching the exact same answer.

use super::super::git;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

const DOC_SUFFIXES: [&str; 2] = [".md", ".rst"];

#[derive(Clone, Debug, Default)]
pub struct NodeFacts {
    pub tokens: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct FactsCache {
    entries: BTreeMap<String, NodeFacts>,
}

impl FactsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<&NodeFacts> {
        self.entries.get(key)
    }

    pub fn insert(&mut self, key: String, facts: NodeFacts) {
        self.entries.insert(key, facts);
    }
}

#[derive(Clone, Debug)]
pub struct TreeSnapshot {
    pub shas: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CensusResult {
    pub reached: BTreeSet<String>,
    pub text_blob_reads: usize,
}

/// Snapshot `<path> -> <blob_sha>` of `rev` via one `git ls-tree -r -z` call.
pub fn git_tree_snapshot(repo: &Path, rev: &str) -> Result<TreeSnapshot, String> {
    if rev.trim().is_empty()
        || rev.starts_with('-')
        || rev.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(format!("git ls-tree {rev}: invalid revision"));
    }
    let ran = git::run(
        repo,
        &["ls-tree", "-r", "-z", "--end-of-options", rev],
        Duration::from_secs(60),
        &[],
    );
    if !ran.ok() {
        return Err(format!("git ls-tree {rev}: {}", ran.said(500)));
    }
    let mut shas = BTreeMap::new();
    for entry in ran.out.split('\0').filter(|e| !e.is_empty()) {
        let Some((meta, path)) = entry.split_once('\t') else { continue };
        let mut parts = meta.split_whitespace();
        let (_mode, kind, oid) = (parts.next(), parts.next(), parts.next());
        if kind == Some("blob") {
            if let Some(oid) = oid {
                shas.insert(path.to_owned(), oid.to_owned());
            }
        }
    }
    Ok(TreeSnapshot { shas })
}

/// Extract quoted/path-like tokens from a text or Python node.
fn extract_tokens(text: &str) -> NodeFacts {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i <= bytes.len() && i > start {
                if let Ok(s) = std::str::from_utf8(&bytes[start..i]) {
                    if !s.is_empty() && !s.contains('\n') {
                        tokens.push(s.to_owned());
                    }
                }
            }
        }
        i += 1;
    }
    NodeFacts { tokens }
}

fn collect_route_paths(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_route_paths(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_route_paths(v, out);
            }
        }
        _ => {}
    }
}

/// Walk the repository's reachable graph from `routes_path`, consulting `cache` BEFORE reading any text node blob.
pub fn census<F>(
    tree: &TreeSnapshot,
    routes_path: &str,
    cache: &mut FactsCache,
    mut read_blob: F,
) -> Result<CensusResult, String>
where
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let mut reached = BTreeSet::new();
    let mut queue = VecDeque::new();
    let mut text_blob_reads = 0usize;

    if let Some(routes_sha) = tree.shas.get(routes_path) {
        reached.insert(routes_path.to_owned());
        let key = format!("r:{routes_sha}:{routes_path}");
        let facts = if let Some(hit) = cache.get(&key) {
            hit.clone()
        } else {
            let text = read_blob(routes_sha)?;
            let mut roots = Vec::new();
            if let Some(text) = text {
                let val: Value = serde_json::from_str(&text)
                    .map_err(|err| format!("parse {routes_path}: {err}"))?;
                collect_route_paths(&val, &mut roots);
            }
            let f = NodeFacts { tokens: roots };
            cache.insert(key, f.clone());
            f
        };
        for root in facts.tokens {
            if tree.shas.contains_key(&root) && reached.insert(root.clone()) {
                queue.push_back(root);
            }
        }
    }

    while let Some(rel) = queue.pop_front() {
        let Some(sha) = tree.shas.get(&rel) else { continue };
        let is_py = rel.ends_with(".py");
        if !is_py && DOC_SUFFIXES.iter().any(|s| rel.ends_with(s)) {
            continue;
        }
        // gen3 15ff51d56b93: check the facts cache FIRST by (kind, blob_sha, rel) BEFORE reading the blob!
        let prefix = if is_py { "p" } else { "t" };
        let key = format!("{prefix}:{sha}:{rel}");
        let facts = if let Some(hit) = cache.get(&key) {
            hit.clone()
        } else {
            if !is_py {
                text_blob_reads += 1;
            }
            let Some(text) = read_blob(sha)? else { continue };
            let parsed = extract_tokens(&text);
            cache.insert(key, parsed.clone());
            parsed
        };
        for token in &facts.tokens {
            let candidate = token.trim_start_matches("./");
            if tree.shas.contains_key(candidate) && reached.insert(candidate.to_owned()) {
                queue.push_back(candidate.to_owned());
            }
        }
    }

    Ok(CensusResult { reached, text_blob_reads })
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn git_tree_snapshot_refuses_leading_dash_and_control_revs() {
        for rev in ["--full-tree", "-r", "", "HEAD\n--all", "HEAD\0"] {
            let err = git_tree_snapshot(Path::new("."), rev)
                .expect_err("invalid revision must be refused");
            assert!(
                err.contains("invalid revision"),
                "expected invalid revision error for {rev:?}, got {err}"
            );
        }
    }

    #[test]
    fn census_fails_closed_on_malformed_routes_json_without_poisoning_cache() {
        let tree = TreeSnapshot {
            shas: BTreeMap::from([("routes.json".to_owned(), "sha-bad".to_owned())]),
        };
        let mut cache = FactsCache::new();
        let res = census(&tree, "routes.json", &mut cache, |_| {
            Ok(Some("not-valid-json".to_owned()))
        });
        assert!(res.is_err(), "malformed routes.json must fail closed, got {res:?}");
        assert!(
            cache.get("r:sha-bad:routes.json").is_none(),
            "malformed routes.json must not poison FactsCache"
        );
    }
}
