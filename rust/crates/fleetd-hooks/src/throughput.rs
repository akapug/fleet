//! `fleet throughput`: the is-this-actually-working reflex a launched job owes (gen3 fleetd/throughputverbs.py), here in
//! the hooks crate because the reflex's other two halves are hooks' (gen3's PreToolUse `arm` writes the obligation and the
//! Stop rung reads `check`); duty 1's front serves the verb through [`serve`].
//!
//! ```text
//! fleet throughput [--session S] [--json]     the open launched jobs and what each owes
//! fleet throughput obligations [--session S] [--json]
//! fleet throughput readings --transcript P    rate tokens a TOOL printed in a session transcript
//! fleet throughput expect CLASS RATE           record a MEASURED reference rate for a class
//! fleet throughput check CLASS [--observed R] what the reflex would say about one class
//! ```
//!
//! THE STORE IS THE STATE ROOT'S: `throughput-obligations.jsonl` (append-only, one row per launch) and
//! `throughput-expectations.json` ({class: rate token}, written under its sibling `.lock`). THE ONE RATE RULE is
//! [`rate_of`]: a number, a unit word, then `/s`, the unit part of it (gen3's `_RATE` regex, matched here by hand in
//! the same alternation order, because the regex's look-behind and look-ahead are not in the crate's regex engine).
//!
//! Not carried yet, named: the arm (`arm`, a `run_in_background` Bash call's obligation row) and the Stop rung
//! (`gate_lines`). Until the arm is wired, nothing in gen5 writes an obligation, so the listing reads what gen3 wrote.

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::text::repr;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a launch owes, and how long it has; and when an unpaid obligation stops being open (gen3 GRACE_S, TTL_S).
pub const GRACE_S: f64 = 180.0;
pub const TTL_S: f64 = 6.0 * 60.0 * 60.0;
pub const UNVERIFIED: &str = "UNVERIFIED-RATE";
pub const OK: &str = "OK";
pub const SLOW: &str = "SLOW";
pub const UNKNOWN_CLASS: &str = "unknown";
pub const LEDGER_FILE: &str = "throughput-obligations.jsonl";
pub const EXPECTATIONS_FILE: &str = "throughput-expectations.json";
/// The seeded classes, each with no measured reference (gen3 EXPECTATIONS).
const SEEDS: [&str; 3] = ["llm-serve", "android-build", "corpus-pass"];
/// The launch shapes; a kind is never a class.
const KINDS: [&str; 1] = ["background"];
const SUBVERBS: [&str; 4] = ["obligations", "readings", "expect", "check"];
const TAIL_BYTES: u64 = 256 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(30);

pub const USAGE: &str = "usage: fleet throughput [--session S] [--json]
       fleet throughput obligations [--session S] [--json]
       fleet throughput readings --transcript P
       fleet throughput expect CLASS RATE
       fleet throughput check CLASS [--observed R]
  obligations  the open launched jobs and what each owes (the bare verb too)
  readings     rate tokens a TOOL printed in a session transcript
  expect       record a MEASURED reference rate for a class
               (RATE is rate-shaped: a number, a unit, '/s', e.g. '18 tok/s')
  check        what the reflex would say about one class
               (R is judged only against a reference in the same unit)";

