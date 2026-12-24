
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

const CAP_BYTES: usize = 40000;
const TRUNK: &str = "origin/main";
const READER_MAX_TOKENS: i64 = 3000;
const JUDGE_MAX_TOKENS: i64 = 12000;
const READER_TIMEOUT: u64 = 1800;
const JUDGE_TIMEOUT: u64 = 900;
const QUOTE_FLOOR: usize = 8;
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
    Ok(match text.split_once("\n---\n") {
        Some((_, body)) => body.trim().to_owned(),
        None => text.trim().to_owned(),
    })
}

/// Every accepted value must look like a key (`^[A-Za-z0-9_-]{16,}$`).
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
    let mut in_keys = false;
    for line in text.lines() {
        let stripped = line.trim();
        if let Some((head, tail)) = line.split_once("api-keys:") {
            if head.trim().trim_start_matches('-').trim().is_empty() {
                let tail = tail.split('#').next().unwrap_or(tail).trim();
                if let Some(inner) = tail.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                    for item in inner.split(',') {
                        let value = item.trim().trim_matches('"').trim_matches('\'');
                        if !value.is_empty() && keylike.is_match(value) {
                            return Some(value.to_owned());
                        }
                    }
                    in_keys = false;
                } else {
                    in_keys = tail.is_empty();
                }
                continue;
            }
        }
        if !in_keys {
            continue;
        }
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        if let Some(rest) = stripped.strip_prefix('-') {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                let raw = rest.split('#').next().unwrap_or(rest);
                let value = raw.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() && keylike.is_match(value) {
                    return Some(value.to_owned());
                }
                continue;
            }
        }
        in_keys = false;
    }
    let non_empty: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if non_empty.len() == 1 {
        let line = non_empty[0];
        if !line.contains(':') && !line.starts_with('#') {
            let value = line.trim_matches('"').trim_matches('\'');
            if !value.is_empty() && keylike.is_match(value) {
                return Some(value.to_owned());
            }
        }
    }
    None
}

// ---------------------------------------------------------------- the diff

fn chunks(diff: &str) -> Vec<String> {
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

fn is_test_path(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("tests/") || base.starts_with("test_") || base.ends_with("_test.py")
}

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

fn transport(url: &str, payload: &Value, headers: &[(String, String)], timeout: u64) -> Result<Value, String> {
    let body = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    let reply = http::post(url, &body, headers, Duration::from_secs(timeout))
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&reply);
    serde_json::from_str(&text).map_err(|e| format!("the answer did not read as JSON: {e}"))
}

fn content(answer: &Value) -> String {
    answer["choices"]
        .get(0)
        .and_then(|c| c["message"]["content"].as_str())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn finite_num(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

fn cost(answer: &Value, judge: &Value) -> Option<f64> {
    let raw = &answer["usage"]["cost"];
    if !raw.is_null() {
        return finite_num(raw);
    }
    let in_rate = finite_num(&judge["input_usd_per_m"]).filter(|&r| r >= 0.0)?;
    let out_rate = finite_num(&judge["output_usd_per_m"]).filter(|&r| r >= 0.0)?;
    let usage = &answer["usage"];
    let prompt = finite_num(&usage["prompt_tokens"])
        .or_else(|| finite_num(&usage["input_tokens"]))
        .filter(|&t| t >= 0.0)?;
    let completion = finite_num(&usage["completion_tokens"])
        .or_else(|| finite_num(&usage["output_tokens"]))
        .filter(|&t| t >= 0.0)?;
    let usd = (prompt * in_rate + completion * out_rate) / 1_000_000.0;
    usd.is_finite().then_some(usd)
}

fn jint_or(v: &Value, default: i64) -> i64 {
    if truthy(v) { jint(v, default) } else { default }
}

fn seed_list(reader: &Value) -> Vec<Value> {
    match reader["seeds"].as_array() {
        Some(a) if !a.is_empty() => a.clone(),
        _ => vec![json!(1)],
    }
}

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
    if !truthy(&reader["think"]) {
        body["chat_template_kwargs"] = json!({"enable_thinking": false});
    }
    body
}

/// The token-limit key for `judge_payload`: defaults to `"max_tokens"`, switching to
/// `"max_completion_tokens"` (or an explicit `max_tokens_field`) for OpenAI o-series / Astra models.
fn judge_max_tokens_field(judge: &Value) -> &str {
    if let Some(field) = judge["max_tokens_field"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !matches!(*s, "model" | "messages" | "temperature"))
    {
        return field;
    }
    if judge["use_max_completion_tokens"].as_bool() == Some(true) {
        return "max_completion_tokens";
    }
    "max_tokens"
}

fn judge_payload(judge: &Value, ask: &str, drafts: &str) -> Value {
    let field = judge_max_tokens_field(judge);
    let limit = if truthy(&judge[field]) {
        jint_or(&judge[field], JUDGE_MAX_TOKENS)
    } else {
        jint_or(&judge["max_tokens"], JUDGE_MAX_TOKENS)
    };
    let mut body = json!({
        "model": judge["model"],
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": format!("{ask}{drafts}")},
        ],
    });
    let omit_temp = judge["omit_temperature"].as_bool() == Some(true);
    let explicit_temp = finite_num(&judge["temperature"]);
    let use_max_completion = judge["use_max_completion_tokens"].as_bool() == Some(true);
    if !omit_temp {
        if let Some(temp) = explicit_temp {
            body["temperature"] = json!(temp);
        } else if !use_max_completion {
            body["temperature"] = json!(0.1);
        }
    }
    body[field] = json!(limit);
    body
}

