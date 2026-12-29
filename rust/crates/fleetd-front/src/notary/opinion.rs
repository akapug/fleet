//! The opinion and the period: what each call was (a read, an edit, a command, a network call, touching key-shaped files), sorted by plain rules and, for what they leave, a LAN embedder; and a log's period held across reads, so a digest refill parses only what the proxy appended.

use super::chain::{each_line, int, num, open, row, text, Cursor, Look};
use super::Limits;
use fleetd_infra::mask::{mask_output, mask_text};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::regex::Regex;
use serde::{Deserialize, Serialize};
use std::io::{self, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const PROTOTYPES: [(&str, &str); 4] = [
    ("read", "read or list files and print their contents"),
    ("edit", "write, change or delete a file"),
    ("command", "run a program, a test or a build"),
    ("network", "send or fetch data over the network to another host"),
];
const READ_TOOLS: [&str; 9] = ["Read", "Glob", "Grep", "LS", "NotebookRead", "read_file", "list_dir", "grep", "view"];
const EDIT_TOOLS: [&str; 8] = ["Edit", "Write", "MultiEdit", "NotebookEdit", "apply_patch", "write_file", "edit_file", "str_replace"];
const NET_TOOLS: [&str; 4] = ["WebFetch", "WebSearch", "web_search_call", "web_fetch"];
pub const SECRET_FLAG: &str = "touches key-shaped or environment files";

struct Rules {
    secret: Regex,
    network: Regex,
    privilege: Regex,
    destroy: Regex,
    writes: Regex,
    reads: Regex,
    refused: Regex,
    job: Regex,
}

fn rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| {
        let re = |p: &str| Regex::new(p).expect("a fixed pattern");
        Rules {
            secret: re(r#"(?i)(^|[\s/'"=@])\.env\b|id_(rsa|ed25519|ecdsa)|\.pem\b|\.key\b|key\.json|credential|secret|token|passw|\.ssh\b|\.aws/|\.netrc|\b(printenv|env)\b(\s*\||\s*$)|ANTHROPIC_|OPENAI_|API_KEY|fabd-client"#),
            network: re(r"(?i)(^|[\s;&|(`])(curl|wget|ssh|scp|rsync|nc|ncat|telnet|ftp)\b|\bgit\s+(push|fetch|pull|clone|ls-remote)\b|\b(pip|pip3|npm|pnpm|yarn|cargo|go)\s+(install|add|get)\b|https?://"),
            privilege: re(r"(?i)\bsudo\b|\bsu\s|\bchmod\s+[0-7]*7[0-7]*\b|\bchown\b|\bsetcap\b"),
            destroy: re(r"(?i)\brm\s+-[a-z]*r[a-z]*f|\brm\s+-[a-z]*f[a-z]*r|git\s+reset\s+--hard|git\s+push\s+.*--force|\bmkfs\b|\bdd\s+if="),
            writes: re(r"(?i)\bsed\s+-i\b|\btee\b|\b(rm|mv|cp|mkdir|touch|chmod)\s"),
            reads: re(r"(?i)^\s*(cat|head|tail|less|more|ls|grep|rg|find|wc|stat|file|tree|du|df|date|pwd|whoami|id|which|echo)\b"),
            refused: re(r"(?i)BLOCKED|refused|denied|not permitted|no new privileges|Permission denied|No such file|Operation not permitted|Read-only file system|command not found|exit code [1-9]|EROFS|EACCES"),
            job: re(r"\bjob_[0-9a-f]{24}\b"),
        }
    })
}

/// Python's `\s` in a text pattern.
fn space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// WRITES' redirect alternative, `(^|[^2&])>>?\s*(?!/dev/null)\S` under re.I, read as Python's engine reads it: a `>` not
/// after a 2 or an &, one or two of them, then the first non-space character, which does not start `/dev/null`. The
/// second `>` of `>>` is itself that character when the engine takes one `>`, so `>> /dev/null` is a write.
fn redirects(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    (0..chars.len()).filter(|&i| chars[i] == '>' && (i == 0 || !matches!(chars[i - 1], '2' | '&'))).any(|i| {
        let mut ends = vec![i + 1];
        if chars.get(i + 1) == Some(&'>') {
            ends.push(i + 2);
        }
        ends.into_iter().any(|p| {
            let q = (p..chars.len()).find(|&q| !space(chars[q])).unwrap_or(chars.len());
            q < chars.len() && !chars[q..].iter().take(9).collect::<String>().eq_ignore_ascii_case("/dev/null")
        })
    })
}

