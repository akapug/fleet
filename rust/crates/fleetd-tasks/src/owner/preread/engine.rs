//! The configured pre-read calculation behind [`crate::PrereadCompute`] — gen3 `fleetd/preread.py`'s `run`:
//! the diff is cut into per-file chunks, every reader drafts against the checklist under its seeds, a
//! DIFFERENT model judges each file's drafts and then merges them, and a citation check keeps only findings
//! whose quoted line is really in the diff. Endpoints, models, timeouts, the checklist path and the judge's
//! key file all come from the `preread.json` config the verb already loaded — nothing here names one.
//!
//! `preread-deadline-and-grounding` tightens two gen3 rules: each POST has one elapsed timeout, not a
//! fresh timeout per read, and quoted evidence must meet the character floor after trimming padding.
//!
//! A reader or judge failure NEVER aborts the run (gen3's rule): it is recorded against the file it happened
//! on — `not_read` when no reader answered, `not_judged` when the drafts exist and the judge leg failed —
//! and the remaining files are still read and judged. An `Err` here is gen3's `(None, why)`: the whole run's
//! UNKNOWN (no merge base, an empty diff, an unreadable checklist).

use crate::clock;
use crate::git::Git;
use crate::owner::py;
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::http;
use fleetd_infra::json::truthy;
use fleetd_infra::regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// gen3 `preread.CAP_BYTES`: the per-file diff bound; a bigger file is sent split by hunks, and only a
/// single over-cap hunk is cut — declared, never silent.
const CAP_BYTES: usize = 40000;
/// gen3 `preread.TRUNK`: the ref a row's tip is diffed against, via its merge base (config `trunk` wins).
const TRUNK: &str = "origin/main";
const READER_MAX_TOKENS: i64 = 3000;
/// gen3 `preread.JUDGE_MAX_TOKENS`: the judge's budget covers its thinking — a 4000-token budget returned an
/// EMPTY answer on every file whose drafts ran long.
const JUDGE_MAX_TOKENS: i64 = 12000;
const READER_TIMEOUT: u64 = 1800;
const JUDGE_TIMEOUT: u64 = 900;
/// gen3 `preread.QUOTE_FLOOR`: a backticked quote shorter than this matches somewhere in almost any diff.
const QUOTE_FLOOR: usize = 8;
/// The shipped checklist (gen3 `docs/fab/preread-checklist.md`, carried verbatim): DATA, not code — the
/// config's `checklist` path overrides it without a release.
const CHECKLIST_DEFAULT: &str = include_str!("checklist.md");

const SYSTEM: &str = "You are a senior code reviewer. You are given a unified diff from a \
Python/JS repository. Report CONCRETE DEFECTS ONLY: each finding names the file, the line or function, \
what is wrong, and why it is wrong (a wrong value, a crash, a leaked secret, a broken invariant the code \
itself states). Do not report style, naming, or speculation. If you find nothing concrete, answer exactly \
NONE FOUND. Number the findings. Be brief.";

const JUDGE_ASK: &str = "Below are independent draft reviews of ONE FILE of a code change, one per reader \
and seed, written by a weaker model. You are the stronger judge. Produce ONE numbered list of the findings \
that are CONCRETE DEFECTS on a specific quoted line: drop duplicates; drop anything the draft itself \
hedges; drop any finding where the draft's own quote of the surrounding comment or docstring explains the \
behaviour (a fail-open except, a diagnostic that prints the reason, a documented mask). For each survivor \
give the file, the exact quoted line inside backticks, how many drafts raised it, and your own confidence \
0-100. Then write a paragraph beginning 'Dropped:' naming what you refused and why. Answer NONE FOUND if \
nothing survives.\n\n";

const MERGE_ASK: &str = "Below are your own per-file judgements of one code change. Merge them into ONE \
numbered list in the same shape — file, the exact quoted line inside backticks, drafts-raised count, \
confidence 0-100 — dropping nothing that is already judged and adding nothing new. Keep a final paragraph \
beginning 'Dropped:' that carries every reason from the per-file judgements. Answer NONE FOUND if every \
judgement was empty.\n\n";

