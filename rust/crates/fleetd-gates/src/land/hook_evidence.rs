//! One push's ephemeral hook-to-lander verdict channel reader and after-land `hook evidence:` evaluator
//! (gen3 `land/pushhook/verdict.py` and `land/lander.py` hook evidence judgment).

use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_no_follow};
use fleetd_infra::json::{decode_strict, StrictDecodeError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) const PATH_ENV: &str = "FAB_PUSH_VERDICT_PATH";
pub(crate) const NONCE_ENV: &str = "FAB_PUSH_VERDICT_NONCE";
pub(crate) const HEAD_ENV: &str = "FAB_PUSH_VERDICT_HEAD";
pub(crate) const REF_ENV: &str = "FAB_PUSH_VERDICT_REF";
pub const LIMIT: usize = 1024 * 1024;
pub const MAX_NOTES: usize = 256;
pub const MAX_NOTE: usize = 4096;
const MAX_RECORDS: usize = 64;
const EXECUTED: &str = "EXECUTED GREEN: ";
const PROOF: &str = "GREEN PROOF: ";
const TEST_RUNG: &str = "[fab push-tests]";
const TERMINAL_VERDICTS: [&str; 6] = ["PASS", "NO NEW RED", "NO TESTS SELECTED", "NOT CHECKED", "REFUSED", "WHOLE_COMMAND_SUCCEEDED"];

#[derive(Debug)]
pub struct VerdictChannel {
    dir: PathBuf,
    path: PathBuf,
    nonce: String,
    head: String,
    git_ref: String,
}

impl VerdictChannel {
    pub fn create(head: &str, branch: &str) -> io::Result<Self> {
        let rand: [u8; 16] = random_bytes()?;
        let nonce = hex_encode(&rand);
        let dir = std::env::temp_dir().join(format!("push-verdict-{}-{}", std::process::id(), &nonce[..12]));
        create_private_dirs(&dir)?;
        let path = dir.join("verdict.jsonl");
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let _ = open_no_follow(&path, &mut opts, false)?;
        Ok(Self { dir, path, nonce, head: head.to_owned(), git_ref: format!("refs/heads/{branch}") })
    }

    pub fn env_vars(&self) -> [(&'static str, String); 4] {
        [
            (PATH_ENV, self.path.to_string_lossy().into_owned()),
            (NONCE_ENV, self.nonce.clone()),
            (HEAD_ENV, self.head.clone()),
            (REF_ENV, self.git_ref.clone()),
        ]
    }

    pub fn read_output(&self, text: String) -> HookOutput {
        read_file_evidence(&self.path, &self.nonce, &self.head, &self.git_ref, text)
    }
}

impl Drop for VerdictChannel {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookOutput {
    pub text: String,
    pub rung: Vec<String>,
    pub error: Option<String>,
    pub note_size: Option<usize>,
}

impl HookOutput {
    pub fn notes(&self) -> &[String] {
        if self.error.is_none() { &self.rung } else { &[] }
    }