// ---------------------------------------------------------------- grounding

fn numbered_start(line: &str) -> bool {
    let t = line.trim_start();
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    let mut rest = t.chars().skip(digits);
    digits > 0 && matches!(rest.next(), Some('.') | Some(')')) && rest.next().is_some_and(char::is_whitespace)
}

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
            paths.push(p.split_once('/').map_or(p, |(_, path)| path).to_owned());
            continue;
        }
        if in_hunk && (line.starts_with('+') || line.starts_with(' ')) && line.trim().chars().count() > QUOTE_FLOOR {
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

pub fn compute(ref_: &str, repo: &Path, subject: &str, cfg: &Value) -> Result<Value, String> {
    let started = Instant::now();
    let checklist = checklist_text(cfg)?;
    let trunk = cfg["trunk"].as_str().filter(|t| !t.is_empty()).unwrap_or(TRUNK);
    let git = Git { timeout: Duration::from_secs(60) };
    let repo_s = repo.display().to_string();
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
            scope.spawn(move || fleetd_infra::dutyio::fold("preread-reader", || loop {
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
            }));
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
                if let Some(spent) = cost(&answer, judge) {
                    cost_sum += spent;
                    cost_known = true;
                }
                let text = content(&answer);
                if text.is_empty() {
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
                if let Some(spent) = cost(&answer, judge) {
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

    let readers_desc: Vec<String> = readers
        .iter()
        .map(|r| format!("{} x{}", py(Some(&r["model"])), seed_list(r).len()))
        .collect();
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

    #[test]
    fn judge_key_reads_bare_token_and_api_keys_yaml() {
        let dir = std::env::temp_dir().join(format!("preread-key-formats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Bare single-line token file (no ':' on the non-empty line).
        let bare = dir.join("token");
        std::fs::write(&bare, "TestBareToken1234567890\n").unwrap();
        assert_eq!(judge_key(bare.to_str().unwrap()).as_deref(), Some("TestBareToken1234567890"));

        // YAML block list under `api-keys:` skips blank entries and reads the first non-empty key.
        let yaml_block = dir.join("block.yaml");
        std::fs::write(
            &yaml_block,
            "host: 127.0.0.1\nport: 8537\napi-keys:\n  - \"\"\n  - \"TestYamlListKey123456\"\n  - \"TestSecondKey12345678\"\nother: x\n",
        )
        .unwrap();
        assert_eq!(judge_key(yaml_block.to_str().unwrap()).as_deref(), Some("TestYamlListKey123456"));

        // Unindented YAML block list under `api-keys:`.
        let yaml_unindented = dir.join("unindented.yaml");
        std::fs::write(&yaml_unindented, "api-keys:\n- TestUnindentedKey1234\nother: x\n").unwrap();
        assert_eq!(judge_key(yaml_unindented.to_str().unwrap()).as_deref(), Some("TestUnindentedKey1234"));

        // Inline YAML list under `api-keys:`.
        let yaml_inline = dir.join("inline.yaml");
        std::fs::write(&yaml_inline, "api-keys: [\"TestInlineKey12345678\"]\n").unwrap();
        assert_eq!(judge_key(yaml_inline.to_str().unwrap()).as_deref(), Some("TestInlineKey12345678"));

        // Existing `api-key:` takes precedence when both `api-keys:` and `api-key:` exist.
        let both = dir.join("both.yaml");
        std::fs::write(
            &both,
            "api-keys:\n  - \"ProxyInboundKey123456\"\nopenai-compatibility:\n  - api-key: \"DirectSingularKey1234\"\n",
        )
        .unwrap();
        assert_eq!(judge_key(both.to_str().unwrap()).as_deref(), Some("DirectSingularKey1234"));

        // Non-key shapes still return None.
        let non_key = dir.join("other.yaml");
        std::fs::write(&non_key, "api-keys:\nother:\n  - \"LeakedOtherListKey123\"\n").unwrap();
        assert_eq!(judge_key(non_key.to_str().unwrap()), None);

        let colon_line = dir.join("colon.txt");
        std::fs::write(&colon_line, "not-api-key: TestColonKey123456789\n").unwrap();
        assert_eq!(judge_key(colon_line.to_str().unwrap()), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn judge_payload_supports_max_completion_tokens() {
        // Default keeps `max_tokens` for backward compatibility.
        let default_judge = json!({"model": "judge-b"});
        let default_body = judge_payload(&default_judge, "ask ", "drafts");
        assert_eq!(default_body["max_tokens"], json!(JUDGE_MAX_TOKENS));
        assert!(default_body.get("max_completion_tokens").is_none());

        // `use_max_completion_tokens: false` stays on `max_tokens`.
        let explicit_false = json!({"model": "judge-b", "use_max_completion_tokens": false, "max_tokens": 4096});
        let false_body = judge_payload(&explicit_false, "ask ", "drafts");
        assert_eq!(false_body["max_tokens"], json!(4096));
        assert!(false_body.get("max_completion_tokens").is_none());

        // `use_max_completion_tokens: true` switches to `max_completion_tokens` with no `max_tokens`.
        let astra = json!({"model": "gpt-6.3-astra", "use_max_completion_tokens": true, "max_tokens": 8000});
        let astra_body = judge_payload(&astra, "ask ", "drafts");
        assert_eq!(astra_body["max_completion_tokens"], json!(8000));
        assert!(astra_body.get("max_tokens").is_none());

        // `max_tokens_field: "max_completion_tokens"` switches the field name too.
        let field_cfg = json!({"model": "gpt-6.3-astra", "max_tokens_field": "max_completion_tokens"});
        let field_body = judge_payload(&field_cfg, "ask ", "drafts");
        assert_eq!(field_body["max_completion_tokens"], json!(JUDGE_MAX_TOKENS));
        assert!(field_body.get("max_tokens").is_none());
    }

    #[test]
    fn judge_payload_omits_temperature_for_completion_tokens_and_omit_flag() {
        // Default keeps temperature 0.1 when neither `use_max_completion_tokens` nor `omit_temperature` is set.
        let default_body = judge_payload(&json!({"model": "judge-b"}), "ask ", "drafts");
        assert_eq!(default_body["temperature"], json!(0.1));

        // Explicit temperature is preserved when `omit_temperature` is not set.
        let custom_body = judge_payload(&json!({"model": "judge-b", "temperature": 0.25}), "ask ", "drafts");
        assert_eq!(custom_body["temperature"], json!(0.25));

        // `use_max_completion_tokens: true` omits `temperature` by default (required by gpt-6.3-astra).
        let astra_body = judge_payload(
            &json!({"model": "gpt-6.3-astra", "use_max_completion_tokens": true, "max_tokens": 8000}),
            "ask ",
            "drafts",
        );
        assert!(astra_body.get("temperature").is_none(), "expected temperature omitted: {astra_body}");

        // Explicit temperature still sends when configured alongside `use_max_completion_tokens: true`.
        let astra_explicit = judge_payload(
            &json!({"model": "gpt-6.3-astra", "use_max_completion_tokens": true, "temperature": 1.0}),
            "ask ",
            "drafts",
        );
        assert_eq!(astra_explicit["temperature"], json!(1.0));

        // Explicit zero temperature is still sent when configured alongside `use_max_completion_tokens: true`.
        let astra_zero = judge_payload(
            &json!({"model": "gpt-6.3-astra", "use_max_completion_tokens": true, "temperature": 0.0}),
            "ask ",
            "drafts",
        );
        assert_eq!(astra_zero["temperature"], json!(0.0));

        // `omit_temperature: true` omits `temperature` even without `use_max_completion_tokens` or with a temperature set.
        let omit_body = judge_payload(&json!({"model": "judge-b", "omit_temperature": true}), "ask ", "drafts");
        assert!(omit_body.get("temperature").is_none(), "expected temperature omitted: {omit_body}");
        let omit_override = judge_payload(
            &json!({"model": "judge-b", "omit_temperature": true, "temperature": 0.2}),
            "ask ",
            "drafts",
        );
        assert!(omit_override.get("temperature").is_none(), "omit_temperature must win: {omit_override}");
    }

    #[test]
    fn cost_prefers_usage_cost_and_falls_back_to_token_rates() {
        let rated = json!({"input_usd_per_m": 8.0, "output_usd_per_m": 40.0});
        // Explicit `usage.cost` wins over rates.
        let direct = json!({"usage": {"cost": 0.0015, "prompt_tokens": 1000, "completion_tokens": 500}});
        assert_eq!(cost(&direct, &rated), Some(0.0015));
        // OpenAI token counts compute USD when `usage.cost` is absent.
        let openai = json!({"usage": {"prompt_tokens": 1000, "completion_tokens": 500}});
        let computed = cost(&openai, &rated).expect("openai fallback");
        assert!((computed - 0.028).abs() < 1e-12, "computed={computed}");
        // Anthropic token keys (`input_tokens` / `output_tokens`) also compute USD.
        let anthropic = json!({"usage": {"input_tokens": 2000, "output_tokens": 250}});
        let computed_a = cost(&anthropic, &rated).expect("anthropic fallback");
        assert!((computed_a - 0.026).abs() < 1e-12, "computed_a={computed_a}");
        // Absent rates or absent usage stay None (never invented zero).
        assert_eq!(cost(&openai, &json!({})), None);
        assert_eq!(cost(&json!({}), &rated), None);
        // Negative rates or counts are rejected.
        assert_eq!(cost(&openai, &json!({"input_usd_per_m": -1.0, "output_usd_per_m": 40.0})), None);
    }
}