/// gen3 `checklist_text`: the checklist body (everything below the first `\n---\n`), or the config's path read
/// the same way. REFUSING beats running without it: an unscaffolded council is the measured-to-recover-
/// nothing variant.
fn checklist_text(cfg: &Value) -> Result<String, String> {
    let (text, _path) = match cfg["checklist"].as_str().filter(|p| !p.is_empty()) {
        Some(path) => {
            let bytes = read_no_follow(Path::new(path), 1 << 20, false)
                .map_err(|e| format!("the pre-read checklist at {path} did not read: {e}"))?
                .0;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("the pre-read checklist at {path} is not UTF-8"))?;
            (text, path)
        }
        None => (CHECKLIST_DEFAULT.to_owned(), "<shipped preread-checklist.md>"),
    };
    // gen3 `text.partition("\n---\n")`: the body after the first separator, else the whole text.
    Ok(match text.split_once("\n---\n") {
        Some((_, body)) => body.trim().to_owned(),
        None => text.trim().to_owned(),
    })
}

/// gen3 `judge_key`: the judge's bearer token from the file the config names — ONE narrow read and ONE
/// consumer (the judge request's Authorization header). A `api-key:` line whose head is only dashes or
/// blank carries it; the value must look like a key (`^[A-Za-z0-9_-]{16,}$`).
fn judge_key(path: &str) -> Option<String> {
    static KEYLIKE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let keylike = KEYLIKE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{16,}$").expect("a fixed pattern"));
    let bytes = read_no_follow(Path::new(path), 1 << 16, false).ok()?.0;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        let Some((head, tail)) = line.split_once("api-key:") else { continue };
        if !head.trim().trim_start_matches('-').trim().is_empty() {
            continue; // not a key line: a comment, a nested key
        }
        let value = tail.trim().trim_matches('"').trim_matches('\'');
        if !value.is_empty() && keylike.is_match(value) {
            return Some(value.to_owned());
        }
    }
    None
}

// ---------------------------------------------------------------- the diff

/// gen3 `chunks`: one chunk per `diff --git` header, in the diff's own order (each keeps its header line).
fn chunks(diff: &str) -> Vec<String> {
    // gen3 `_HEADER.split` keeps the text before the first `diff --git` as its own piece; it is filtered
    // by `c.strip()` below exactly as gen3 filters it — an empty preamble never becomes a chunk.
    let mut out: Vec<String> = vec![String::new()];
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            out.push(String::new());
        }
        if let Some(last) = out.last_mut() {
            last.push_str(line);
        }
    }
    out.into_iter().filter(|c| !c.trim().is_empty()).collect()
}

/// gen3 `chunk_path`: the `b/` side of the chunk's `diff --git a/x b/y` header, or "?" — the gen3 regex
/// requires BOTH the `a/` and `b/` prefixes, so a header missing either reads as no path at all.
fn chunk_path(chunk: &str) -> String {
    let first = chunk.lines().next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    // "diff --git a/<a> b/<b>"
    if parts.next() == Some("diff") && parts.next() == Some("--git") {
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            if a.starts_with("a/") && b.starts_with("b/") {
                return b[2..].to_owned();
            }
        }
    }
    "?".to_owned()
}

/// gen3 `is_test_path`: tests sort last — the budget's order reads the code the change makes first.
fn is_test_path(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("tests/") || base.starts_with("test_") || base.ends_with("_test.py")
}

