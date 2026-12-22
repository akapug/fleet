use crate::land::git;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Origin {
    pub at: f64,
    pub commit: String,
    pub seat: Option<String>,
}

pub type Landed = BTreeMap<(String, String), Option<Origin>>;
const FLEET: &str = "rust/crates/fleetd-store/src/settings/shipped_fleet.json";
const FAB: &str = "rust/crates/fleetd-store/src/settings/shipped_fab.json";

/// Per-catalog history window and maximum blobs resident in one Git batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogLimits {
    pub revisions: usize,
    pub batch: usize,
}

struct Read<'a> {
    repo: &'a Path,
    until: Instant,
    limits: CatalogLimits,
}

impl Read<'_> {
    fn git(&self, args: &[&str]) -> Result<String, String> {
        self.git_input(args, None)
    }

    fn git_input(&self, args: &[&str], input: Option<&[u8]>) -> Result<String, String> {
        let left = self
            .until
            .checked_duration_since(Instant::now())
            .ok_or("switch arrival timeout")?;
        let got = git::run_input(
            self.repo,
            args,
            left,
            &[
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_NO_REPLACE_OBJECTS", "1"),
                ("GIT_NO_LAZY_FETCH", "1"),
            ],
            input,
        );
        if !got.ok() {
            return Err(format!(
                "git {}: {}",
                args[0],
                got.err.chars().take(160).collect::<String>()
            ));
        }
        Ok(got.out)
    }

    // Walk the current trunk graph once, oldest observation first. A fetch (or the
    // oldest retained reflog entry) gives an upper bound on the arrival time.
    fn arrivals(&self, trunk: &str) -> Result<HashMap<String, f64>, String> {
        if !trunk.starts_with("refs/")
            || trunk.contains(['@', '^', '~', ':', ' ', '\n'])
            || trunk.contains("..")
        {
            return Err("expected a full trunk ref".into());
        }
        let log = self
            .git(&[
                "reflog",
                "show",
                "--date=unix",
                "--format=%H %gd",
                trunk,
                "--",
            ])
            .map_err(|e| format!("no reflog of {trunk}: {e}"))?;
        let newest = log
            .lines()
            .next()
            .and_then(parse_move)
            .ok_or_else(|| format!("no reflog of {trunk}"))?;
        let graph = self.git(&["rev-list", "--parents", trunk, "--"])?;
        if graph.split_whitespace().next() != Some(newest.0) {
            return Err(format!("reflog does not match {trunk}"));
        }
        let mut parents = HashMap::new();
        for line in graph.lines() {
            let mut ids = line.split_whitespace();
            if let Some(sha) = ids.next() {
                parents.insert(sha, ids);
            }
        }
        let mut arrived = HashMap::new();
        for line in log.lines().rev() {
            let (tip, at) = parse_move(line).ok_or("invalid trunk reflog entry")?;
            let mut todo = vec![tip];
            while let Some(sha) = todo.pop() {
                if let Some(ids) = parents.remove(sha) {
                    arrived.insert(sha.to_owned(), at);
                    todo.extend(ids);
                }
            }
        }
        Ok(arrived)
    }

    #[cfg(test)]
    fn note_cat_file_blobs(count: usize, bytes: usize) {
        TEST_CAT_FILE_BLOBS.with(|c| c.set(c.get() + count));
        TEST_CAT_FILE_BYTES.with(|c| c.set(c.get() + bytes));
    }
}

#[cfg(test)]
thread_local! {
    static TEST_CAT_FILE_BLOBS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_CAT_FILE_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parse_move(line: &str) -> Option<(&str, f64)> {
    let (sha, name) = line.split_once(' ')?;
    let (_, epoch) = name.strip_suffix('}')?.rsplit_once("@{")?;
    let at = epoch.parse::<u64>().ok()?;
    (git::is_oid(sha) && at > 0 && at <= crate::MAX_SAFE_SECS).then_some((sha, at as f64))
}

// Keep the byte position of each field's value. Let serde skip whole values so
// nested defaults, escaped documentation and the next row cannot supply a date.
fn fields(text: &str, start: usize) -> Option<BTreeMap<String, usize>> {
    let mut rest = text.get(start..)?.strip_prefix('{')?.trim_start();
    let mut fields = BTreeMap::new();
    while !rest.starts_with('}') {
        let mut key = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let name = key.next()?.ok()?;
        rest = rest[key.byte_offset()..]
            .trim_start()
            .strip_prefix(':')?
            .trim_start();
        if fields.insert(name, text.len() - rest.len()).is_some() {
            return None;
        }
        let mut value =
            serde_json::Deserializer::from_str(rest).into_iter::<serde::de::IgnoredAny>();
        value.next()?.ok()?;
        rest = rest[value.byte_offset()..].trim_start();
        if let Some(next) = rest.strip_prefix(',') {
            rest = next.trim_start();
        }
    }
    Some(fields)
}

fn entries(text: &str) -> Option<BTreeMap<String, usize>> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    let root = fields(text, text.len() - text.trim_start().len())?;
    fields(text, *root.get("keys")?)
}

// Blame locates the release row, not necessarily the edit to its default.
// Follow the catalog DAG (including both sides of merges) from those rows.
// Bound both the history window and the number of blobs resident at once.
#[derive(serde::Deserialize)]
struct Catalog {
    keys: HashMap<String, Row>,
}

#[derive(serde::Deserialize)]
struct Row {
    default: Option<serde_json::Value>,
}

struct Candidate<'a> {
    key: &'a str,
    blamed: &'a str,
    value: &'a serde_json::Value,
    date: &'a mut Option<Origin>,
}

#[derive(Clone, Copy)]
enum State<'a> {
    Different,
    Matching(Option<&'a str>),
}

const DIFF_TREE_EDGE_BATCH: usize = 16;
const DIFF_TREE_MAX_BATCH_BYTES: usize = 4 << 20;
const DIFF_TREE_MAX_EDGE_LINES: usize = 200;