/// gen3 `_RATE`'s unit alternation, in its order, each with its spellings longest first (a greedy optional tries the
/// longer reading first), and the canonical unit (`_UNIT_CANON`).
const UNITS: [(&[&str], &str); 20] = [
    (&["tokens", "token", "tok"], "tok"), (&["mib"], "mib"), (&["kib"], "kib"), (&["gib"], "gib"), (&["mb"], "mb"),
    (&["gb"], "gb"), (&["kb"], "kb"), (&["files", "file"], "file"), (&["rows", "row"], "row"), (&["items", "item"], "item"),
    (&["it"], "it"), (&["samples", "sample"], "sample"), (&["tests", "test"], "test"), (&["requests", "request", "req"], "req"),
    (&["tiles", "tile"], "tile"), (&["img", "images", "image"], "img"), (&["frames", "frame"], "frame"),
    (&["pages", "page"], "page"), (&["shards", "shard"], "shard"), (&["bytes", "byte"], "byte"),
];

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where a rate match starting at byte `at` of `text` ends, with its number and canonical unit; None when none starts there.
fn match_at(text: &str, at: usize) -> Option<(usize, f64, &'static str)> {
    let rest = &text[at..];
    if text[..at].chars().next_back().is_some_and(|c| word_char(c) || c == '.') {
        return None;
    }
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let mut n = digits(rest);
    if n == 0 {
        return None;
    }
    if rest[n..].starts_with('.') && digits(&rest[n + 1..]) > 0 {
        n += 1 + digits(&rest[n + 1..]);
    }
    let num: f64 = rest[..n].parse().ok()?;
    let after_num = n + rest[n..].len() - rest[n..].trim_start().len();
    let lower = rest.to_lowercase();
    // A lowercase copy keeps byte offsets only for ASCII; a non-ASCII byte in the window refuses the match.
    if lower.len() != rest.len() {
        return None;
    }
    for (spellings, canon) in UNITS {
        for unit in spellings {
            if !lower[after_num..].starts_with(unit) {
                continue;
            }
            let mut i = after_num + unit.len();
            i += lower[i..].len() - lower[i..].trim_start().len();
            if !lower[i..].starts_with('/') {
                continue;
            }
            i += 1;
            i += lower[i..].len() - lower[i..].trim_start().len();
            for suffix in ["seconds", "second", "sec", "s"] {
                if lower[i..].starts_with(suffix) {
                    let end = i + suffix.len();
                    if !lower[end..].chars().next().is_some_and(|c| word_char(c) || c == '/') {
                        return Some((at + end, num, canon));
                    }
                }
            }
        }
    }
    None
}