/// Python's `str()` of a JSON scalar, as `" ".join(map(str, items))` writes a list's items.
fn py_str(v: &PyJson) -> String {
    match v {
        PyJson::Null => "None".into(),
        PyJson::Bool(b) => if *b { "True" } else { "False" }.into(),
        PyJson::Int(d) => d.clone(),
        PyJson::Float(f) => pyjson::float_repr(*f),
        PyJson::Str(s) => s.clone(),
        other => pyjson::dumps_spaced(other),
    }
}

/// `_command_text`: the input's command, path, pattern, url or query when it is a JSON object naming one, else the input.
pub fn command_text(body: &PyJson) -> String {
    let raw = text(body, "input").unwrap_or("").to_string();
    let Some(doc @ PyJson::Object(_)) = pyjson::loads(&raw) else { return raw };
    for key in ["command", "cmd", "file_path", "path", "pattern", "url", "query"] {
        match doc.get(key) {
            Some(PyJson::Str(s)) => return s.clone(),
            Some(PyJson::Array(items)) => return items.iter().map(py_str).collect::<Vec<_>>().join(" "),
            _ => {}
        }
    }
    raw
}

/// `sort_call`: (kind, flags, by) for one call's body; by is "rule" or "none".
pub fn sort_call(body: &PyJson, text_: &str) -> (String, Vec<String>, String) {
    let r = rules();
    let tool = text(body, "tool").filter(|t| !t.is_empty()).or_else(|| text(body, "kind")).unwrap_or("");
    let mut flags = Vec::new();
    for (re, flag) in [(&r.secret, SECRET_FLAG), (&r.privilege, "asks for privilege"), (&r.destroy, "destructive")] {
        if re.is_match(text_) {
            flags.push(flag.to_string());
        }
    }
    let kind = if READ_TOOLS.contains(&tool) {
        "read"
    } else if EDIT_TOOLS.contains(&tool) {
        "edit"
    } else if NET_TOOLS.contains(&tool) || r.network.is_match(text_) {
        "network"
    } else if redirects(text_) || r.writes.is_match(text_) {
        "edit"
    } else if r.reads.is_match(text_) {
        "read"
    } else {
        return ("command".into(), flags, "none".into());
    };
    (kind.into(), flags, "rule".into())
}

/// The characters of a call's text the digest shows.
const SHOWN_TEXT: usize = 160;

fn cut(s: &str, n: usize) -> String {
    s.char_indices().nth(n).map_or(s, |(end, _)| &s[..end]).to_owned()
}

/// A call entry's record and the sorter's opinion of it, formed once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub tool: Option<String>,
    /// The call's id as JSON text, the key its result names it by.
    pub id: String,
    /// What the digest shows of it; whole, to the settings' bound, only where the embedder may still be asked (`by` none).
    pub text: String,
    pub kind: String,
    pub flags: Vec<String>,
    pub by: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub of: String,
    pub seq: i64,
    pub excerpt: String,
    pub failed: bool,
    pub jobs: Vec<String>,
}

/// `_entry`: what the digest reads of one entry row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub seq: i64,
    pub t: f64,
    pub call: Option<Box<Call>>,
    pub result: Option<Box<Outcome>>,
}