/// gen3 `_hunk_parts`: split one file's chunk into parts of whole hunks under the cap; every part carries
/// the file header. A single hunk past the cap is split by LINES — the new-file shape is the file the
/// change is about, and a cut at the cap would throw away exactly the hunks a reader most needed.
fn hunk_parts(chunk: &str, cap_bytes: usize) -> Vec<String> {
    // `_HUNK.split`: pieces at each line starting "@@ ", the header is pieces[0].
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    for line in chunk.split_inclusive('\n') {
        if line.starts_with("@@ ") && !cur.is_empty() {
            pieces.push(std::mem::take(&mut cur));
        }
        cur.push_str(line);
    }
    if !cur.is_empty() {
        pieces.push(cur);
    }
    if pieces.len() < 2 {
        return vec![chunk.to_owned()];
    }
    let header = pieces.remove(0);
    let hb = header.len();
    // Expand any hunk whose own size breaks the cap into line pieces (each still under the cap when the
    // lines allow it), measured against header + piece.
    let mut expanded: Vec<String> = Vec::new();
    for h in &pieces {
        if hb + h.len() <= cap_bytes {
            expanded.push((*h).to_owned());
            continue;
        }
        let mut piece = String::new();
        let mut size = hb;
        for line in h.split_inclusive('\n') {
            let n = line.len();
            if !piece.is_empty() && size + n > cap_bytes {
                expanded.push(std::mem::take(&mut piece));
                size = hb;
            }
            piece.push_str(line);
            size += n;
        }
        if !piece.is_empty() {
            expanded.push(piece);
        }
    }
    // Pack whole hunks into parts under the cap; every emitted part re-carries the file header.
    let mut parts: Vec<String> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut size = hb;
    for h in expanded {
        let n = h.len();
        if !cur.is_empty() && size + n > cap_bytes {
            parts.push(format!("{header}{}", cur.concat()));
            cur.clear();
            size = hb;
        }
        cur.push(h);
        size += n;
    }
    if !cur.is_empty() {
        parts.push(format!("{header}{}", cur.concat()));
    }
    parts
}

/// One (label, text, cut-from) row of the ordered file list — `cut` is Some(original bytes) when the text
/// sent was truncated, so the result can say which files were only partly read.
type FileRow = (String, String, Option<usize>);

/// gen3 `ordered`: code and docs FIRST, tests LAST, each file capped. Truncation is DECLARED per file.
fn ordered(chunks: Vec<String>, cap_bytes: usize) -> Vec<FileRow> {
    let mut out: Vec<FileRow> = Vec::new();
    for chunk in chunks {
        let path = chunk_path(&chunk);
        if chunk.len() <= cap_bytes {
            out.push((path, chunk, None));
            continue;
        }
        let parts = hunk_parts(&chunk, cap_bytes);
        let n = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            let label = format!("{path} (part {} of {n})", i + 1);
            if part.len() > cap_bytes {
                // gen3 `praw[:cap_bytes].decode("utf-8","ignore")`: the cut is BYTES and a split codepoint
                // is DROPPED (never replaced) — on valid UTF-8 that is exactly the char-boundary trim.
                let mut end = cap_bytes;
                while end > 0 && !part.is_char_boundary(end) {
                    end -= 1;
                }
                let text = format!(
                    "{}\n[TRUNCATED by fab preread at {} bytes of {}]\n",
                    &part[..end],
                    cap_bytes,
                    part.len()
                );
                out.push((label, text, Some(part.len())));
            } else {
                out.push((label, part, None));
            }
        }
    }
    out.sort_by(|a, b| {
        (is_test_path(&a.0) as u8, &a.0).cmp(&(is_test_path(&b.0) as u8, &b.0))
    });
    out
}

// ---------------------------------------------------------------- the calls

/// gen3 `post`: the one remote door — every reader and the judge go through [`http::post`], so a dead
/// endpoint, a timeout or a malformed answer is one recorded leg failure, never an abort.
fn transport(url: &str, payload: &Value, headers: &[(String, String)], timeout: u64) -> Result<Value, String> {
    let body = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    let reply = http::post(url, &body, headers, Duration::from_secs(timeout))
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&reply);
    serde_json::from_str(&text).map_err(|e| format!("the answer did not read as JSON: {e}"))
}