/// gen3 `rates_in`: every rate-shaped token in `text`, in order, as written.
pub fn rates_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < text.len() {
        if text.as_bytes()[at].is_ascii_digit() {
            if let Some((end, _, _)) = match_at(text, at) {
                out.push(text[at..end].trim().to_owned());
                at = end;
                continue;
            }
        }
        at += text[at..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

/// gen3 `rate_of`: (magnitude, canonical unit) when the whole of `value` IS a rate. Zero is a rate; a negative is not.
pub fn rate_of(value: &str) -> Option<(f64, &'static str)> {
    let text = value.trim();
    let (end, num, unit) = match_at(text, 0)?;
    (end == text.len() && num.is_finite() && num >= 0.0).then_some((num, unit))
}

/// gen3 `_rate_token`: the token as written when it is a positive rate.
fn rate_token(value: &str) -> Option<String> {
    rate_of(value).filter(|(n, _)| *n > 0.0).map(|_| value.trim().to_owned())
}

fn py_str(v: &PyJson) -> String {
    match v {
        PyJson::Str(s) => s.clone(),
        PyJson::Null => "None".into(),
        PyJson::Bool(b) => if *b { "True" } else { "False" }.into(),
        PyJson::Int(n) => n.clone(),
        PyJson::Float(f) => pyjson::float_repr(*f),
        other => pyjson::dumps_spaced(other),
    }
}

/// The raw expectations table, {class: value} as the operator wrote it, before the shape filter (gen3 `_raw_recorded`).
fn raw_recorded(state_root: &Path, strict: bool) -> Result<Vec<(String, PyJson)>, String> {
    let path = state_root.join(EXPECTATIONS_FILE);
    let text = match fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) {
        Ok((bytes, false)) => String::from_utf8(bytes).map_err(|_| "the expectations table is not UTF-8".to_owned()),
        Ok((_, true)) => Err("the expectations table is past its read bound".to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    };
    match text.map(|t| pyjson::loads(&t)) {
        Ok(Some(PyJson::Object(pairs))) => Ok(pairs),
        Ok(_) if strict => Err("the expectations table is not an object".into()),
        Err(why) if strict => Err(why),
        _ => Ok(Vec::new()),
    }
}

/// gen3 `_table_of`: the seeds, then each recorded class whose value is a positive rate token.
fn table_of(raw: &[(String, PyJson)]) -> Vec<(String, Option<String>)> {
    let mut table: Vec<(String, Option<String>)> = SEEDS.iter().map(|s| ((*s).to_owned(), None)).collect();
    for (cls, value) in raw {
        let Some(token) = value.as_str().and_then(rate_token) else { continue };
        let cls = cls.trim();
        if cls.is_empty() {
            continue;
        }
        match table.iter_mut().find(|(c, _)| c == cls) {
            Some((_, v)) => *v = Some(token),
            None => table.push((cls.to_owned(), Some(token))),
        }
    }
    table
}

/// gen3 `check`: (state, why) for one class against a MEASURED reference. OK only when both sides are rates in one unit.
pub fn check(job_class: &str, observed: Option<&str>, raw: &[(String, PyJson)]) -> (&'static str, String) {
    let table = table_of(raw);
    let cls = if job_class.is_empty() { UNKNOWN_CLASS } else { job_class };
    let entry = table.iter().find(|(c, _)| c == cls);
    let value = entry.and_then(|(_, v)| v.clone());
    let Some((ref_n, ref_unit)) = value.as_deref().and_then(rate_of).filter(|(n, _)| *n > 0.0) else {
        let recorded = raw.iter().find(|(k, _)| k.trim() == cls).map(|(_, v)| v);
        let why = if let Some(got) = recorded {
            format!("class {} was recorded as {}, which is not a positive rate in the shape '<n> <unit>/s', so it is not a reference. Re-measure it (e.g. '18 tok/s') and record it again with `fleet throughput expect`", repr(cls), py_repr(got))
        } else if entry.is_some() {
            format!("no MEASURED reference rate for class {} — fleet has never measured one, so a reading cannot be judged against it (record one with `fleet throughput expect`)", repr(cls))
        } else {
            format!("class {} is not in the expectations table at all, so no reference exists to judge a reading against", repr(cls))
        };
        return (UNVERIFIED, why);
    };
    let value = value.unwrap_or_default();
    let Some(observed) = observed else {
        return (UNVERIFIED, format!("class {} has a measured reference of {value}, but no reading was taken this turn", repr(cls)));
    };
    let Some((obs_n, obs_unit)) = rate_of(observed) else {
        let why = if observed.bytes().any(|b| b.is_ascii_digit()) {
            format!("the reading {} for class {} is not a rate — it carries a number but not the shape '<number> <unit>/s' this module measures in (e.g. '18 tok/s'), so it cannot be judged against {value}", repr(observed), repr(cls))
        } else {
            format!("the reading {} for class {} is not a rate — a rate has the shape '<number> <unit>/s' (e.g. '18 tok/s') and this carries no number, so it cannot be judged against {value}", repr(observed), repr(cls))
        };
        return (UNVERIFIED, why);
    };
    if obs_unit != ref_unit {
        return (UNVERIFIED, format!("the reading {} for class {} is in unit {} but the reference {value} is in {} — two rates in different units measure different things and are not compared", repr(observed), repr(cls), repr(obs_unit), repr(ref_unit)));
    }
    if obs_n >= ref_n {
        return (OK, format!("class {} at {observed} meets its measured reference {value}", repr(cls)));
    }
    (SLOW, format!("class {} at {observed} is BELOW its measured reference {value} — a run this far under a measured rate is the 3.6 tok/s shape, not a healthy one", repr(cls)))
}

/// Python `repr` of a recorded JSON value.
fn py_repr(v: &PyJson) -> String {
    match v {
        PyJson::Str(s) => repr(s),
        other => py_str(other),
    }
}

/// gen3 `_rows`: every row of the obligation sidecar with an id, oldest first; a malformed line is skipped.
fn rows(state_root: &Path) -> Vec<PyJson> {
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&state_root.join(LEDGER_FILE), 64 << 20, false) else { return Vec::new() };
    String::from_utf8_lossy(&bytes).lines().map(str::trim).filter(|l| !l.is_empty())
        .filter_map(pyjson::loads)
        .filter(|d| matches!(d, PyJson::Object(_)) && d.get("id").is_some_and(pyjson::truthy))
        .collect()
}

/// gen3 `obligations`: the OPEN obligations for `session`, oldest first: inside the TTL.
pub fn obligations(state_root: &Path, session: Option<&str>, now: f64) -> Vec<PyJson> {
    let mut out: Vec<PyJson> = rows(state_root).into_iter().filter(|r| {
        // gen3 `str(r.get("session") or "") != str(session)`: a falsy session reads as "".
        let have = r.get("session").filter(|v| pyjson::truthy(v)).map(py_str).unwrap_or_default();
        if session.is_some_and(|s| have != s) {
            return false;
        }
        let armed = match r.get("armed_ts") {
            None | Some(PyJson::Null) => 0.0,
            Some(PyJson::Int(n)) => n.parse().unwrap_or(f64::NAN),
            Some(PyJson::Float(f)) => *f,
            Some(PyJson::Str(s)) => s.trim().parse().unwrap_or(f64::NAN),
            Some(_) => f64::NAN,
        };
        armed.is_finite() && now - armed <= TTL_S
    }).collect();
    out.sort_by_key(|r| r.get("armed_ts").map(py_str).unwrap_or_default());
    out
}

/// gen3 `_results_after` with no arm time, then `rates_in`: every rate a TOOL printed in the transcript's last 256 KiB.
pub fn readings(path: &Path) -> Vec<String> {
    // fail-open-allow: gen3 _results_after answers [] on any OSError; an unreadable transcript is no evidence, and its caller says so
    let Ok(mut file) = std::fs::File::open(path) else { return Vec::new() };
    let Ok(size) = file.seek(SeekFrom::End(0)) else { return Vec::new() };
    if file.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES))).is_err() {
        return Vec::new();
    }
    let mut raw = Vec::new();
    if file.read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&raw).split('\n').map(str::trim).filter(|l| l.starts_with('{')) {
        let Some(d) = pyjson::loads(line) else { continue };
        if d.get("isSidechain").is_some_and(pyjson::truthy) {
            continue;
        }
        let Some(msg) = d.get("message").filter(|m| m.get("role").and_then(PyJson::as_str) == Some("user")) else { continue };
        let Some(PyJson::Array(content)) = msg.get("content") else { continue };
        for item in content {
            if item.get("type").and_then(PyJson::as_str) != Some("tool_result") || item.get("is_error").is_some_and(pyjson::truthy) {
                continue;
            }
            match item.get("content") {
                Some(PyJson::Array(body)) => {
                    for c in body.iter().filter(|c| c.get("type").and_then(PyJson::as_str) == Some("text")) {
                        out.extend(rates_in(&c.get("text").map(py_str).unwrap_or_default()));
                    }
                }
                Some(PyJson::Str(body)) => out.extend(rates_in(body)),
                _ => {}
            }
        }
    }
    out
}