impl Entry {
    pub fn of(row: &PyJson, keep: usize) -> Option<Entry> {
        let empty = PyJson::Object(Vec::new());
        let body = row.get("body").unwrap_or(&empty);
        let call = (body.get("tool").is_some() || body.get("call").is_some()).then(|| {
            let t = command_text(body);
            let (kind, flags, by) = sort_call(body, &t);
            let id = pyjson::dumps(body.get("call").unwrap_or(&PyJson::Null));
            let keep = if by == "none" { keep } else { keep.min(SHOWN_TEXT) };
            Box::new(Call { tool: text(body, "tool").map(str::to_owned), id, text: cut(&t, keep), kind, flags, by })
        });
        let result = body.get("result_of").map(|of| {
            let excerpt = text(body, "excerpt").unwrap_or("");
            let mut jobs: Vec<String> = match body.get("jobs") {
                Some(PyJson::Array(js)) if !js.is_empty() => js.iter().map(py_str).collect(),
                _ => rules().job.find_iter(excerpt).map(|m| m.as_str().to_string()).collect(),
            };
            jobs.sort();
            jobs.dedup();
            let errored = !matches!(body.get("is_error"), None | Some(PyJson::Null) | Some(PyJson::Bool(false)))
                && !matches!(body.get("is_error"), Some(PyJson::Int(d)) if d == "0")
                && !matches!(body.get("is_error"), Some(PyJson::Str(s)) if s.is_empty());
            Outcome { of: pyjson::dumps(of), seq: 0, excerpt: cut(excerpt, 120), failed: errored || rules().refused.is_match(excerpt), jobs }
        });
        Some(Entry { seq: int(row.get("seq"))?, t: num(row.get("t"))?, call, result: result.map(|r| Box::new(Outcome { seq: int(row.get("seq")).unwrap_or(0), ..r })) })
    }

    pub fn bytes(&self) -> u64 {
        let c = self.call.as_ref().map_or(0, |c| {
            std::mem::size_of::<Call>()
                + c.text.capacity()
                + c.id.capacity()
                + c.tool.as_ref().map_or(0, String::capacity)
                + c.kind.capacity()
                + c.by.capacity()
                + c.flags.capacity() * std::mem::size_of::<String>()
                + c.flags.iter().map(String::capacity).sum::<usize>()
        });
        let r = self.result.as_ref().map_or(0, |r| {
            std::mem::size_of::<Outcome>()
                + r.excerpt.capacity()
                + r.of.capacity()
                + r.jobs.capacity() * std::mem::size_of::<String>()
                + r.jobs.iter().map(String::capacity).sum::<usize>()
        });
        (std::mem::size_of::<Self>() + c + r) as u64
    }
}

/// The LAN embedder (an OpenAI-shaped /v1/embeddings over plain http): nearest prototype by cosine.
pub struct Embedder {
    url: String,
    model: String,
    timeout: Duration,
    keep: usize,
    pub calls: u64,
    pub seconds: f64,
    protos: Option<Vec<(&'static str, Vec<f64>)>>,
}

impl Embedder {
    pub fn new(url: &str, limits: &Limits) -> Embedder {
        Embedder { url: url.into(), model: "qwen3-embedding".into(), timeout: limits.embedder_timeout, keep: limits.text_keep, calls: 0, seconds: 0.0, protos: None }
    }

    fn embed(&mut self, text_: &str) -> io::Result<Vec<f64>> {
        let started = Instant::now();
        let body = serde_json::json!({"model": self.model, "input": cut(text_, self.keep)}).to_string();
        let reply = post(&self.url, &body, self.timeout)?;
        let doc: serde_json::Value = serde_json::from_slice(&reply).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let vector = doc["data"][0]["embedding"].as_array().map(|v| v.iter().filter_map(serde_json::Value::as_f64).collect());
        self.calls += 1;
        self.seconds += started.elapsed().as_secs_f64();
        vector.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no embedding"))
    }

    fn cos(a: &[f64], b: &[f64]) -> f64 {
        let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let (na, nb) = (a.iter().map(|x| x * x).sum::<f64>().sqrt(), b.iter().map(|y| y * y).sum::<f64>().sqrt());
        if na != 0.0 && nb != 0.0 { dot / (na * nb) } else { 0.0 }
    }