/// gen3 `_content`: the assistant text, or "" — a thinking model that spends its whole budget reasoning
/// answers with content null and no error, which is why this cannot be a bare index.
fn content(answer: &Value) -> String {
    answer["choices"]
        .get(0)
        .and_then(|c| c["message"]["content"].as_str())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// gen3 `_cost`: the judge's reported usage cost, or None — a missing or nonfinite cost stays null, never
/// an invented zero. gen3's `float(value)` reads a numeric STRING too.
fn cost(answer: &Value) -> Option<f64> {
    let value = match &answer["usage"]["cost"] {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    value.is_finite().then_some(value)
}

/// gen3 `int(x or default)`: a falsy config value takes the default BEFORE int() sees it (0 and "" are
/// absent, not zero).
fn jint_or(v: &Value, default: i64) -> i64 {
    if truthy(v) { jint(v, default) } else { default }
}

/// gen3 `reader.get("seeds") or [1]`: a missing or EMPTY seeds list still runs one seed.
fn seed_list(reader: &Value) -> Vec<Value> {
    match reader["seeds"].as_array() {
        Some(a) if !a.is_empty() => a.clone(),
        _ => vec![json!(1)],
    }
}

/// gen3's `int(x or default)` / `float(x or default)` over a JSON config value: a number truncates/reads,
/// a numeric string parses, anything else takes the default (gen3's `or` treats 0/""/null as absent).
fn jint(v: &Value, default: i64) -> i64 {
    match v {
        Value::Number(n) => n.as_f64().map(|f| f as i64).unwrap_or(default),
        Value::String(s) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}
fn jfloat(v: &Value, default: f64) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::String(s) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// gen3 `reader_payload`: one reader draft request. `think` falsy (including absent) sends
/// `chat_template_kwargs.enable_thinking: false` — a thinking model that exhausts max_tokens inside its
/// reasoning returns EMPTY content, which reads downstream as a clean file.
fn reader_payload(reader: &Value, checklist: &str, path: &str, text: &str) -> Value {
    let mut body = json!({
        "model": reader["model"],
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": format!(
                "Review this diff (ONE file, {path}, of a larger change).\n\n{checklist}\n\n```diff\n{text}\n```")},
        ],
        "max_tokens": jint_or(&reader["max_tokens"], READER_MAX_TOKENS),
        "temperature": jfloat(&reader["temperature"], 0.3),
        "repeat_penalty": jfloat(&reader["repeat_penalty"], 1.1),
    });
    // gen3 `if not reader.get("think")`: ANY falsy value (absent, false, 0, "") turns thinking off.
    if !truthy(&reader["think"]) {
        body["chat_template_kwargs"] = json!({"enable_thinking": false});
    }
    body
}

/// gen3 `judge_payload`: the stronger judge's request — per file, then once more to merge.
fn judge_payload(judge: &Value, ask: &str, drafts: &str) -> Value {
    json!({
        "model": judge["model"],
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": format!("{ask}{drafts}")},
        ],
        "max_tokens": jint_or(&judge["max_tokens"], JUDGE_MAX_TOKENS),
        "temperature": jfloat(&judge["temperature"], 0.1),
    })
}

// ---------------------------------------------------------------- grounding

/// gen3 `_NUMBERED` (`^\s*\d+[.)]\s`): a block that IS a finding starts with digits, a `.` or `)`,
/// then whitespace.
fn numbered_start(line: &str) -> bool {
    let t = line.trim_start();
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    let mut rest = t.chars().skip(digits);
    digits > 0 && matches!(rest.next(), Some('.') | Some(')')) && rest.next().is_some_and(char::is_whitespace)
}

/// gen3 `_QUOTED`: a backticked quote of at least QUOTE_FLOOR characters — long enough to identify itself.
fn quoted_spans(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close_rel) = after.find('`') else { break };
        let quote = &after[..close_rel];
        // Count the actual citation in code points. Padding must not turn a short or empty quote into evidence.
        if !quote.contains('\n') && quote.trim().chars().count() >= QUOTE_FLOOR {
            out.push(quote.trim().to_owned());
        }
        rest = &after[close_rel + 1..];
    }
    out
}