/// gen3 `_expect`: record a MEASURED reference rate for `cls` -> (rc, stdout, stderr).
fn expect(state_root: &Path, cls: &str, rate: &str) -> (i32, Vec<String>, Vec<String>) {
    let cls = cls.trim();
    if cls.is_empty() {
        return (2, Vec::new(), vec!["fleet throughput: CLASS must not be blank".into()]);
    }
    let Some(token) = rate_token(rate) else {
        return (2, Vec::new(), vec![format!("fleet throughput: RATE must be a rate-shaped token — a number, a unit word, then '/s' (e.g. '18 tok/s'); a bare number or a duration is not a rate, got {}", repr(rate))]);
    };
    let path = state_root.join(EXPECTATIONS_FILE);
    let failed = |why: String| (1, Vec::new(), vec![format!("fleet throughput: could not record the reference: {why}")]);
    if let Err(e) = std::fs::create_dir_all(state_root) {
        return failed(e.to_string());
    }
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, deadline, Duration::from_millis(5)) else {
        return failed("the table's lock could not be taken".into());
    };
    let recorded = match raw_recorded(state_root, true) {
        Ok(r) => r,
        Err(why) => return failed(why),
    };
    let mut payload: Vec<(String, PyJson)> = recorded.iter().filter(|(k, _)| k.trim() != cls).cloned().collect();
    payload.push((cls.to_owned(), PyJson::Str(token.clone())));
    payload.sort_by(|a, b| a.0.cmp(&b.0));
    let mut before = recorded.clone();
    before.sort_by(|a, b| a.0.cmp(&b.0));
    if payload == before {
        let line = format!("fleet throughput expect {cls}: already recorded at {token}: nothing was written and nobody was told");
        return (0, vec![line], Vec::new());
    }
    let text = pyjson::dumps_indented(&PyJson::Object(payload), 2);
    if let Err(e) = fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }) {
        return failed(e.to_string());
    }
    (0, vec![format!("fleet throughput: class {cls} now has a measured reference of {token}")], Vec::new())
}