/// Detect whether `text` holds all `key_count` entries of `"keys": { ... }` on single lines at one uniform
/// leading ASCII-space indentation. By the pigeonhole principle, if `key_count` parsed cleanly and there are
/// exactly `key_count` lines between `"keys": {` and its closing `}` each starting with `indent + '"'` and
/// ending with `}` or `},`, then every key entry is strictly single-line at `indent`.
fn detect_single_line_key_indent(text: &str, key_count: usize) -> Option<String> {
    if key_count == 0 {
        return None;
    }
    let mut lines = text.lines();
    let mut found_keys = false;
    for line in lines.by_ref() {
        if line.trim() == "\"keys\": {" {
            found_keys = true;
            break;
        }
    }
    if !found_keys {
        return None;
    }
    let mut indent: Option<String> = None;
    for (count, line) in lines.enumerate() {
        let trimmed = line.trim();
        if trimmed == "}" || trimmed == "}," {
            return (count == key_count).then_some(indent?);
        }
        let lead_len = line.bytes().take_while(|&b| b == b' ').count();
        if lead_len == 0 || line.as_bytes().get(lead_len) != Some(&b'"') {
            return None;
        }
        if !(trimmed.ends_with('}') || trimmed.ends_with("},")) {
            return None;
        }
        let lead = &line[..lead_len];
        match &indent {
            None => indent = Some(lead.to_owned()),
            Some(expected) if expected != lead => return None,
            Some(_) => {}
        }
    }
    None
}

enum CleanDiffLine {
    KeyEntry(String, Option<serde_json::Value>),
    Meta,
}

fn parse_clean_diff_line(
    line: &str,
    key_indent: &str,
    cand_idx: &HashMap<&str, Vec<usize>>,
) -> Option<CleanDiffLine> {
    let trimmed = line.trim_end();
    let body = trimmed.strip_suffix(',').unwrap_or(trimmed).trim_start();
    if !body.starts_with('"') {
        return None;
    }
    let lead_len = line.bytes().take_while(|&b| b == b' ').count();
    if lead_len == key_indent.len() && line.as_bytes().get(lead_len) == Some(&b'"') {
        if !(body.ends_with('}') && line.starts_with(key_indent)) {
            return None;
        }
        let wrapped = format!("{{{body}}}");
        let parsed: HashMap<String, Row> = serde_json::from_str(&wrapped).ok()?;
        if parsed.len() != 1 {
            return None;
        }
        let (k, row) = parsed.into_iter().next()?;
        if k == "keys" {
            return None;
        }
        return Some(CleanDiffLine::KeyEntry(k, row.default));
    }
    if lead_len < key_indent.len() && line.as_bytes().get(lead_len) == Some(&b'"') {
        let wrapped = format!("{{{body}}}");
        let parsed: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&wrapped).ok()?;
        if parsed.len() != 1 {
            return None;
        }
        let k = parsed.keys().next()?;
        if k == "keys" || cand_idx.contains_key(k.as_str()) {
            return None;
        }
        return Some(CleanDiffLine::Meta);
    }
    None
}