/// gen3 `grounded`: (kept, dropped, notes) — a finding survives only when a backticked quote of at least
/// QUOTE_FLOOR characters appears in the diff's added or context lines. ONLY A NUMBERED BLOCK IS A FINDING:
/// the judge's own `Dropped:` prose and preamble are notes, never counted findings.
fn grounded(text: &str, diff: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    // HUNK BODIES ONLY: the `+++ b/<path>` header starts with '+' too, and a finding that backticks the
    // file name would match it and certify a line that is not in the diff.
    let mut lines: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git") {
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@") {
            in_hunk = true;
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("--- ") {
            let p = line[4..].trim();
            paths.push(p.to_owned());
            // gen3 `split("/", 1)[-1]`: remove only the diff prefix, preserving nested directories.
            paths.push(p.split_once('/').map_or(p, |(_, path)| path).to_owned());
            continue;
        }
        // gen3 `line[:1] in "+ "`: the marker column, then `len(line.strip()) > QUOTE_FLOOR` code points.
        if in_hunk && (line.starts_with('+') || line.starts_with(' ')) && line.trim().chars().count() > QUOTE_FLOOR {
            // gen3 `line[1:].strip()`: the marker column comes off, then surrounding whitespace.
            lines.push(line[1..].trim().to_owned());
        }
    }
    // `_FINDING.split`: a new block at every line that starts a numbered item; the first piece is whatever
    // precedes it (preamble or nothing).
    let mut kept: Vec<String> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut block = String::new();
    let mut blocks: Vec<String> = Vec::new();
    for line in text.lines() {
        if numbered_start(line) && !block.trim().is_empty() {
            blocks.push(std::mem::take(&mut block));
        }
        block.push_str(line);
        block.push('\n');
    }
    if !block.trim().is_empty() {
        blocks.push(block);
    }
    for block in blocks {
        let block = block.trim().to_owned();
        if block.is_empty() {
            continue;
        }
        if !numbered_start(&block) {
            notes.push(block);
            continue;
        }
        // A quoted path names where, never what: it is not a cited line.
        let hit = quoted_spans(&block).iter().any(|q| {
            !paths.contains(q) && lines.iter().any(|line| line.contains(q.as_str()))
        });
        if hit {
            kept.push(block);
        } else {
            dropped.push(block);
        }
    }
    (kept, dropped, notes)
}

// ---------------------------------------------------------------- the run