/// Whether `fleet throughput <words>` writes: only `expect` records anything.
pub fn writes<S: AsRef<str>>(words: &[S]) -> bool {
    words.first().is_some_and(|w| w.as_ref() == "expect") && !fleetd_infra::argv::asks_help(words)
}

/// gen3 `serve(home, args)`: `fleet throughput`'s answer over `state_root`'s store, the words after the verb.
pub fn serve(state_root: &Path, args: &[String], now: f64) -> CliAnswer {
    let answer = |rc: i32, lines: Vec<String>, notes: Vec<String>| CliAnswer { lines, notes, rc };
    let usage_lines = || USAGE.split('\n').map(str::to_owned).collect::<Vec<_>>();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        return answer(0, usage_lines(), Vec::new());
    }
    let headed = args.first().is_some_and(|a| !a.starts_with('-'));
    let sub = if headed { args[0].as_str() } else { "obligations" };
    if !SUBVERBS.contains(&sub) {
        return answer(2, Vec::new(), vec![format!("fleet throughput: unknown subverb {} ({})", repr(sub), SUBVERBS.join(", "))]);
    }
    let tail = if headed { &args[1..] } else { args };
    // POSITIONALS FIRST, FLAGS THROUGH THE GUARD: a valued flag carries its next word with it.
    let (mut pos, mut flag_tail) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < tail.len() {
        let a = &tail[i];
        if a.starts_with('-') {
            flag_tail.push(a.clone());
            if matches!(a.as_str(), "--session" | "--transcript" | "--observed") && i + 1 < tail.len() {
                flag_tail.push(tail[i + 1].clone());
                i += 1;
            }
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    let prog = format!("fleet throughput {sub}");
    if let Some((rc, said)) = fleetd_infra::argv::guard_tail(&prog, &flag_tail, &["--json"], &["--session", "--transcript", "--observed"], USAGE) {
        let lines: Vec<String> = said.split('\n').map(str::to_owned).collect();
        return if rc == 0 { answer(0, lines, Vec::new()) } else { answer(rc, Vec::new(), lines) };
    }
    let value = |flag: &str| flag_tail.iter().position(|w| w == flag).and_then(|at| flag_tail.get(at + 1)).cloned();
    match sub {
        "expect" => {
            if pos.len() != 2 {
                return answer(2, Vec::new(), usage_lines());
            }
            if KINDS.contains(&pos[0].trim()) {
                return answer(2, Vec::new(), vec![format!("fleet throughput: {} is a launch KIND (how a job started), not a class (what it is) — no job is judged under it", repr(pos[0].trim()))]);
            }
            let (rc, lines, notes) = expect(state_root, &pos[0], &pos[1]);
            answer(rc, lines, notes)
        }
        "check" => {
            if pos.len() > 1 {
                return answer(2, Vec::new(), usage_lines());
            }
            let cls = pos.first().map_or(UNKNOWN_CLASS, String::as_str);
            let raw = raw_recorded(state_root, false).unwrap_or_default();
            let (state, why) = check(cls, value("--observed").as_deref(), &raw);
            answer(if state == OK { 0 } else { 1 }, vec![format!("{state}: {why}")], Vec::new())
        }
        "readings" => {
            let Some(path) = value("--transcript").filter(|_| pos.is_empty()) else {
                return answer(2, Vec::new(), usage_lines());
            };
            answer(0, readings(Path::new(&path)), Vec::new())
        }
        _ => {
            if !pos.is_empty() {
                return answer(2, Vec::new(), usage_lines());
            }
            let session = value("--session");
            let jobs = obligations(state_root, session.as_deref(), now);
            if flag_tail.iter().any(|w| w == "--json") {
                let doc = PyJson::Object(vec![("obligations".into(), PyJson::Array(jobs))]);
                return answer(0, vec![pyjson::dumps_spaced_utf8(&doc)], Vec::new());
            }
            if jobs.is_empty() {
                return answer(0, vec!["fleet throughput: no launched job owes a reading (an unreadable sidecar also reads as none — this screen is not a claim that nothing was launched)".into()], Vec::new());
            }
            let cut = |s: String, n: usize| s.chars().take(n).collect::<String>();
            let lines = jobs.iter().map(|j| {
                let armed = j.get("armed_ts").map(py_str).and_then(|s| s.parse::<f64>().ok()).unwrap_or(now);
                let age = (now - armed) as i64;
                format!("  {:<12} {:<12} {:<6} {:>4}s  {}", cut(j.get("class").map_or_else(|| "None".into(), py_str), 12),
                    cut(j.get("kind").map_or_else(|| "None".into(), py_str), 12), if age as f64 >= GRACE_S { "owed" } else { "grace" }, age,
                    cut(j.get("command").map_or_else(|| "None".into(), py_str), 72))
            }).collect();
            answer(0, lines, Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rate_rule_is_gen3s_shape() {
        assert_eq!(rate_of("18 tok/s"), Some((18.0, "tok")));
        assert_eq!(rate_of("20 tokens / sec"), Some((20.0, "tok")));
        assert_eq!(rate_of("1.5 MiB/s"), Some((1.5, "mib")));
        assert_eq!(rate_of("0 it/s"), Some((0.0, "it")));
        for bad in ["18", "18 tok", "18 tok/h", "x18 tok/s", "18 tok/s/x", "18 tok/sx", "-1 tok/s"] {
            assert_eq!(rate_of(bad), None, "{bad}");
        }
        assert_eq!(rates_in("ran at 18 tok/s, then 3.6 tok/sec; v1.2 tok/s"), vec!["18 tok/s", "3.6 tok/sec"]);
    }

    #[test]
    fn check_is_unverified_without_a_reference_and_judges_one_unit() {
        let (state, why) = check("provisioning", Some("18 tok/s"), &[]);
        assert_eq!(state, UNVERIFIED);
        assert!(why.contains("not in the expectations table at all"), "{why}");
        let raw = vec![("llm-serve".to_owned(), PyJson::Str("20 tok/s".into()))];
        assert_eq!(check("llm-serve", Some("25 tok/s"), &raw).0, OK);
        assert_eq!(check("llm-serve", Some("3.6 tok/s"), &raw).0, SLOW);
        assert_eq!(check("llm-serve", Some("25 MiB/s"), &raw).0, UNVERIFIED);
    }
}