/// Apply one `git diff-tree -p -U0` block (`from -> to`) onto `from_matches` if and only if every changed line
/// preserves the single-line-per-key catalog invariant at `key_indent`. Returns `None` on any structural/multi-line
/// edit so the caller falls back cleanly to `cat-file --batch`.
fn apply_clean_diff_block(
    block: &str,
    key_indent: &str,
    from_matches: &[bool],
    candidates: &[Candidate<'_>],
    cand_idx: &HashMap<&str, Vec<usize>>,
) -> Option<Vec<bool>> {
    let mut saw_hunk = false;
    let mut removed_cands: Vec<usize> = Vec::new();
    let mut added_cands: HashMap<usize, bool> = HashMap::new();
    for line in block.lines() {
        if line.starts_with("Binary files ") || line == "--- /dev/null" || line == "+++ /dev/null" {
            return None;
        }
        if line.starts_with("@@ ") {
            saw_hunk = true;
            continue;
        }
        if !saw_hunk || line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("\\ ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix('-') {
            if let CleanDiffLine::KeyEntry(k, _) = parse_clean_diff_line(rest, key_indent, cand_idx)? {
                if let Some(idxs) = cand_idx.get(k.as_str()) {
                    removed_cands.extend(idxs.iter().copied());
                }
            }
        } else {
            let rest = line.strip_prefix('+')?;
            if let CleanDiffLine::KeyEntry(k, default) = parse_clean_diff_line(rest, key_indent, cand_idx)? {
                if let Some(idxs) = cand_idx.get(k.as_str()) {
                    for &i in idxs {
                        added_cands.insert(i, default.as_ref() == Some(candidates[i].value));
                    }
                }
            }
        }
    }
    if !saw_hunk {
        return None;
    }
    let mut next = from_matches.to_vec();
    for i in removed_cands {
        if !added_cands.contains_key(&i) {
            next[i] = false;
        }
    }
    for (i, matched) in added_cands {
        next[i] = matched;
    }
    Some(next)
}

fn fetch_catalog_blobs(
    read: &Read<'_>,
    blob_oids: &[String],
    candidates: &[Candidate<'_>],
    blob_matches: &mut HashMap<String, Option<Vec<bool>>>,
    blob_indents: &mut HashMap<String, Option<String>>,
) -> Result<(), String> {
    for batch in blob_oids.chunks(read.limits.batch) {
        let mut input = String::new();
        for oid in batch {
            input.push_str(oid);
            input.push('\n');
        }
        let blobs = read.git_input(&["cat-file", "--batch"], Some(input.as_bytes()))?;
        #[cfg(test)]
        Read::note_cat_file_blobs(batch.len(), blobs.len());
        let mut rest = blobs.as_str();
        for oid in batch {
            if Instant::now() >= read.until {
                return Err("switch arrival timeout".into());
            }
            let (header, body) = rest.split_once('\n').ok_or("missing catalog blob")?;
            let len = header
                .split_once(" blob ")
                .and_then(|(_, n)| n.parse::<usize>().ok())
                .ok_or("invalid catalog blob")?;
            let text = body.get(..len).ok_or("short catalog blob")?;
            rest = body[len..]
                .strip_prefix('\n')
                .ok_or("invalid catalog boundary")?;
            match serde_json::from_str::<Catalog>(text) {
                Ok(catalog) => {
                    let indent = detect_single_line_key_indent(text, catalog.keys.len());
                    let matches: Vec<bool> = candidates
                        .iter()
                        .map(|c| catalog.keys.get(c.key).and_then(|r| r.default.as_ref()) == Some(c.value))
                        .collect();
                    blob_matches.insert(oid.clone(), Some(matches));
                    blob_indents.insert(oid.clone(), indent);
                }
                Err(_) => {
                    blob_matches.insert(oid.clone(), None);
                    blob_indents.insert(oid.clone(), None);
                }
            }
        }
    }
    Ok(())
}

fn semantic_origins(
    read: &Read<'_>,
    path: &str,
    candidates: &mut [Candidate<'_>],
    arrived: &HashMap<String, f64>,
) -> Result<(), String> {
    if candidates.is_empty()
        || read.git(&["rev-parse", "--is-shallow-repository"])?.trim() != "false"
    {
        return Ok(());
    }
    let mut args = vec![
        "log",
        "--simplify-merges",
        "--parents",
        "--topo-order",
        "--format=%H %P",
    ];
    let mut selected = candidates
        .iter()
        .map(|c| c.blamed)
        .collect::<std::collections::BTreeSet<_>>();
    args.extend(selected.iter().copied());
    args.extend(["--", path]);
    let graph = read.git(&args)?;
    // Spend the blob budget nearest each blamed row, not just the newest one.
    let parents: HashMap<_, _> = graph
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut queue = std::collections::VecDeque::from_iter(selected.iter().copied());
    while selected.len() < read.limits.revisions {
        let Some(id) = queue.pop_front() else { break };
        if let Some(ids) = parents.get(id) {
            for parent in ids.split_whitespace() {
                if selected.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
    }
    let revisions: Vec<_> = graph
        .lines()
        .rev()
        .filter(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|id| selected.contains(id))
        })
        .take(read.limits.revisions)
        .collect();

    // Resolve each revision's blob OID once (tiny metadata batch) so duplicate blobs are never
    // fetched twice and single-line catalogs can walk a spanning tree of diffs instead of reading
    // every full ~1.8 MiB catalog blob.
    let mut check_input = String::new();
    let mut rev_ids: Vec<&str> = Vec::with_capacity(revisions.len());
    for line in &revisions {
        let id = line
            .split_whitespace()
            .next()
            .ok_or("missing catalog commit")?;
        rev_ids.push(id);
        check_input.push_str(id);
        check_input.push(':');
        check_input.push_str(path);
        check_input.push('\n');
    }
    let checked = read.git_input(
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        Some(check_input.as_bytes()),
    )?;
    let mut commit_blob: HashMap<&str, String> = HashMap::with_capacity(rev_ids.len());
    let mut blob_rep: HashMap<String, &str> = HashMap::new();
    let mut unique_blobs: Vec<String> = Vec::new();
    let mut check_lines = checked.lines();
    for &id in &rev_ids {
        let row = check_lines.next().ok_or("missing catalog blob")?;
        let Some((oid, ty)) = row.split_once(' ') else {
            return Err("invalid catalog blob".into());
        };
        if ty != "blob" || !git::is_oid(oid) {
            return Err("invalid catalog blob".into());
        }
        let oid_s = oid.to_owned();
        if !blob_rep.contains_key(&oid_s) {
            blob_rep.insert(oid_s.clone(), id);
            unique_blobs.push(oid_s.clone());
        }
        commit_blob.insert(id, oid_s);
    }

    // Build candidate undirected edges over unique blobs using parent edges inside `revisions` plus
    // chronological bridges between adjacent unique blobs so disconnected single-line components share
    // one anchor instead of fetching a full 1.8 MiB blob per component.
    let mut candidate_pairs: Vec<(String, String)> = Vec::new();
    let mut seen_pairs: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut push_pair = |a: &str, b: &str| {
        if a == b {
            return;
        }
        let key = if a < b {
            (a.to_owned(), b.to_owned())
        } else {
            (b.to_owned(), a.to_owned())
        };
        if seen_pairs.insert(key.clone()) {
            candidate_pairs.push(key);
        }
    };
    for line in &revisions {
        let mut ids = line.split_whitespace();
        let Some(id) = ids.next() else { continue };
        let Some(bu) = commit_blob.get(id) else { continue };
        for p in ids {
            if let Some(bp) = commit_blob.get(p) {
                push_pair(bu, bp);
            }
        }
    }
    for pair in unique_blobs.windows(2) {
        push_pair(&pair[0], &pair[1]);
    }

    // Filter out whole-file reformat edges (e.g. 1-line compact <-> single-line-per-key) via one
    // lightweight `--numstat` batch before constructing the spanning forest.
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    if !candidate_pairs.is_empty() {
        let mut ns_input = String::new();
        let mut ordered_edges: Vec<(&str, &str, &str)> = Vec::with_capacity(candidate_pairs.len());
        for (a, b) in &candidate_pairs {
            let (Some(&rep_a), Some(&rep_b)) = (blob_rep.get(a), blob_rep.get(b)) else {
                continue;
            };
            ns_input.push_str(rep_b);
            ns_input.push(' ');
            ns_input.push_str(rep_a);
            ns_input.push('\n');
            ordered_edges.push((a.as_str(), b.as_str(), rep_b));
        }
        if let Ok(ns_out) = read.git_input(&["diff-tree", "--stdin", "--numstat", "--", path], Some(ns_input.as_bytes())) {
            let mut next_idx = 0usize;
            let mut cur_idx: Option<usize> = None;
            let mut clean_flags = vec![false; ordered_edges.len()];
            for line in ns_out.lines() {
                if next_idx < ordered_edges.len() && line == ordered_edges[next_idx].2 {
                    cur_idx = Some(next_idx);
                    next_idx += 1;
                    continue;
                }
                if let Some(idx) = cur_idx {
                    let mut parts = line.split('\t');
                    if let (Some(add_s), Some(del_s), Some(_)) = (parts.next(), parts.next(), parts.next()) {
                        if let (Ok(add), Ok(del)) = (add_s.parse::<usize>(), del_s.parse::<usize>()) {
                            if add.saturating_add(del) <= DIFF_TREE_MAX_EDGE_LINES {
                                clean_flags[idx] = true;
                            }
                        }
                    }
                    cur_idx = None;
                }
            }
            for ((a, b, _), ok) in ordered_edges.into_iter().zip(clean_flags) {
                if ok {
                    adj.entry(a.to_owned()).or_default().push(b.to_owned());
                    adj.entry(b.to_owned()).or_default().push(a.to_owned());
                }
            }
        }
    }

    let mut anchors: Vec<String> = Vec::new();
    let mut tree_edges: Vec<(String, String, String)> = Vec::new();
    let mut seen_blobs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for oid in unique_blobs.iter().rev() {
        if !seen_blobs.insert(oid.clone()) {
            continue;
        }
        anchors.push(oid.clone());
        let mut bfs = std::collections::VecDeque::from([oid.clone()]);
        while let Some(cur) = bfs.pop_front() {
            if let Some(nbrs) = adj.get(&cur) {
                for nxt in nbrs {
                    if seen_blobs.insert(nxt.clone()) {
                        tree_edges.push((oid.clone(), cur.clone(), nxt.clone()));
                        bfs.push_back(nxt.clone());
                    }
                }
            }
        }
    }

    let mut blob_matches: HashMap<String, Option<Vec<bool>>> = HashMap::with_capacity(unique_blobs.len());
    let mut blob_indents: HashMap<String, Option<String>> = HashMap::with_capacity(unique_blobs.len());
    fetch_catalog_blobs(read, &anchors, candidates, &mut blob_matches, &mut blob_indents)?;

    let mut cand_idx: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, c) in candidates.iter().enumerate() {
        cand_idx.entry(c.key).or_default().push(i);
    }

    // Track interior nodes that have children in `tree_edges`: if an edge to an interior node fails
    // (oversized or non-clean diff), re-anchoring that one node preserves diff propagation for its
    // entire subtree instead of falling back to `cat-file --batch` for every descendant.
    let mut has_children: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, from, _) in &tree_edges {
        has_children.insert(from.clone());
    }

    // Propagate single-line key diffs along spanning-tree edges whose component anchor has a verified
    // single-line indent, in small bisecting batches; an oversized or dirty edge never aborts its
    // siblings or later batches.
    let diffable: Vec<(String, String)> = tree_edges
        .into_iter()
        .filter_map(|(anchor, from, to)| {
            let anchor_single = blob_indents.get(&anchor).and_then(Option::as_ref).is_some();
            (anchor_single && blob_rep.contains_key(&from) && blob_rep.contains_key(&to))
                .then_some((from, to))
        })
        .collect();

    if !diffable.is_empty() {
        let mut pending: std::collections::VecDeque<&[(String, String)]> =
            diffable.chunks(DIFF_TREE_EDGE_BATCH).collect();
        while let Some(batch) = pending.pop_front() {
            if Instant::now() >= read.until {
                return Err("switch arrival timeout".into());
            }
            let mut input = String::new();
            let mut active: Vec<(&str, &str, &str)> = Vec::with_capacity(batch.len());
            for (from, to) in batch {
                let Some(&rep_from) = blob_rep.get(from) else { continue };
                let Some(&rep_to) = blob_rep.get(to) else { continue };
                if matches!(blob_matches.get(from), Some(None))
                    || matches!(blob_indents.get(from), Some(None))
                {
                    continue;
                }
                input.push_str(rep_to);
                input.push(' ');
                input.push_str(rep_from);
                input.push('\n');
                active.push((from.as_str(), to.as_str(), rep_to));
            }
            if active.is_empty() {
                continue;
            }
            let diff_out = read
                .git_input(&["diff-tree", "--stdin", "-p", "-U0", "--", path], Some(input.as_bytes()))
                .ok()
                .filter(|out| out.len() <= DIFF_TREE_MAX_BATCH_BYTES);
            let Some(out) = diff_out else {
                if batch.len() > 1 {
                    let mid = batch.len() / 2;
                    pending.push_front(&batch[mid..]);
                    pending.push_front(&batch[..mid]);
                } else if let Some((_, to)) = batch.first() {
                    if has_children.contains(to) && !blob_matches.contains_key(to) {
                        fetch_catalog_blobs(read, std::slice::from_ref(to), candidates, &mut blob_matches, &mut blob_indents)?;
                    }
                }
                continue;
            };
            // Split diff-tree output into per-edge blocks sequentially in input order.
            let mut blocks: HashMap<&str, String> = HashMap::with_capacity(active.len());
            let mut next_idx = 0usize;
            let mut cur_rep: Option<&str> = None;
            let mut cur_buf = String::new();
            for line in out.lines() {
                if next_idx < active.len() && line == active[next_idx].2 {
                    if let Some(prev) = cur_rep.replace(active[next_idx].2) {
                        blocks.insert(prev, std::mem::take(&mut cur_buf));
                    }
                    next_idx += 1;
                } else if cur_rep.is_some() {
                    cur_buf.push_str(line);
                    cur_buf.push('\n');
                }
            }
            if let Some(prev) = cur_rep {
                blocks.insert(prev, cur_buf);
            }
            // Apply in BFS order so parent (`from`) is resolved before child (`to`).
            let mut reanchor: Vec<String> = Vec::new();
            for (from, to) in batch {
                let Some(&rep_to) = blob_rep.get(to) else { continue };
                let resolved = (|| {
                    let block = blocks.get(rep_to)?;
                    let from_matches = blob_matches.get(from)?.as_ref()?;
                    let indent = blob_indents.get(from)?.as_ref()?;
                    let next_matches = apply_clean_diff_block(block, indent, from_matches, candidates, &cand_idx)?;
                    Some((next_matches, indent.clone()))
                })();
                if let Some((next_matches, indent_clone)) = resolved {
                    blob_matches.insert(to.clone(), Some(next_matches));
                    blob_indents.insert(to.clone(), Some(indent_clone));
                } else if has_children.contains(to) && !blob_matches.contains_key(to) {
                    reanchor.push(to.clone());
                }
            }
            if !reanchor.is_empty() {
                fetch_catalog_blobs(read, &reanchor, candidates, &mut blob_matches, &mut blob_indents)?;
            }
        }
    }

    let missing_blobs: Vec<String> = unique_blobs
        .into_iter()
        .filter(|oid| !blob_matches.contains_key(oid))
        .collect();
    if !missing_blobs.is_empty() {
        fetch_catalog_blobs(read, &missing_blobs, candidates, &mut blob_matches, &mut blob_indents)?;
    }

    // For each requested value: different, or matching with a known/unknown origin.
    // A cut parent or two independent introductions cannot name a safe recipient.
    let mut history = HashMap::<&str, Vec<State<'_>>>::new();
    for line in &revisions {
        let mut ids = line.split_whitespace();
        let id = ids.next().ok_or("missing catalog commit")?;
        let Some(Some(matches)) = commit_blob.get(id).and_then(|oid| blob_matches.get(oid)) else {
            continue;
        };
        let mut states = Vec::with_capacity(candidates.len());
        for (i, &matched) in matches.iter().enumerate() {
            if !matched {
                states.push(State::Different);
                continue;
            }
            let mut inherited = ids.clone().filter_map(|p| match history.get(p).map(|s| s[i]) {
                Some(State::Different) => None,
                Some(State::Matching(origin)) => Some(origin),
                None => Some(None),
            });
            let origin = match inherited.next() {
                None => Some(id),
                Some(first) if inherited.all(|other| other == first) => first,
                _ => None,
            };
            states.push(State::Matching(origin));
        }
        history.insert(id, states);
    }
    for (i, candidate) in candidates.iter_mut().enumerate() {
        if let Some(State::Matching(Some(origin))) = history.get(candidate.blamed).map(|s| s[i]) {
            *candidate.date = arrived.get(origin).map(|&at| Origin {
                at,
                commit: origin.into(),
                seat: None,
            });
        }
    }
    Ok(())
}

fn date_catalog(
    read: &Read<'_>,
    path: &str,
    blame: &str,
    product: &str,
    arrived: &HashMap<String, f64>,
    out: &mut Landed,
) -> Result<(), String> {
    let mut text = String::new();
    let mut lines = Vec::new();
    let mut sha = None;
    for line in blame.lines() {
        if let Some(content) = line.strip_prefix('\t') {
            lines.push((text.len(), sha.take().ok_or("missing blame header")?));
            text.push_str(content);
            text.push('\n');
        } else if let Some((id, _)) = line.split_once(' ').filter(|(id, _)| git::is_oid(id)) {
            sha = Some(id);
        }
    }
    let keys = entries(&text).ok_or_else(|| format!("invalid {product} catalog"))?;
    let release: Catalog = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut candidates = Vec::new();
    for ((p, key), date) in out {
        if p != product {
            continue;
        }
        let Some(offset) = keys
            .get(key)
            .and_then(|&i| fields(&text, i)?.remove("default"))
        else {
            continue;
        };
        let n = lines.partition_point(|(start, _)| *start <= offset);
        let id = lines[n - 1].1;
        if arrived.contains_key(id) {
            if let Some(value) = release.keys.get(key).and_then(|row| row.default.as_ref()) {
                candidates.push(Candidate {
                    key,
                    blamed: id,
                    value,
                    date,
                });
            }
        }
    }
    semantic_origins(read, path, &mut candidates, arrived)
}

/// Date each (product, key) at a full release OID, or the worktree when absent.
/// Missing, dirty or unreachable defaults stay None. One deadline covers all Git reads.
pub fn landings(
    keys: &[(String, String)],
    repo: &Path,
    commit: Option<&str>,
    timeout: Duration,
    trunk_ref: &str,
    limits: CatalogLimits,
) -> (Landed, Option<String>) {
    let mut out: Landed = keys.iter().cloned().map(|k| (k, None)).collect();
    if keys.is_empty() {
        return (out, None);
    }
    if commit.is_some_and(|id| !git::is_oid(id)) {
        return (out, Some("expected a full release OID".into()));
    }
    let Some(until) = Instant::now().checked_add(timeout) else {
        return (out, Some("invalid timeout".into()));
    };
    if limits.revisions == 0 || limits.batch == 0 {
        return (out, Some("invalid catalog limits".into()));
    }
    let read = Read {
        repo,
        until,
        limits,
    };
    let arrived = match read.arrivals(trunk_ref) {
        Ok(dates) => dates,
        Err(e) => return (out, Some(e)),
    };
    if commit.is_some_and(|id| !arrived.contains_key(id)) {
        return (out, Some("release not observed on trunk".into()));
    }
    let mut errors = Vec::new();
    for (product, path) in [("fleet", FLEET), ("fab", FAB)] {
        if !keys.iter().any(|(p, _)| p == product) {
            continue;
        }
        let mut args = vec!["blame", "--porcelain"];
        args.extend(commit);
        args.extend(["--", path]);
        if let Err(e) = read
            .git(&args)
            .and_then(|s| date_catalog(&read, path, &s, product, &arrived, &mut out))
        {
            errors.push(format!("{path}: {e}"));
        }
    }
    // A registered branch names its own source in the installed release. Use
    // the same trunk walk and trailer batch as the catalog, never HEAD.
    for ((product, key), origin) in &mut out {
        if product != "branch" {
            continue;
        }
        let Some(release) = commit else { continue };
        let (path, range) = match key.as_str() {
            "planner.promise" => (
                "rust/crates/fleetd-planner/src/modes.rs",
                "/events.extend(seen.notes.iter()/,+1",
            ),
            _ => continue,
        };
        if let Ok(text) = read.git(&["blame", "--porcelain", "-L", range, release, "--", path]) {
            if let Some(id) = text.split_whitespace().next() {
                *origin = arrived.get(id).map(|&at| Origin {
                    at,
                    commit: id.into(),
                    seat: None,
                });
            }
        }
    }
    // Only the default-carrying commits, in one command. An absent or ambiguous
    // trailer is not permission to page the merger, the lead or a git username.
    let ids = out
        .values()
        .flatten()
        .map(|o| o.commit.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if !ids.is_empty() {
        let mut args = vec![
            "log",
            "--no-walk",
            "-z",
            "--format=%H%x09%(trailers:key=Fleet-Seat,valueonly,separator=,)",
        ];
        args.extend(ids);
        args.push("--");
        match read.git(&args) {
            Err(e) => errors.push(format!("switch authors: {e}")),
            Ok(log) => {
                let seats: HashMap<_, _> = log
                    .split('\0')
                    .filter_map(|row| row.split_once('\t'))
                    .filter(|(_, seat)| {
                        !seat.is_empty()
                            && seat
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    })
                    .collect();
                for origin in out.values_mut().flatten() {
                    origin.seat = seats.get(origin.commit.as_str()).map(|s| (*s).to_owned());
                }
            }
        }
    }
    (out, (!errors.is_empty()).then(|| errors.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const MAIN: &str = "refs/remotes/origin/main";
    const BOUND: Duration = Duration::from_secs(30);
    const LIMITS: CatalogLimits = CatalogLimits {
        revisions: 192,
        batch: 12,
    };
    const BASE: &str = "2026-12-02T20:00:00Z";
    const WRITTEN: &str = "2026-12-02T22:09:44Z";
    const ARRIVED: &str = "2026-12-04T07:04:58Z";

    #[test]
    fn both_shipped_catalogs_resolve_default_values() {
        use fleetd_store::settings::catalog::{SHIPPED_FAB_JSON, SHIPPED_FLEET_JSON};
        for text in [SHIPPED_FAB_JSON, SHIPPED_FLEET_JSON] {
            let doc: serde_json::Value = serde_json::from_str(text).unwrap();
            let keys = entries(text).unwrap();
            assert!(!keys.is_empty());
            assert_eq!(keys.len(), doc["keys"].as_object().unwrap().len());
            for (key, start) in keys {
                let row = fields(text, start).unwrap();
                let found = row.get("default").map(|&i| {
                    serde_json::Deserializer::from_str(&text[i..])
                        .into_iter::<serde_json::Value>()
                        .next()
                        .unwrap()
                        .unwrap()
                });
                assert_eq!(found.as_ref(), doc["keys"][&key].get("default"), "{key}");
            }
        }
    }

    #[test]
    fn the_age_starts_when_the_switch_reached_main() {
        let dir = fleetd_judge::runner::create_temp_dir(&std::env::temp_dir(), "switch-age").unwrap();
        let repo = &dir.0;
        let at = |date: &str, args: &[&str]| {
            let got = git::run(
                repo,
                args,
                BOUND,
                &[
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_AUTHOR_DATE", date),
                    ("GIT_COMMITTER_DATE", date),
                    ("GIT_AUTHOR_NAME", "t"),
                    ("GIT_COMMITTER_NAME", "t"),
                    ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
                    ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
                ],
            );
            assert!(got.ok(), "{args:?}: {}", got.err);
            got.out.trim().to_owned()
        };
        at(BASE, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(repo.join(FAB).parent().unwrap()).unwrap();
        let original = r#"{"keys":{
            "land.custody.emit_main_debt": {
                "doc":"default",
                "default": true
            },
            "absent": {},
            "old": {"default":false}
        }}"#;
        fs::write(repo.join(FAB), original).unwrap();
        fs::write(repo.join(FLEET), r#"{"keys":{"old":{"default":false}}}"#).unwrap();
        at(BASE, &["add", "."]);
        at(BASE, &["commit", "-qm", "base"]);
        at(BASE, &["update-ref", MAIN, "HEAD"]);
        at(WRITTEN, &["checkout", "-qb", "lane"]);
        fs::write(repo.join(FAB), original.replace("true", "false")).unwrap();
        at(
            WRITTEN,
            &["commit", "-qam", "switch\n\nFleet-Seat: test-author"],
        );
        let release = at(WRITTEN, &["rev-parse", "HEAD"]);
        let keys = [
            ("fab", "land.custody.emit_main_debt"),
            ("fab", "absent"),
            ("fab", "old"),
            ("fleet", "old"),
        ]
        .map(|(p, k)| (p.to_string(), k.to_string()));
        let read = || landings(&keys, repo, Some(&release), BOUND, MAIN, LIMITS);
        assert_eq!(read().0[&keys[0]], None, "unmerged lane");
        at(ARRIVED, &["checkout", "-q", "main"]);
        at(ARRIVED, &["merge", "-q", "--no-ff", "-m", "land", "lane"]);
        at(ARRIVED, &["update-ref", MAIN, "HEAD"]);
        fs::write(repo.join(FAB), original).unwrap();
        let (dates, why) = read();
        assert_eq!(why, None);
        assert_eq!(
            dates[&keys[0]],
            Some(Origin {
                at: 1796367898.0,
                commit: release.clone(),
                seat: Some("test-author".into())
            }),
            "merge arrival, not lane authorship; lane seat, not merger"
        );
        assert_eq!(dates[&keys[1]], None, "never borrow the next row's default");
        for key in &keys[2..] {
            let origin = dates[key].as_ref().unwrap();
            assert_eq!(origin.at, 1796241600.0);
            assert_eq!(origin.seat, None, "no seat trailer");
        }
        assert_eq!(
            landings(&keys, repo, None, BOUND, MAIN, LIMITS).0[&keys[0]],
            None,
            "dirty line"
        );
        // A seat editing prose on a compact row did not ship its default.
        let documented = original.replace("true", "false").replace(
            r#""old": {"default":false}"#,
            r#""old": {"default":false,"doc":"clarified"}"#,
        );
        fs::write(repo.join(FAB), documented).unwrap();
        at(ARRIVED, &["commit", "-qam", "docs\n\nFleet-Seat: editor"]);
        at(ARRIVED, &["update-ref", MAIN, "HEAD"]);
        let docs = at(ARRIVED, &["rev-parse", "HEAD"]);
        let (after, why) = landings(&keys, repo, Some(&docs), BOUND, MAIN, LIMITS);
        assert_eq!(why, None);
        assert_eq!(
            after, dates,
            "documentation must not reset age or page its editor"
        );
        let limited = |revisions| {
            landings(
                &keys[..1],
                repo,
                Some(&release),
                BOUND,
                MAIN,
                CatalogLimits {
                    revisions,
                    batch: 1,
                },
            )
        };
        let (cut, why) = limited(1);
        assert_eq!(why, None);
        assert_eq!(cut[&keys[0]], None, "cut parent cannot prove a change");
        assert_eq!(
            limited(2).0[&keys[0]],
            dates[&keys[0]],
            "carry history across batches"
        );
        at(ARRIVED, &["update-ref", "-d", MAIN]);
        let (dates, why) = read();
        assert!(dates.values().all(Option::is_none));
        assert!(why.unwrap().contains("no reflog"));
    }

    #[test]
    fn single_line_catalog_history_uses_diff_tree_instead_of_reading_every_full_blob() {
        let dir = fleetd_judge::runner::create_temp_dir(&std::env::temp_dir(), "switch-diff-tree").unwrap();
        let repo = &dir.0;
        let at = |date: &str, args: &[&str]| {
            let got = git::run(
                repo,
                args,
                BOUND,
                &[
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_AUTHOR_DATE", date),
                    ("GIT_COMMITTER_DATE", date),
                    ("GIT_AUTHOR_NAME", "t"),
                    ("GIT_COMMITTER_NAME", "t"),
                    ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
                    ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
                ],
            );
            assert!(got.ok(), "{args:?}: {}", got.err);
            got.out.trim().to_owned()
        };
        at(BASE, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(repo.join(FLEET).parent().unwrap()).unwrap();

        // Build a realistic ~140 KiB single-line-per-key catalog (matching shipped_fleet.json layout).
        let pad = "p".repeat(512);
        let render = |target_default: bool, target_doc: &str, extra_val: usize| -> String {
            let entry = |k: &str, v: serde_json::Value, comma: bool| -> String {
                let k_json = serde_json::to_string(k).unwrap();
                let v_json = serde_json::to_string(&v).unwrap();
                let tail = if comma { "," } else { "" };
                format!("    {k_json}: {v_json}{tail}")
            };
            let mut lines = Vec::with_capacity(260);
            lines.push(String::from("{"));
            lines.push(format!("  \"schema\": {},", serde_json::json!(1)));
            lines.push(format!("  \"retired\": {},", serde_json::json!({"old.key": "gone"})));
            lines.push(String::from("  \"keys\": {"));
            for i in 0..240 {
                lines.push(entry(
                    &format!("pad.key_{i:03}"),
                    serde_json::json!({"type": "text", "default": pad, "doc": format!("pad {i}")}),
                    true,
                ));
            }
            lines.push(entry(
                "target.switch",
                serde_json::json!({"type": "bool", "default": target_default, "doc": target_doc}),
                true,
            ));
            lines.push(entry(
                "unrelated.churn",
                serde_json::json!({"type": "int", "default": extra_val, "doc": "churn"}),
                false,
            ));
            lines.push(String::from("  }"));
            lines.push(String::from("}"));
            lines.join("\n") + "\n"
        };

        fs::write(repo.join(FLEET), render(true, "initial", 0)).unwrap();
        at(BASE, &["add", "."]);
        at(BASE, &["commit", "-qm", "c0"]);

        // Commits 1..5: unrelated churn before the switch flipped.
        for i in 1..=5 {
            fs::write(repo.join(FLEET), render(true, "initial", i)).unwrap();
            at(BASE, &["commit", "-qam", &format!("churn-{i}")]);
        }
        // Commit 6: actual default flip true -> false (this is the true semantic origin!).
        fs::write(repo.join(FLEET), render(false, "flipped", 5)).unwrap();
        at(WRITTEN, &["commit", "-qam", "flip\n\nFleet-Seat: flip-author"]);
        let flip_sha = at(WRITTEN, &["rev-parse", "HEAD"]);

        // Commits 7..14: doc edit on target.switch + unrelated churn.
        for i in 6..=13 {
            let doc = if i == 10 { "doc-tweaked" } else { "flipped" };
            fs::write(repo.join(FLEET), render(false, doc, i)).unwrap();
            at(ARRIVED, &["commit", "-qam", &format!("after-{i}\n\nFleet-Seat: later-seat")]);
        }
        let release = at(ARRIVED, &["rev-parse", "HEAD"]);
        at(ARRIVED, &["update-ref", MAIN, &release]);

        let keys = vec![("fleet".to_string(), "target.switch".to_string())];
        TEST_CAT_FILE_BLOBS.with(|c| c.set(0));
        TEST_CAT_FILE_BYTES.with(|c| c.set(0));
        let (dates, why) = landings(&keys, repo, Some(&release), BOUND, MAIN, LIMITS);
        let blobs = TEST_CAT_FILE_BLOBS.with(std::cell::Cell::get);
        let bytes = TEST_CAT_FILE_BYTES.with(std::cell::Cell::get);

        assert_eq!(why, None);
        assert_eq!(
            dates[&keys[0]],
            Some(Origin {
                at: 1796367898.0,
                commit: flip_sha,
                seat: Some("flip-author".into()),
            }),
            "semantic origin must still point to the commit that flipped default, not the doc edit"
        );
        assert!(
            blobs <= 2,
            "single-line catalog history must use diff-tree over spanning tree, fetching <= 2 anchor blobs instead of every commit (got {blobs} blobs, {bytes} bytes)"
        );
        assert!(
            bytes < 350_000,
            "cat-file blob bytes must stay under 350 KB instead of reading ~2 MB across 15 commits (got {bytes} bytes across {blobs} blobs)"
        );
    }

    #[test]
    fn oversized_or_reformat_diff_edge_does_not_abandon_clean_single_line_history() {
        let dir = fleetd_judge::runner::create_temp_dir(&std::env::temp_dir(), "switch-oversized-edge").unwrap();
        let repo = &dir.0;
        let at = |date: &str, args: &[&str]| {
            let got = git::run(
                repo,
                args,
                BOUND,
                &[
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_AUTHOR_DATE", date),
                    ("GIT_COMMITTER_DATE", date),
                    ("GIT_AUTHOR_NAME", "t"),
                    ("GIT_COMMITTER_NAME", "t"),
                    ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
                    ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
                ],
            );
            assert!(got.ok(), "{args:?}: {}", got.err);
            got.out.trim().to_owned()
        };
        at(BASE, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(repo.join(FLEET).parent().unwrap()).unwrap();

        let pad = "p".repeat(512);
        let render = |target_default: bool, target_doc: &str, extra_val: usize, retired_val: &str, compact: bool| -> String {
            let entry = |k: &str, v: serde_json::Value, comma: bool| -> String {
                let k_json = serde_json::to_string(k).unwrap();
                let v_json = serde_json::to_string(&v).unwrap();
                let tail = if comma { "," } else { "" };
                format!("    {k_json}: {v_json}{tail}")
            };
            let mut lines = Vec::with_capacity(260);
            lines.push(String::from("{"));
            lines.push(format!("  \"schema\": {},", serde_json::json!(1)));
            lines.push(format!("  \"retired\": {},", serde_json::json!({"old.key": retired_val})));
            lines.push(String::from("  \"keys\": {"));
            for i in 0..240 {
                lines.push(entry(
                    &format!("pad.key_{i:03}"),
                    serde_json::json!({"type": "text", "default": pad, "doc": format!("pad {i}")}),
                    true,
                ));
            }
            lines.push(entry(
                "target.switch",
                serde_json::json!({"type": "bool", "default": target_default, "doc": target_doc}),
                true,
            ));
            lines.push(entry(
                "unrelated.churn",
                serde_json::json!({"type": "int", "default": extra_val, "doc": "churn"}),
                false,
            ));
            lines.push(String::from("  }"));
            lines.push(String::from("}"));
            let pretty = lines.join("\n") + "\n";
            if compact {
                let parsed: serde_json::Value = serde_json::from_str(&pretty).unwrap();
                serde_json::to_string(&parsed).unwrap() + "\n"
            } else {
                pretty
            }
        };

        // Commit 0..3: single-line-per-key history before the switch flipped.
        fs::write(repo.join(FLEET), render(true, "initial", 0, "gone", false)).unwrap();
        at(BASE, &["add", "."]);
        at(BASE, &["commit", "-qm", "c0"]);
        for i in 1..=3 {
            fs::write(repo.join(FLEET), render(true, "initial", i, "gone", false)).unwrap();
            at(BASE, &["commit", "-qam", &format!("pre-{i}")]);
        }
        // Commit 4: semantic origin where target.switch flips true -> false.
        fs::write(repo.join(FLEET), render(false, "flipped", 4, "gone", false)).unwrap();
        at(WRITTEN, &["commit", "-qam", "flip\n\nFleet-Seat: flip-author"]);
        let flip_sha = at(WRITTEN, &["rev-parse", "HEAD"]);

        // Commits 5..7: single-line churn.
        for i in 5..=7 {
            fs::write(repo.join(FLEET), render(false, "flipped", i, "gone", false)).unwrap();
            at(ARRIVED, &["commit", "-qam", &format!("mid-{i}")]);
        }
        // Commit 8: 1-line compact reformat (simulates older minified catalog blob in history).
        fs::write(repo.join(FLEET), render(false, "flipped", 8, "gone", true)).unwrap();
        at(ARRIVED, &["commit", "-qam", "compact-reformat"]);

        // Commit 9: back to single-line-per-key.
        fs::write(repo.join(FLEET), render(false, "flipped", 9, "gone", false)).unwrap();
        at(ARRIVED, &["commit", "-qam", "single-line-again"]);

        // Commits 10..15: single-line edits including a doc edit on target.switch at commit 13.
        for i in 10..=15 {
            let doc = if i == 13 { "doc-tweaked" } else { "flipped" };
            fs::write(repo.join(FLEET), render(false, doc, i, "gone", false)).unwrap();
            at(ARRIVED, &["commit", "-qam", &format!("after-{i}\n\nFleet-Seat: later-seat")]);
        }
        let release = at(ARRIVED, &["rev-parse", "HEAD"]);
        at(ARRIVED, &["update-ref", MAIN, &release]);

        let keys = vec![("fleet".to_string(), "target.switch".to_string())];
        TEST_CAT_FILE_BLOBS.with(|c| c.set(0));
        TEST_CAT_FILE_BYTES.with(|c| c.set(0));
        let (dates, why) = landings(&keys, repo, Some(&release), BOUND, MAIN, LIMITS);
        let blobs = TEST_CAT_FILE_BLOBS.with(std::cell::Cell::get);
        let bytes = TEST_CAT_FILE_BYTES.with(std::cell::Cell::get);

        assert_eq!(why, None);
        assert_eq!(
            dates[&keys[0]],
            Some(Origin {
                at: 1796367898.0,
                commit: flip_sha,
                seat: Some("flip-author".into()),
            }),
            "semantic origin must cross a reformat boundary accurately"
        );
        // Across 16 commits (15 single-line + 1 compact reformat), only the newest anchor, the compact blob,
        // and at most one re-anchor past the compact boundary (<= 3 blobs) should ever be fetched via cat-file.
        assert!(
            blobs <= 3,
            "a single reformat boundary must not abandon all older single-line commits to cat-file (got {blobs} blobs, {bytes} bytes)"
        );
    }
}