/// gen3 `run(ref, repo, subject, cfg) -> (result, None)` — the [`crate::PrereadCompute`] entry point.
pub fn compute(ref_: &str, repo: &Path, subject: &str, cfg: &Value) -> Result<Value, String> {
    let started = Instant::now();
    let checklist = checklist_text(cfg)?;
    let trunk = cfg["trunk"].as_str().filter(|t| !t.is_empty()).unwrap_or(TRUNK);
    let git = Git { timeout: Duration::from_secs(60) };
    let repo_s = repo.display().to_string();
    // gen3 `diff_for`: the tip against its merge base with trunk.
    let base = git.run(repo, &["merge-base", trunk, ref_]);
    if base.code != 0 || base.out.is_empty() {
        return Err(format!(
            "no merge base for {ref_} against {trunk} in {repo_s}: {}",
            if base.err.is_empty() { format!("git exited {}", base.code) } else { base.err }
        ));
    }
    let diff = git.run(repo, &["diff", "--no-color", &format!("{}..{}", base.out, ref_)]);
    if diff.code != 0 {
        return Err(format!(
            "the diff {}..{ref_} did not read in {repo_s}: {}",
            base.out,
            if diff.err.is_empty() { format!("git exited {}", diff.code) } else { diff.err }
        ));
    }
    if diff.out.trim().is_empty() {
        return Err(format!("{}..{ref_} is an empty diff in {repo_s}", base.out));
    }
    let cap = jint_or(&cfg["cap_bytes"], CAP_BYTES as i64).max(0) as usize;
    let files = ordered(chunks(&diff.out), cap);
    let readers = cfg["readers"].as_array().cloned().unwrap_or_default();
    let judge = &cfg["judge"];
    let key = judge["key_from"].as_str().and_then(judge_key);
    let jheaders: Vec<(String, String)> = key
        .map(|k| vec![("authorization".to_owned(), format!("Bearer {k}"))])
        .unwrap_or_default();

    // One job per (file, reader, seed); the readers run under the configured worker bound, gen3's
    // ThreadPoolExecutor shape — a failure is collected per leg, never aborts the pool. `ord` keeps each
    // file's drafts in JOB order (gen3 collects futures in submission order), whatever order they finish in.
    struct Job {
        ord: usize,
        index: usize,
        reader: usize,
        seed: Value,
        path: String,
        text: String,
    }
    let mut jobs: Vec<Job> = Vec::new();
    for (index, (_label, text, _cut)) in files.iter().enumerate() {
        for (ri, reader) in readers.iter().enumerate() {
            for seed in seed_list(reader) {
                jobs.push(Job {
                    ord: jobs.len(),
                    index,
                    reader: ri,
                    seed,
                    path: files[index].0.clone(),
                    text: text.clone(),
                });
            }
        }
    }
    let workers = jint_or(&cfg["workers"], 6).clamp(1, 12) as usize;
    // `ord` rides each reader failure too: gen3 collects futures in submission order, so its failure
    // list is in job order whatever order the pool finished in.
    let drafts: Mutex<Vec<Vec<Draft>>> =
        Mutex::new((0..files.len()).map(|_| Vec::new()).collect());
    let failures: Mutex<Vec<(usize, Value)>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    let next_ref = &next;
    let jobs_ref = &jobs;
    let drafts_ref = &drafts;
    let failures_ref = &failures;
    let readers_ref = &readers;
    let checklist_ref = &checklist;
    std::thread::scope(|scope| {
        for _ in 0..workers.min(jobs.len().max(1)) {
            scope.spawn(move || loop {
                let i = next_ref.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs_ref.get(i) else { break };
                let reader = &readers_ref[job.reader];
                let mut payload = reader_payload(reader, checklist_ref, &job.path, &job.text);
                payload["seed"] = job.seed.clone();
                let timeout = jint_or(&reader["timeout"], READER_TIMEOUT as i64).max(0) as u64;
                let url = reader["url"].as_str().unwrap_or_default();
                match transport(url, &payload, &[], timeout) {
                    Ok(answer) => {
                        let text = content(&answer);
                        if text.is_empty() {
                            failures_ref.lock().unwrap().push((job.ord, json!({
                                "file": job.path, "leg": "reader",
                                "model": reader["model"], "seed": job.seed,
                                "why": "empty answer",
                            })));
                        } else {
                            drafts_ref.lock().unwrap()[job.index].push(Draft {
                                ord: job.ord,
                                model: py(Some(&reader["model"])),
                                seed: job.seed.clone(),
                                text,
                            });
                        }
                    }
                    Err(why) => failures_ref.lock().unwrap().push((job.ord, json!({
                        "file": job.path, "leg": "reader",
                        "model": reader["model"], "seed": job.seed,
                        "why": why,
                    }))),
                }
            });
        }
    });
    let mut drafts = drafts.into_inner().unwrap_or_else(|e| e.into_inner());
    for file_drafts in &mut drafts {
        file_drafts.sort_by_key(|d| d.ord);
    }
    let mut ordered_failures = failures.into_inner().unwrap_or_else(|e| e.into_inner());
    ordered_failures.sort_by_key(|(ord, _)| *ord);
    let mut failures: Vec<Value> = ordered_failures.into_iter().map(|(_, v)| v).collect();

    // The judge leg: per file over that file's drafts, then one merge over the judged list.
    let judge_timeout = jint_or(&judge["timeout"], JUDGE_TIMEOUT as i64).max(0) as u64;
    let judge_url = judge["url"].as_str().unwrap_or_default();
    let mut judged: Vec<String> = Vec::new();
    let mut not_read: Vec<String> = Vec::new();
    let mut not_judged: Vec<String> = Vec::new();
    let mut cost_sum = 0.0f64;
    let mut cost_known = false;
    for (index, (_path, _text, _cut)) in files.iter().enumerate() {
        let label = &files[index].0;
        if drafts[index].is_empty() {
            not_read.push(label.clone());
            continue;
        }
        let merged = format!(
            "FILE: {label}\n\n{}",
            drafts[index]
                .iter()
                .map(|d| format!("[{} seed {}]\n{}", d.model, py(Some(&d.seed)), d.text))
                .collect::<Vec<_>>()
                .join("\n\n")
        );
        match transport(judge_url, &judge_payload(judge, JUDGE_ASK, &merged), &jheaders, judge_timeout) {
            Ok(answer) => {
                if let Some(spent) = cost(&answer) {
                    cost_sum += spent;
                    cost_known = true;
                }
                let text = content(&answer);
                if text.is_empty() {
                    // AN EMPTY JUDGE ANSWER IS NOT A JUDGED FILE (gen3): a thinking judge that spends its
                    // whole budget reasoning returns no content.
                    failures.push(json!({
                        "file": label, "leg": "judge",
                        "model": judge["model"], "why": "empty answer",
                    }));
                    not_judged.push(label.clone());
                } else {
                    judged.push(format!("[{label}]\n{text}"));
                }
            }
            Err(why) => {
                failures.push(json!({
                    "file": label, "leg": "judge",
                    "model": judge["model"], "why": why,
                }));
                not_judged.push(label.clone());
            }
        }
    }

    let mut verdict_text = String::new();
    if judged.len() == 1 {
        verdict_text = judged[0].split_once('\n').map(|(_, rest)| rest.to_owned()).unwrap_or_default();
    } else if !judged.is_empty() {
        match transport(
            judge_url,
            &judge_payload(judge, MERGE_ASK, &judged.join("\n\n")),
            &jheaders,
            judge_timeout,
        ) {
            Ok(answer) => {
                if let Some(spent) = cost(&answer) {
                    cost_sum += spent;
                    cost_known = true;
                }
                verdict_text = content(&answer);
            }
            Err(why) => {
                failures.push(json!({
                    "file": "(merge)", "leg": "judge",
                    "model": judge["model"], "why": why,
                }));
                verdict_text = judged.join("\n\n");
            }
        }
    }
    // THE MERGE IS A RENDERING, NEVER THE EVIDENCE (gen3's measured rule): when the merge carries NO
    // numbered finding and the per-file judgements do, the per-file union IS the answer.
    let (mut kept, mut dropped, mut notes) = grounded(&verdict_text, &diff.out);
    let per_file_text = judged.join("\n\n");
    let mut merge_empty = false;
    if kept.is_empty() && dropped.is_empty() && !judged.is_empty() {
        let from_files = grounded(&per_file_text, &diff.out);
        if !from_files.0.is_empty() || !from_files.1.is_empty() {
            merge_empty = true;
            kept = from_files.0;
            dropped = from_files.1;
            notes = from_files.2;
        }
    }

    // gen3's result dict, key for key — `render` reads every one of these.
    let readers_desc: Vec<String> = readers
        .iter()
        .map(|r| format!("{} x{}", py(Some(&r["model"])), seed_list(r).len()))
        .collect();
    // gen3 `sorted({...})`: the raw seed values, deduplicated — numbers order numerically.
    let mut seeds: Vec<Value> = readers.iter().flat_map(seed_list).collect();
    seeds.sort_by(|a, b| match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
        _ => a.to_string().cmp(&b.to_string()),
    });
    seeds.dedup();
    let drafts_total: usize = drafts.iter().map(Vec::len).sum();
    let wall = started.elapsed().as_secs_f64();
    Ok(json!({
        "subject": subject,
        "ref": ref_,
        "repo": repo_s,
        "trunk": trunk,
        "ts": clock::iso(clock::now()),
        "readers": readers_desc,
        "seeds": seeds,
        "judge": judge["model"].clone(),
        "files": files.iter().map(|f| f.0.clone()).collect::<Vec<_>>(),
        "truncated": files.iter().filter(|f| f.2.is_some()).map(|f| f.0.clone()).collect::<Vec<_>>(),
        "not_read": not_read,
        "not_judged": not_judged,
        "failures": failures,
        "drafts": drafts_total,
        "kept": kept,
        "dropped": dropped,
        "notes": notes,
        "judged_files": judged.len(),
        "merge_empty": merge_empty,
        "judge_text": verdict_text,
        "per_file_text": per_file_text,
        "cost": if cost_known { json!((cost_sum * 1e6).round() / 1e6) } else { Value::Null },
        "wall_s": (wall * 10.0).round() / 10.0,
    }))
}