    pub fn proved_green(&self) -> BTreeSet<String> {
        let prefix = format!("{TEST_RUNG} {EXECUTED}");
        let mut out = BTreeSet::new();
        for line in self.notes() {
            if let Some(rest) = line.strip_prefix(&prefix) {
                for name in rest.split_whitespace() { out.insert(name.to_owned()); }
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteError {
    pub why: String,
    pub size: Option<usize>,
    pub bound: Option<usize>,
    pub lines: Vec<String>,
}

impl NoteError {
    pub fn to_json(&self) -> Value {
        match (self.size, self.bound) {
            (Some(s), Some(b)) => json!({ "why": self.why, "size": s, "bound": b }),
            _ => json!({ "why": self.why }),
        }
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_proof(messages: &[String]) -> Result<(), String> {
    let summaries: Vec<&str> = messages.iter().filter_map(|m| m.strip_prefix(PROOF)).collect();
    if summaries.is_empty() { return Ok(()); }
    let bad = || Err("missing or mismatched full green-module proof".to_owned());
    if summaries.len() != 1 { return bad(); }
    let s = summaries[0];
    let Some(rest) = s.strip_prefix("count=") else { return bad(); };
    let Some((count_s, after_count)) = rest.split_once(" sha256=") else { return bad(); };
    let Some((sha, _sample)) = after_count.split_once(" sample=") else { return bad(); };
    let Ok(count) = count_s.parse::<usize>() else { return bad(); };
    if !is_hex(sha, 64) { return bad(); }
    let names: Vec<&str> = messages.iter()
        .filter_map(|m| m.strip_prefix(EXECUTED))
        .flat_map(|rest| rest.split_whitespace())
        .collect();
    let digest = sha256_hex(names.join(" ").as_bytes());
    if count != names.len() || sha != digest { return bad(); }
    Ok(())
}

fn has_terminal_verdict(owned: &[String]) -> bool {
    owned.iter().any(|m| {
        TERMINAL_VERDICTS.iter().any(|w| {
            m == w || m.strip_prefix(w).is_some_and(|rest| rest.starts_with(':') || rest.starts_with(' '))
        })
    })
}

fn exact_keys(map: &serde_json::Map<String, Value>, expected: &[&str]) -> bool {
    map.len() == expected.len() && expected.iter().all(|k| map.contains_key(*k))
}

fn strict_i64(obj: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    obj.get(key).filter(|v| !v.is_f64()).and_then(Value::as_i64)
}

fn validate_inner(raw: &[u8], nonce: &str, head: &str, git_ref: &str) -> Result<Vec<String>, (String, Option<usize>)> {
    let fail = |why: &str| Err((why.to_owned(), None));
    if raw.is_empty() || raw.len() > LIMIT {
        return fail("missing or oversized hook evidence");
    }
    let text = std::str::from_utf8(raw).map_err(|e| (format!("invalid utf-8: {e}"), None))?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() || lines.len() > MAX_RECORDS {
        return fail("missing or too many hook passes");
    }
    let (mut pending, mut complete, mut messages) = (BTreeMap::<String, Option<String>>::new(), BTreeSet::<String>::new(), Vec::new());
    for line in lines {
        let val = decode_strict(line.as_bytes()).map_err(|e| match e {
            StrictDecodeError::DuplicateMember => ("duplicate field in hook evidence".into(), None),
            StrictDecodeError::Json(je) => (format!("invalid json: {je}"), None),
        })?;
        let Some(obj) = val.as_object() else {
            return fail("wrong invocation, tip or destination in hook evidence");
        };
        if strict_i64(obj, "v") != Some(1)
            || obj.get("nonce").and_then(Value::as_str) != Some(nonce)
            || obj.get("head").and_then(Value::as_str) != Some(head)
            || obj.get("ref").and_then(Value::as_str) != Some(git_ref)
        {
            return fail("wrong invocation, tip or destination in hook evidence");
        }
        let phase = obj.get("phase").and_then(Value::as_str).unwrap_or("");
        let expected: &[&str] = if phase == "finish" {
            &["v", "nonce", "head", "ref", "phase", "id", "tip", "exit", "messages", "overflow"]
        } else {
            &["v", "nonce", "head", "ref", "phase", "id", "tip"]
        };
        let tip_opt = match obj.get("tip") {
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            _ => None,
        };
        let token = obj.get("id").and_then(Value::as_str).filter(|t| is_hex(t, 32));
        let (Some(tip), Some(token)) = (tip_opt, token) else { return fail("malformed hook pass") };
        if !exact_keys(obj, expected) {
            return fail("malformed hook pass");
        }
        let token = token.to_owned();
        if phase == "start" && !pending.contains_key(&token) && !complete.contains(&token) {
            pending.insert(token, tip);
        } else if phase == "finish" {
            let Some(started_tip) = pending.remove(&token) else { return fail("unpaired hook pass") };
            complete.insert(token);
            if obj.get("overflow").and_then(Value::as_bool) == Some(true) {
                return fail("hook verdict notes exceeded their bound");
            }
            let Some(exit) = strict_i64(obj, "exit") else { return fail("malformed hook verdict exit") };
            let Some(arr) = obj.get("messages").and_then(Value::as_array) else { return fail("malformed hook verdict messages") };
            if obj.get("overflow").and_then(Value::as_bool) != Some(false) || arr.len() > MAX_NOTES {
                return fail("malformed hook verdict messages");
            }
            let mut owned = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else { return fail("malformed hook verdict messages") };
                let chars = s.chars().count();
                if chars > MAX_NOTE {
                    return Err(("malformed hook verdict messages".into(), Some(chars)));
                }
                owned.push(s.to_owned());
            }
            check_proof(&owned).map_err(|e| (e, None))?;
            let has_refused = owned.iter().any(|m| m.starts_with("REFUSED"));
            let unbound_nothing = tip.is_none() && exit == 0 && !owned.is_empty()
                && owned.iter().all(|m| m.starts_with("NO TESTS SELECTED:"));
            if tip != started_tip || (tip.as_deref() != Some(head) && !unbound_nothing && !(exit != 0 && has_refused)) {
                return fail("wrong tip in accepting hook evidence");
            }
            if exit == 0 && !owned.is_empty() && !has_terminal_verdict(&owned) {
                return fail("missing terminal hook verdict");
            }
            messages.extend(owned.iter().map(|m| format!("{TEST_RUNG} {m}")));
            if exit != 0 && !has_refused {
                messages.push(format!("{TEST_RUNG} REFUSED: hook pass exited {exit}"));
            }
        } else {
            return fail("unpaired hook pass");
        }
    }
    if !pending.is_empty() || complete.is_empty() || messages.is_empty() {
        return fail("incomplete or empty hook verdict");
    }
    Ok(messages)
}

fn invalid_output(text: String, why: impl std::fmt::Display, note_size: Option<usize>) -> HookOutput {
    HookOutput { text, rung: Vec::new(), error: Some(format!("current push hook evidence invalid: {why}")), note_size }
}

pub fn validate_raw(raw: &[u8], nonce: &str, head: &str, git_ref: &str, text: String) -> HookOutput {
    match validate_inner(raw, nonce, head, git_ref) {
        Ok(rung) => HookOutput { text, rung, error: None, note_size: None },
        Err((why, note_size)) => invalid_output(text, why, note_size),
    }
}

pub fn read_file_evidence(path: &Path, nonce: &str, head: &str, git_ref: &str, text: String) -> HookOutput {
    evidence_from_read(read_no_follow(path, LIMIT as u64, false).map(|(raw, _)| raw), nonce, head, git_ref, text)
}

pub(super) fn evidence_from_read(raw: io::Result<Vec<u8>>, nonce: &str, head: &str, git_ref: &str, text: String) -> HookOutput {
    match raw {
        Ok(raw) => validate_raw(&raw, nonce, head, git_ref, text),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => invalid_output(text, "missing or oversized hook evidence", None),
        Err(err) => invalid_output(text, err, None),
    }
}

pub fn evaluate_landed_evidence(output: &HookOutput, repin_unproven: Option<&[String]>) -> Option<NoteError> {
    let owned = output.notes();
    let mut problems = Vec::new();
    if owned.is_empty() {
        problems.push(output.error.clone().unwrap_or_else(|| "missing hook evidence".into()));
    } else if owned.iter().any(|ln| ln.starts_with(&format!("{TEST_RUNG} REFUSED"))) {
        problems.push("a hook pass refused; no accepting current verdict".into());
    }
    if let Some(missing) = repin_unproven.filter(|m| !m.is_empty()) {
        problems.push(format!("the rung never named {} green; the re-pin on main is unproven", missing.join(" ")));
    }
    if problems.is_empty() {
        return None;
    }
    let why = problems.join("; ");
    if owned.is_empty() {
        let (size, bound, detail) = match output.note_size {
            Some(sz) => (Some(sz), Some(MAX_NOTE), format!(" ({sz} >{MAX_NOTE})")),
            None => (None, None, String::new()),
        };
        let lines = vec![
            format!("landed, but its note could not be read{detail}: the work is on main"),
            format!("hook evidence: {why}; the trunk keeper must judge it"),
        ];
        Some(NoteError { why, size, bound, lines })
    } else {
        let lines = vec![format!(
            "landed, but its hook evidence is not accepting proof: the work is on main; {why}; the trunk keeper must judge it"
        )];
        Some(NoteError { why, size: None, bound: None, lines })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REF: &str = "refs/heads/main";
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const ID: &str = "fedcba9876543210fedcba9876543210";

    fn start_line(tip: Option<&str>) -> String {
        json!({"v": 1, "nonce": NONCE, "head": HEAD, "ref": REF, "phase": "start", "id": ID, "tip": tip}).to_string()
    }

    fn finish_line(tip: Option<&str>, exit: i64, messages: &[&str], overflow: bool) -> String {
        json!({"v": 1, "nonce": NONCE, "head": HEAD, "ref": REF, "phase": "finish", "id": ID, "tip": tip,
               "exit": exit, "messages": messages, "overflow": overflow}).to_string()
    }

    #[test]
    fn valid_green_pass_with_executed_green_and_proof_digest_passes() {
        let names = ["tests.a", "tests.b"];
        let digest = sha256_hex(names.join(" ").as_bytes());
        let proof = format!("GREEN PROOF: count=2 sha256={digest} sample=tests.a tests.b");
        let raw = format!("{}\n{}\n", start_line(Some(HEAD)),
            finish_line(Some(HEAD), 0, &["EXECUTED GREEN: tests.a tests.b", &proof, "PASS: 2 tests"], false));
        let out = validate_raw(raw.as_bytes(), NONCE, HEAD, REF, "raw".into());
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.proved_green(), BTreeSet::from(["tests.a".to_owned(), "tests.b".to_owned()]));
        assert!(evaluate_landed_evidence(&out, None).is_none());
    }

    #[test]
    fn duplicate_json_field_mismatched_proof_and_wrong_nonce_fail_closed() {
        let dup = format!("{}\n", start_line(Some(HEAD)).replacen("\"v\":1", "\"v\":1,\"v\":1", 1));
        let out = validate_raw(dup.as_bytes(), NONCE, HEAD, REF, String::new());
        assert!(out.error.as_deref().is_some_and(|e| e.contains("duplicate field")), "{out:?}");

        let bad_proof = format!("{}\n{}\n", start_line(Some(HEAD)),
            finish_line(Some(HEAD), 0, &["EXECUTED GREEN: tests.a", &format!("GREEN PROOF: count=1 sha256={} sample=tests.a", "0".repeat(64)), "PASS: 1"], false));
        let out2 = validate_raw(bad_proof.as_bytes(), NONCE, HEAD, REF, String::new());
        assert!(out2.error.as_deref().is_some_and(|e| e.contains("mismatched full green-module proof")), "{out2:?}");

        let raw_ok = format!("{}\n{}\n", start_line(Some(HEAD)), finish_line(Some(HEAD), 0, &["PASS: 1"], false));
        let out3 = validate_raw(raw_ok.as_bytes(), "wrong", HEAD, REF, String::new());
        assert!(out3.error.as_deref().is_some_and(|e| e.contains("wrong invocation")), "{out3:?}");
    }

    #[test]
    fn unbound_no_tests_selected_passes_and_nonzero_exit_synthesizes_refused() {
        let unbound = format!("{}\n{}\n", start_line(None), finish_line(None, 0, &["NO TESTS SELECTED: already on trunk"], false));
        let out = validate_raw(unbound.as_bytes(), NONCE, HEAD, REF, String::new());
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.notes(), &["[fab push-tests] NO TESTS SELECTED: already on trunk"]);

        let nonzero = format!("{}\n{}\n", start_line(Some(HEAD)), finish_line(Some(HEAD), 2, &["diagnostic"], false));
        let out2 = validate_raw(nonzero.as_bytes(), NONCE, HEAD, REF, String::new());
        assert!(out2.error.is_none(), "{:?}", out2.error);
        assert!(out2.notes().iter().any(|n| n == "[fab push-tests] REFUSED: hook pass exited 2"), "{out2:?}");
    }

    #[test]
    fn evaluate_landed_evidence_emits_note_unreadable_and_hook_evidence_lines() {
        let big = "x".repeat(MAX_NOTE + 10);
        let raw = format!("{}\n{}\n", start_line(Some(HEAD)), finish_line(Some(HEAD), 0, &[&big], false));
        let out = validate_raw(raw.as_bytes(), NONCE, HEAD, REF, String::new());
        assert_eq!(out.note_size, Some(MAX_NOTE + 10));
        let err = evaluate_landed_evidence(&out, None).expect("note_error");
        assert_eq!(err.size, Some(MAX_NOTE + 10));
        assert_eq!(err.bound, Some(MAX_NOTE));
        assert_eq!(err.lines[0], format!("landed, but its note could not be read ({} >{}): the work is on main", MAX_NOTE + 10, MAX_NOTE));
        assert!(err.lines[1].starts_with("hook evidence: ") && err.lines[1].ends_with("; the trunk keeper must judge it"), "{:?}", err.lines);
    }

    #[test]
    fn evaluate_landed_evidence_flags_refused_hook_and_unproven_repin() {
        let raw = format!("{}\n{}\n", start_line(Some(HEAD)), finish_line(Some(HEAD), 1, &["REFUSED: NEW RED tests.x"], false));
        let out = validate_raw(raw.as_bytes(), NONCE, HEAD, REF, String::new());
        let err = evaluate_landed_evidence(&out, Some(&["tests.judge".into()])).expect("note_error");
        assert_eq!(err.lines.len(), 1);
        assert!(err.lines[0].starts_with("landed, but its hook evidence is not accepting proof: the work is on main; "));
        assert!(err.lines[0].contains("a hook pass refused; no accepting current verdict"));
        assert!(err.lines[0].contains("the rung never named tests.judge green; the re-pin on main is unproven"));
        assert!(err.lines[0].ends_with("; the trunk keeper must judge it"));
    }

    #[test]
    fn verdict_channel_round_trips_real_file() {
        let chan = VerdictChannel::create(HEAD, "main").expect("create channel");
        let vars = chan.env_vars();
        let path = PathBuf::from(&vars[0].1);
        let nonce = &vars[1].1;
        let line1 = json!({"v": 1, "nonce": nonce, "head": HEAD, "ref": REF, "phase": "start", "id": ID, "tip": HEAD}).to_string();
        let line2 = json!({"v": 1, "nonce": nonce, "head": HEAD, "ref": REF, "phase": "finish", "id": ID, "tip": HEAD,
                           "exit": 0, "messages": ["PASS: 1 test"], "overflow": false}).to_string();
        std::fs::write(&path, format!("{line1}\n{line2}\n")).unwrap();
        let out = chan.read_output("log".into());
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.notes(), &["[fab push-tests] PASS: 1 test"]);
    }
}