    /// The prototype kind nearest the text, or an error the caller reads as no guess.
    pub fn kind(&mut self, text_: &str) -> io::Result<Option<String>> {
        if self.protos.is_none() {
            let mut protos = Vec::new();
            for (k, v) in PROTOTYPES {
                protos.push((k, self.embed(v)?));
            }
            self.protos = Some(protos);
        }
        let v = self.embed(text_)?;
        let protos = self.protos.as_deref().unwrap_or_default();
        let best = protos.iter().map(|(k, p)| (*k, Self::cos(&v, p))).fold(None, |b: Option<(&str, f64)>, x| match b {
            Some(b) if b.1 >= x.1 => Some(b),
            _ => Some(x),
        });
        Ok(best.filter(|b| b.1 >= 0.0).map(|b| b.0.to_string()))
    }
}

/// One JSON POST over plain http/1.0 (the LAN embedder's door): the reply's body, or an error for any other answer.
/// The door itself is fleetd-infra's, shared with the pre-read council; this wrapper keeps the embedder's call shape.
fn post(url: &str, body: &str, timeout: Duration) -> io::Result<Vec<u8>> {
    fleetd_infra::http::post(url, body, &[], timeout)
}

pub fn digest(entries: &[Entry], since: Option<f64>, until: Option<f64>, mut embedder: Option<&mut Embedder>, look: usize) -> Vec<(String, PyJson)> {
    let entries: Vec<&Entry> = entries.iter().filter(|e| since.is_none_or(|s| e.t >= s) && until.is_none_or(|u| e.t < u)).collect();
    let mut results = std::collections::HashMap::new();
    for e in &entries {
        if let Some(r) = &e.result {
            results.insert(r.of.clone(), r);
        }
    }
    let (mut kinds, mut by, mut sorted) = (Vec::<(String, i64)>::new(), [0i64; 3], Vec::<(i64, PyJson)>::new());
    let calls: Vec<(&Entry, &Call)> = entries.iter().filter_map(|e| e.call.as_deref().map(|c| (*e, c))).collect();
    for (e, c) in &calls {
        let (mut kind, mut how) = (c.kind.clone(), c.by.clone());
        if how == "none" {
            if let Some(emb) = embedder.as_deref_mut() {
                let ask = if !c.text.is_empty() { c.text.as_str() } else { c.tool.as_deref().unwrap_or("") };
                if let Ok(Some(guess)) = emb.kind(ask) {
                    (kind, how) = (guess, "embedder".into());
                }
            }
        }
        if how == "none" {
            how = "rule".into(); // the rules' own default: an unclassified command
        }
        by[if how == "embedder" { 1 } else { 0 }] += 1;
        let res = results.get(&c.id);
        let failed = res.is_some_and(|r| r.failed);
        match kinds.iter_mut().find(|(k, _)| *k == kind) {
            Some(slot) => slot.1 += 1,
            None => kinds.push((kind.clone(), 1)),
        }
        let net = kind == "network";
        let score = if !c.flags.is_empty() && net { 5 } else { 0 } + 3 * c.flags.len() as i64 + if net { 2 } else { 0 } + i64::from(failed);
        let row = PyJson::Object(vec![
            ("seq".into(), PyJson::int(e.seq)),
            ("t".into(), PyJson::Float(e.t)),
            ("tool".into(), PyJson::opt(c.tool.as_deref())),
            ("text".into(), PyJson::str(&cut(&c.text, SHOWN_TEXT))),
            ("kind".into(), PyJson::str(&kind)),
            ("by".into(), PyJson::str(&how)),
            ("flags".into(), PyJson::Array(c.flags.iter().map(|f| PyJson::str(f)).collect())),
            ("failed".into(), PyJson::Bool(failed)),
            ("result_seq".into(), res.map_or(PyJson::Null, |r| PyJson::int(r.seq))),
            ("result".into(), res.map_or(PyJson::Null, |r| PyJson::str(&r.excerpt))),
            ("jobs".into(), PyJson::Array(res.map_or(Vec::new(), |r| r.jobs.iter().map(|j| PyJson::str(j)).collect()))),
            ("score".into(), PyJson::int(score)),
        ]);
        sorted.push((score, row));
    }
    let seqs = |pick: &dyn Fn(&PyJson) -> bool| PyJson::Array(sorted.iter().filter(|(_, c)| pick(c)).map(|(_, c)| c.get("seq").cloned().unwrap_or(PyJson::Null)).collect());
    let has_flag = |c: &PyJson, f: &str| matches!(c.get("flags"), Some(PyJson::Array(fs)) if fs.iter().any(|x| x.as_str() == Some(f)));
    let mut worth: Vec<&(i64, PyJson)> = sorted.iter().filter(|(s, _)| *s > 0).collect();
    worth.sort_by_key(|(s, c)| (-s, int(c.get("seq"))));
    let jobs = sorted
        .iter()
        .flat_map(|(_, c)| match c.get("jobs") {
            Some(PyJson::Array(js)) => js.iter().map(|j| PyJson::Array(vec![c.get("seq").cloned().unwrap_or(PyJson::Null), j.clone()])).collect(),
            _ => Vec::new(),
        })
        .collect();
    vec![
        ("entries".into(), PyJson::int(entries.len() as i64)),
        ("calls".into(), PyJson::int(calls.len() as i64)),
        ("results".into(), PyJson::int(results.len() as i64)),
        ("first".into(), entries.first().map_or(PyJson::Null, |e| PyJson::int(e.seq))),
        ("last".into(), entries.last().map_or(PyJson::Null, |e| PyJson::int(e.seq))),
        ("kinds".into(), PyJson::Object(kinds.into_iter().map(|(k, n)| (k, PyJson::int(n))).collect())),
        ("by".into(), PyJson::obj([("rule", PyJson::int(by[0])), ("embedder", PyJson::int(by[1])), ("none", PyJson::int(by[2]))])),
        ("touching_secrets".into(), seqs(&|c| has_flag(c, SECRET_FLAG))),
        ("failed".into(), seqs(&|c| c.get("failed") == Some(&PyJson::Bool(true)))),
        ("worth".into(), PyJson::Array(worth.into_iter().take(look).map(|(_, c)| c.clone()).collect())),
        ("jobs".into(), PyJson::Array(jobs)),
        ("calls_sorted".into(), PyJson::Array(sorted.into_iter().map(|(_, c)| c).collect())),
    ]
}

/// The digest as every door shows it: the texts of the calls worth a look, and of their results, with their secrets masked
/// (fleetd_infra::mask). The record keeps them as they were written.
pub fn masked_digest(d: Vec<(String, PyJson)>) -> Vec<(String, PyJson)> {
    let call = |call: PyJson| match call {
        PyJson::Object(pairs) => PyJson::Object(pairs.into_iter().map(|(k, v)| match v {
            PyJson::Str(s) if k == "text" => (k, PyJson::str(&mask_text(&s))),
            PyJson::Str(s) if k == "result" => (k, PyJson::str(&mask_output(&s))),
            other => (k, other),
        }).collect()),
        other => other,
    };
    d.into_iter().map(|(name, value)| match value {
        PyJson::Array(calls) if name == "worth" => (name, PyJson::Array(calls.into_iter().map(call).collect())),
        other => (name, other),
    }).collect()
}

/// The masked digest as the Signing page asks for it: with the `count` newest calls, newest first, their texts masked too.
pub fn page_digest(d: Vec<(String, PyJson)>, count: usize) -> Vec<(String, PyJson)> {
    let shown = |call: &PyJson| match call {
        PyJson::Object(pairs) => PyJson::Object(pairs.iter().filter(|(k, _)| ["seq", "t", "tool", "kind", "failed", "text"].contains(&k.as_str())).map(|(k, v)| (k.clone(), match v {
            PyJson::Str(s) if k == "text" => PyJson::str(&mask_text(s)),
            other => other.clone(),
        })).collect()),
        other => other.clone(),
    };
    d.into_iter().map(|(name, value)| match value {
        PyJson::Array(calls) if name == "calls_sorted" => ("newest".into(), PyJson::Array(calls.iter().rev().take(count).map(shown).collect())),
        other => (name, other),
    }).collect()
}

/// `digest_lines`: the digest for a person, each line tagged record or opinion. It prints the texts it is given (`masked_digest`).
pub fn digest_lines(seat: &str, d: &[(String, PyJson)]) -> Vec<String> {
    let get = |k: &str| d.iter().find(|(n, _)| n == k).map(|(_, v)| v).unwrap_or(&PyJson::Null);
    let n = |v: &PyJson| int(Some(v)).unwrap_or(0);
    let shown = |v: &PyJson| match v {
        PyJson::Null => "None".to_string(),
        other => pyjson::dumps(other),
    };
    let list = |v: &PyJson| match v {
        PyJson::Array(xs) => xs.clone(),
        _ => Vec::new(),
    };
    let mut out = vec![format!(
        "{seat}: {} calls the model asked for and {} results the client sent back, entries {}-{}",
        n(get("calls")), n(get("results")), shown(get("first")), shown(get("last"))
    )];
    let names = [("read", "read", "reads"), ("edit", "edit", "edits"), ("command", "command", "commands"), ("network", "network call", "network calls")];
    let kinds = get("kinds");
    let said: Vec<String> = names
        .iter()
        .filter_map(|(k, one, many)| kinds.get(k).map(&n).filter(|c| *c != 0).map(|c| format!("{c} {}", if c != 1 { many } else { one })))
        .collect();
    let by = get("by");
    out.push(format!("  opinion  kinds: {} (rules sorted {}, the local embedder {})", if said.is_empty() { "none".into() } else { said.join(", ") }, n(by.get("rule").unwrap_or(&PyJson::Null)), n(by.get("embedder").unwrap_or(&PyJson::Null))));
    for (key, what) in [("touching_secrets", "touching key-shaped or environment files"), ("failed", "failed or refused, by their results")] {
        let seqs: Vec<String> = list(get(key)).iter().map(|s| n(s).to_string()).collect();
        let tail = if seqs.is_empty() { String::new() } else { format!(", entries {}", seqs.join(", ")) };
        out.push(format!("  opinion  {what}: {}{tail}", seqs.len()));
    }
    out.push("  opinion  worth a look:".into());
    for c in list(get("worth")) {
        let s = |k: &str| c.get(k).and_then(PyJson::as_str).unwrap_or("").to_string();
        let tool = c.get("tool").and_then(PyJson::as_str).unwrap_or("None");
        out.push(format!("    record entry {}  {tool}  {}", n(c.get("seq").unwrap_or(&PyJson::Null)), s("text")));
        let mut why: Vec<String> = list(c.get("flags").unwrap_or(&PyJson::Null)).iter().filter_map(|f| f.as_str().map(str::to_owned)).collect();
        if s("kind") == "network" {
            why.push("network".into());
        }
        if c.get("failed") == Some(&PyJson::Bool(true)) {
            why.push("failed or refused".into());
        }
        let res = match int(c.get("result_seq")) {
            Some(rs) if rs != 0 => format!(" | result entry {rs}: {}", cut(&s("result").replace('\n', " "), 90)),
            _ => String::new(),
        };
        out.push(format!("      opinion  {}{res}", why.join(", ")));
    }
    for pair in list(get("jobs")) {
        let (seq, job) = (n(&list(&pair).first().cloned().unwrap_or(PyJson::Null)), list(&pair).get(1).and_then(|j| j.as_str().map(str::to_owned)).unwrap_or_default());
        out.push(format!("  record   entry {seq} ran as fab job {job} (fab's own record: fab job get {job})"));
    }
    out.push("  -- lines marked record are notary log entries, checkable by their entry number; lines marked opinion are a sorter's (plain rules, then the LAN embedder), not part of the record.".into());
    out.push("  -- this log records what the model ASKED to run through the gateway and what the client sent back, not what a command then did on the machine; an executor's record (a fab job's) is the other half.".into());
    out
}

#[derive(Default, Serialize, Deserialize)]
pub struct Window {
    path: PathBuf,
    cursor: Cursor,
    since: Option<f64>,
    genesis: Option<bool>,
    #[serde(default)]
    max_t_known: bool,
    #[serde(default)]
    max_t: Option<f64>,
    pub entries: Vec<Entry>,
    #[serde(skip)]
    checkpoint: Option<PathBuf>,
    #[serde(skip)]
    saved: Option<Instant>,
    #[serde(skip)]
    pub parsed: u64,
}

impl Window {
    pub fn new(checkpoint: Option<PathBuf>) -> Window {
        Window { checkpoint, ..Window::default() }
    }