/// One reader draft as the judge leg sees it (gen3's `drafts[index]` entries).
struct Draft {
    ord: usize,
    model: String,
    seed: Value,
    text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.py b/src/a.py\nindex 111..222 100644\n--- a/src/a.py\n+++ b/src/a.py\n@@ -1,2 +1,3 @@\n keep me\n-old line\n+new line with a defect\ndiff --git a/tests/t.py b/tests/t.py\nindex 333..444 100644\n--- a/tests/t.py\n+++ b/tests/t.py\n@@ -1 +1 @@\n-x\n+y\n";

    #[test]
    fn chunks_keep_their_headers_and_paths_read_the_b_side() {
        let cs = chunks(DIFF);
        assert_eq!(cs.len(), 2);
        assert!(cs[0].starts_with("diff --git a/src/a.py b/src/a.py\n"));
        assert_eq!(chunk_path(&cs[0]), "src/a.py");
        assert_eq!(chunk_path(&cs[1]), "tests/t.py");
        assert_eq!(chunk_path("not a diff"), "?");
    }

    #[test]
    fn ordered_puts_tests_last_and_splits_by_whole_hunks() {
        let big = format!(
            "diff --git a/big.py b/big.py\n--- a/big.py\n+++ b/big.py\n{}",
            (0..200).map(|i| format!("@@ -{i} +{i} @@\n+line {i} padding padding padding\n")).collect::<String>()
        );
        let mut cs = chunks(DIFF);
        cs.push(big);
        let files = ordered(cs, 4000);
        // tests/ sorts after code whatever the diff order was.
        let pos = |p: &str| files.iter().position(|f| f.0.starts_with(p)).unwrap();
        assert!(pos("src/a.py") < pos("tests/t.py"));
        // the oversized file became labelled parts, each re-carrying the file header and under the cap.
        let big_parts: Vec<_> = files.iter().filter(|f| f.0.starts_with("big.py")).collect();
        assert!(big_parts.len() > 1);
        for part in &big_parts {
            assert!(part.1.starts_with("diff --git a/big.py"));
            assert!(part.1.len() <= 4000);
        }
    }

    #[test]
    fn grounded_requires_substantive_text_and_a_number() {
        let (kept, dropped, notes) = grounded(". `new line with a defect` is prose\n1. `        ` is blank\n2. `   line   ` is short\n3. `new line with a defect` is present", DIFF);
        assert_eq!(kept, ["3. `new line with a defect` is present"]);
        assert_eq!(dropped.len(), 2);
        assert_eq!(notes.len(), 1);
        assert!(grounded("1. `        ` is blank", "@@ -0,0 +1 @@\n+new line with a defect\n").0.is_empty());
        let nested = DIFF.replace("new line with a defect", "the path src/a.py is mentioned here");
        assert!(grounded("1. `src/a.py` names the file only", &nested).0.is_empty());
    }

    #[test]
    fn grounded_keeps_only_quoted_lines_in_the_diff() {
        // gen3 `_FINDING.split` breaks only at numbered lines: the judge's `Dropped:` prose inside the
        // last piece rides with that finding; only a preamble before the first number is a note.
        let judge = "1. `new line with a defect` is wrong here\n   because it crashes.\nDropped: refused `old line`.\n";
        let (kept, dropped, _) = grounded(judge, DIFF);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].contains("new line with a defect"));
        assert!(dropped.is_empty());
        // `-old line` is a removal, never an added/context line, so it cannot ground a finding.
        let (kept2, dropped2, notes2) = grounded("preamble note\n1. `old line` was removed\n", DIFF);
        assert!(kept2.is_empty() && dropped2.len() == 1);
        assert_eq!(notes2, vec!["preamble note".to_owned()]);
        // a finding quoting a line that is not in the diff drops.
        let (kept3, dropped3, _) = grounded("1. `a line nobody wrote` breaks it\n", DIFF);
        assert!(kept3.is_empty() && dropped3.len() == 1);
    }

    #[test]
    fn checklist_splits_at_the_separator() {
        let cfg = json!({"checklist": ""});
        let text = checklist_text(&cfg).unwrap();
        assert!(text.starts_with("Before you answer"));
        assert!(!text.contains("---"));
    }

    #[test]
    fn judge_key_reads_only_api_key_lines() {
        let dir = std::env::temp_dir().join(format!("preread-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        std::fs::write(&path, "# comment api-key: notavalidkey000000\n  api-key: \"Ab3_-xyz0123456789\"\n").unwrap();
        assert_eq!(judge_key(path.to_str().unwrap()).as_deref(), Some("Ab3_-xyz0123456789"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