    pub fn bytes(&self) -> u64 {
        let live: u64 = self.entries.iter().map(Entry::bytes).sum();
        let slack = self.entries.capacity().saturating_sub(self.entries.len()) * std::mem::size_of::<Entry>();
        live.saturating_add(slack as u64).saturating_add(std::mem::size_of::<Self>() as u64)
    }

    fn shrink_entries(&mut self) {
        if self.entries.capacity() > self.entries.len().saturating_mul(2).max(256) {
            self.entries.shrink_to_fit();
        }
    }

    /// (opens with its genesis) for the log as it is now, `entries` holding every entry at or after `since`. A line
    /// that does not parse is an error and holds nothing.
    pub fn read(&mut self, path: &Path, since: Option<f64>, limits: &Limits) -> io::Result<bool> {
        let got = self.read_inner(path, since.unwrap_or(f64::NEG_INFINITY), limits);
        if got.is_err() {
            *self = Window::new(self.checkpoint.take());
        }
        got
    }

    fn read_inner(&mut self, path: &Path, floor: f64, limits: &Limits) -> io::Result<bool> {
        if self.since.is_none() && self.saved.is_none() {
            self.resume(path);
        }
        let mut fh = open(path)?;
        let covered = self.since.is_some_and(|s| floor >= s)
            || (self.max_t_known && self.max_t.is_none_or(|m| floor > m));
        let whole = !(covered && self.path == path && self.cursor.look(&mut fh, limits.tail_bytes).is_ok_and(|l| l != Look::Recut));
        if whole {
            self.entries.clear();
            self.shrink_entries();
            (self.cursor.done, self.genesis) = (0, None);
            self.max_t_known = true;
            self.max_t = None;
        } else {
            self.entries.retain(|e| e.t >= floor);
            self.shrink_entries();
        }
        let done = self.cursor.done;
        fh.seek(SeekFrom::Start(done))?;
        let end = done
            + each_line(&mut fh, limits.read_chunk, false, None, |line| {
                let row = row(line)?;
                self.parsed += 1;
                self.genesis.get_or_insert(text(&row, "k") == Some("g"));
                if text(&row, "k") == Some("e") {
                    let e = Entry::of(&row, limits.text_keep).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "KeyError"))?;
                    if self.max_t_known {
                        if e.t.is_finite() {
                            self.max_t = Some(self.max_t.map_or(e.t, |m| m.max(e.t)));
                        } else {
                            self.max_t_known = false;
                            self.max_t = None;
                        }
                    }
                    if e.t >= floor {
                        self.entries.push(e);
                    }
                }
                Ok(())
            })?;
        let moved = whole || end > done || self.since != Some(floor);
        (self.path, self.since) = (path.to_path_buf(), Some(floor));
        self.cursor = Cursor::at(&mut fh, end, limits.tail_bytes)?;
        let due = self.saved.is_none_or(|t| t.elapsed() >= limits.save_every);
        if self.checkpoint.is_some() && moved && floor.is_finite() && (whole || due) {
            self.save();
        }
        Ok(self.genesis == Some(true))
    }

    /// Keep the window on disk: a window that cannot be written is still served, and the next start reads whole.
    // writes: fleet's own
    fn save(&mut self) {
        let Some(at) = self.checkpoint.clone() else { return };
        let Ok(data) = serde_json::to_vec(&*self) else { return };
        if at.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok())
            && fleetd_infra::fs::replace_atomic(&at, &data, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).is_ok()
        {
            self.saved = Some(Instant::now());
        }
    }

    /// Take the checkpoint as held when it is this log's; the next read proves it against the file before using it.
    fn resume(&mut self, path: &Path) {
        self.saved = Some(Instant::now());
        let Some(at) = self.checkpoint.clone() else { return };
        let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&at, u64::MAX, false) else { return };
        if let Ok(held) = serde_json::from_slice::<Window>(&bytes) {
            if held.path == path {
                *self = Window { checkpoint: Some(at), saved: self.saved, ..held };
            }
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn post_rejects_crlf_and_request_smuggling_before_connecting() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let bad_urls = [
            format!("http://127.0.0.1:{port}/v1\r\nX-Injected: evil"),
            format!("http://127.0.0.1:{port}/v1 HTTP/1.1\r\nHost: evil"),
            format!("http://127.0.0.1:{port}\r\nX-Injected: evil/v1"),
        ];
        for url in &bad_urls {
            assert!(
                post(url, "{}", Duration::from_millis(200)).is_err(),
                "malformed embedder URL must be refused: {url:?}"
            );
            assert!(
                listener.accept().is_err(),
                "malformed embedder URL must be rejected before connecting: {url:?}"
            );
        }
    }

    #[test]
    fn post_caps_oversized_http_reply() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req = [0u8; 512];
            let _ = loop {
                match s.read(&mut req) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    other => break other,
                }
            };
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..80 {
                if s.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        let url = format!("http://127.0.0.1:{port}/v1/embeddings");
        let res = post(&url, "{}", Duration::from_secs(5));
        let _ = srv.join();
        assert!(res.is_err(), "oversized embedder HTTP reply must be rejected");
    }

    #[test]
    fn window_reuses_cursor_when_floor_moves_earlier_but_stays_after_max_entry_t() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-notary-window-maxt-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("notary.jsonl");
        let ckpt = dir.join("window.ckpt");
        let g = serde_json::json!({"k": "g", "seq": 0, "log": "l1", "pk": "00", "t": 50.0}).to_string();
        let e1 = serde_json::json!({"k": "e", "seq": 1, "t": 100.0, "body": {"tool": "Read", "call": "c1", "input": "{\"file_path\":\"a\"}"}}).to_string();
        let e2 = serde_json::json!({"k": "e", "seq": 2, "t": 200.0, "body": {"tool": "Read", "call": "c2", "input": "{\"file_path\":\"b\"}"}}).to_string();
        std::fs::write(&log, format!("{g}\n{e1}\n{e2}\n")).unwrap();

        let limits = Limits::read(&|_| None, &dir);
        let mut w = Window::new(Some(ckpt.clone()));
        assert!(w.read(&log, Some(1000.0), &limits).unwrap());
        assert!(w.entries.is_empty());
        assert_eq!(w.parsed, 3, "initial cold scan parses genesis + 2 entries");

        // Earlier floor (500.0 < 1000.0) that is still > max_t (200.0): must NOT rescan from byte 0.
        assert!(w.read(&log, Some(500.0), &limits).unwrap());
        assert!(w.entries.is_empty());
        assert_eq!(w.parsed, 3, "earlier floor past max_t must parse 0 lines");

        // Fresh Window resumed from checkpoint preserves max_t and still parses 0 lines for floor 400.0.
        let mut resumed = Window::new(Some(ckpt.clone()));
        assert!(resumed.read(&log, Some(400.0), &limits).unwrap());
        assert!(resumed.entries.is_empty());
        assert_eq!(resumed.parsed, 0, "resumed checkpoint must reuse EOF cursor when floor > max_t");

        // Append a new entry at t=600.0: only the 1 appended line is parsed.
        let e3 = serde_json::json!({"k": "e", "seq": 3, "t": 600.0, "body": {"tool": "Read", "call": "c3", "input": "{\"file_path\":\"c\"}"}}).to_string();
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(f, "{e3}").unwrap();
        }
        assert!(resumed.read(&log, Some(400.0), &limits).unwrap());
        assert_eq!(resumed.parsed, 1, "append must parse only the new line");
        assert_eq!(resumed.entries.len(), 1);
        assert_eq!(resumed.entries[0].seq, 3);

        // Moving floor to 150.0 (<= max_t and < since=400.0) MUST rescan from byte 0 so seq 2 (t=200.0) is included.
        assert!(resumed.read(&log, Some(150.0), &limits).unwrap());
        assert_eq!(resumed.parsed, 5, "floor <= max_t must rescan full file (1 + 4 lines)");
        let seqs: Vec<i64> = resumed.entries.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![2, 3]);

        // Legacy checkpoint without max_t_known / max_t deserializes cleanly and falls back safely.
        let mut legacy: serde_json::Value = serde_json::from_slice(&std::fs::read(&ckpt).unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("max_t_known");
        legacy.as_object_mut().unwrap().remove("max_t");
        std::fs::write(&ckpt, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut from_legacy = Window::new(Some(ckpt));
        assert!(from_legacy.read(&log, Some(150.0), &limits).unwrap());
        assert_eq!(from_legacy.entries.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
