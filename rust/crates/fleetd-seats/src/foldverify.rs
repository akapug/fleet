
use crate::fold::{assistant_texts, content, goal_evidence, is_human, is_kept_note, is_midturn, owned_goal, MARK};
use fleetd_infra::json::truthy_opt as truthy;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// What the fold's run knew about the source, which the proof reads it against.
pub struct Walked<'a> {
    pub source_id: &'a str,
    /// The uuids of the records the history walk kept (`history(src_recs)[0]`), before any filter.
    pub hist_ids: &'a HashSet<String>,
    /// Beacon wakes the fold left out on purpose (`Fold.dropped`): only their passive endings may go.
    pub dropped: &'a HashSet<String>,
    /// Narration folded with its collapsed call (`Fold.narrated`).
    pub narrated: &'a HashSet<String>,
    pub summaries_dropped: bool,
    /// A busy draft may leave its last call open (`make(draft=)`).
    pub draft: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Counts {
    pub human: i64,
    pub midturn: i64,
    pub assistant_text: i64,
    pub notes: i64,
}

pub type Violation = (String, Value);

const ENVELOPE: [&str; 5] = ["parentUuid", "logicalParentUuid", "isSidechain", "sessionId", "session_id"];

fn payload(d: &Value) -> Value {
    match d.as_object() {
        Some(m) => Value::Object(m.iter().filter(|(k, _)| !ENVELOPE.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect::<Map<_, _>>()),
        None => d.clone(),
    }
}

fn passive(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || matches!(c, '.' | '\u{2026}' | '\u{00b7}'))
}

fn str_of<'a>(d: &'a Value, key: &str) -> Option<&'a str> {
    d.get(key).and_then(Value::as_str)
}

/// Each JSON object record in the first `size` bytes of `path`, with its 1-based line, one at a time (foldprocess::parse
/// reads the same lines the same way: a line that is not a JSON object is no record).
fn each_record(path: &Path, start: u64, end: u64, mut each: impl FnMut(i64, &Value)) -> Result<(), String> {
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if start > 0 {
        use std::io::Seek;
        file.seek(std::io::SeekFrom::Start(start)).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let mut reader = BufReader::with_capacity(1 << 20, file.take(end.saturating_sub(start)));
    let mut line = Vec::new();
    let mut n = 0i64;
    loop {
        line.clear();
        let got = reader.read_until(b'\n', &mut line).map_err(|e| format!("{}: {e}", path.display()))?;
        if got == 0 {
            return Ok(());
        }
        n += 1;
        let body = line.strip_suffix(b"\n").unwrap_or(&line);
        if let Ok(d) = serde_json::from_slice::<Value>(body) {
            if d.is_object() {
                each(n, &d);
            }
        }
    }
}

fn valid_condensed_marker(text: Option<&str>, source_id: &str, id: &str) -> bool {
    text.is_some_and(|t| {
        !t.contains('\n')
            && !t.contains('\r')
            && t.starts_with(MARK)
            && t.contains(id)
            && (source_id.is_empty() || t.contains(&format!("cv show {source_id} --around {id} --context 0")))
    })
}

pub fn verify(path: &Path, size: u64, fold: &[Value], w: &Walked<'_>) -> Result<(Counts, Vec<Violation>), String> {
    let empty = BTreeSet::new();
    verify_with_condensed(path, size, fold, w, &empty, &empty)
}

pub fn verify_with_condensed(
    path: &Path,
    size: u64,
    fold: &[Value],
    w: &Walked<'_>,
    condensed_replies: &BTreeSet<String>,
    condensed_owners: &BTreeSet<String>,
) -> Result<(Counts, Vec<Violation>), String> {
    verify_windowed(path, 0, size, fold, w, condensed_replies, condensed_owners, &BTreeMap::new())
}

/// The tombstone a source record's fold must carry verbatim, when the fold's withdrawal pass
/// (crate::foldwithdraw) replaced its text: looked up by the same ids the pass matched — `uuid`,
/// `promptId`, and a mid-turn delivery's `attachment.delivery_id` (the id an owner-words row is
/// named by).
fn withdrawn_tombstone<'a>(s: &Value, withdrawn: &'a BTreeMap<String, String>) -> Option<&'a str> {
    for key in ["uuid", "promptId"] {
        if let Some(t) = str_of(s, key).and_then(|id| withdrawn.get(id)) {
            return Some(t.as_str());
        }
    }
    s.get("attachment")
        .and_then(|a| a.get("delivery_id"))
        .and_then(Value::as_str)
        .and_then(|id| withdrawn.get(id))
        .map(String::as_str)
}

/// Like [`verify_with_condensed`], over the bytes `[start, end)` of `path`: the tail window an over-bound fold read (foldprocess::snapshot_tail).
#[allow(clippy::too_many_arguments)]
pub fn verify_windowed(
    path: &Path,
    start: u64,
    end: u64,
    fold: &[Value],
    w: &Walked<'_>,
    condensed_replies: &BTreeSet<String>,
    condensed_owners: &BTreeSet<String>,
    withdrawn: &BTreeMap<String, String>,
) -> Result<(Counts, Vec<Violation>), String> {
    let by: HashMap<&str, &Value> = fold.iter().filter_map(|d| str_of(d, "uuid").filter(|u| !u.is_empty()).map(|u| (u, d))).collect();
    let (mut n, mut bad, mut texts, mut goals) = (Counts::default(), Vec::new(), Vec::new(), Vec::new());
    let in_hist = |u: Option<&str>| u.is_some_and(|u| w.hist_ids.contains(u));
    each_record(path, start, end, |line, s| {
        let u = str_of(s, "uuid");
        let f = u.and_then(|u| by.get(u)).copied();
        if !w.source_id.is_empty() && goal_evidence(s) && owned_goal(s, Some(w.source_id)) {
            goals.push(payload(s));
        }
        let off_walk_summary = truthy(s.get("isCompactSummary")) && (w.summaries_dropped || !in_hist(u));
        if !off_walk_summary {
            if is_human(s) || is_kept_note(s) {
                let note = is_kept_note(s);
                if note { n.notes += 1 } else { n.human += 1 }
                if !note && withdrawn_tombstone(s, withdrawn).is_some() {
                    let tomb = withdrawn_tombstone(s, withdrawn).unwrap();
                    if f.is_none_or(|f| content(f).and_then(Value::as_str) != Some(tomb)) {
                        bad.push(("human".to_owned(), Value::from(line)));
                    }
                } else if !note && u.is_some_and(|id| condensed_owners.contains(id)) {
                    let id = u.unwrap();
                    if f.is_none_or(|f| !valid_condensed_marker(content(f).and_then(Value::as_str), w.source_id, id)) {
                        bad.push(("human".to_owned(), Value::from(line)));
                    }
                } else if f.is_none_or(|f| content(f) != content(s)) {
                    bad.push((if is_human(s) { "human" } else { "note" }.to_owned(), Value::from(line)));
                }
            } else if is_midturn(s) {
                n.midturn += 1;
                if let Some(tomb) = withdrawn_tombstone(s, withdrawn) {
                    let ok = f.is_some_and(|f| {
                        let mut want_att = s.get("attachment").cloned().unwrap_or(Value::Null);
                        if let Some(a) = want_att.as_object_mut() {
                            a.insert("prompt".into(), Value::String(tomb.to_owned()));
                        }
                        f.get("attachment") == Some(&want_att)
                            && f.get("rendered").and_then(Value::as_array).is_some_and(|a| {
                                a.len() == 1 && a[0].get("content").and_then(Value::as_str) == Some(tomb)
                            })
                    });
                    if !ok {
                        bad.push(("midturn".to_owned(), Value::from(line)));
                    }
                } else if u.is_some_and(|id| condensed_owners.contains(id)) {
                    let id = u.unwrap();
                    let ok = f.is_some_and(|f| {
                        f.get("attachment") == s.get("attachment")
                            && f.get("rendered").and_then(Value::as_array).is_some_and(|a| {
                                a.len() == 1
                                    && valid_condensed_marker(
                                        a[0].get("content").and_then(Value::as_str),
                                        w.source_id,
                                        id,
                                    )
                            })
                    });
                    if !ok {
                        bad.push(("midturn".to_owned(), Value::from(line)));
                    }
                } else if f.is_none_or(|f| f.get("rendered") != s.get("rendered") || f.get("attachment") != s.get("attachment")) {
                    bad.push(("midturn".to_owned(), Value::from(line)));
                }
            }
        }
        if !in_hist(u) {
            return;
        }
        let original = assistant_texts(s);
        if original.is_empty() {
            return;
        }
        let u = u.unwrap_or_default();
        if w.dropped.contains(u) {
            if !original.iter().all(|b| passive(str_of(b, "text").unwrap_or_default())) {
                texts.push(("dropped non-passive assistant text".to_owned(), Value::from(line)));
            }
            return;
        }
        if w.narrated.contains(u) {
            if f.is_some() {
                texts.push(("narration both kept and folded".to_owned(), Value::from(line)));
            }
            return;
        }
        n.assistant_text += 1;
        if let Some(tomb) = withdrawn_tombstone(s, withdrawn) {
            let ok = f.is_some_and(|f| {
                let blocks = assistant_texts(f);
                blocks.len() == 1 && blocks[0].get("text").and_then(Value::as_str) == Some(tomb)
            });
            if !ok {
                texts.push(("assistant text".to_owned(), Value::from(line)));
            }
        } else if condensed_replies.contains(u) {
            let ok = f.is_some_and(|f| {
                let blocks = assistant_texts(f);
                blocks.len() == 1 && valid_condensed_marker(blocks[0].get("text").and_then(Value::as_str), w.source_id, u)
            });
            if !ok {
                texts.push(("assistant text".to_owned(), Value::from(line)));
            }
        } else if f.is_none_or(|f| assistant_texts(f) != original) {
            texts.push(("assistant text".to_owned(), Value::from(line)));
        }
    })?;
    if !w.source_id.is_empty() && goals != fold.iter().filter(|d| goal_evidence(d)).map(payload).collect::<Vec<_>>() {
        bad.push(("native goal evidence changed".to_owned(), Value::from(0)));
    }
    bad.extend(texts);
    bad.extend(shape(fold, w.draft));
    Ok((n, bad))
}

pub fn shape(fold: &[Value], draft: bool) -> Vec<Violation> {
    let mut bad = Vec::new();
    let (mut uses, mut results) = (HashSet::new(), HashSet::new());
    for d in fold {
        for b in content(d).and_then(Value::as_array).into_iter().flatten() {
            match str_of(b, "type") {
                Some("tool_use") => { uses.insert(b.get("id").map(Value::to_string)); }
                Some("tool_result") => { results.insert(b.get("tool_use_id").map(Value::to_string)); }
                _ => {}
            }
        }
    }
    let open = uses.difference(&results).count();
    if open > 0 && !draft {
        bad.push(("tool_use without result".to_owned(), Value::from(open)));
    }
    let orphan = results.difference(&uses).count();
    if orphan > 0 {
        bad.push(("result without tool_use".to_owned(), Value::from(orphan)));
    }
    if fold.iter().any(|d| str_of(d, "subtype") == Some("compact_boundary")) {
        bad.push(("compact_boundary left".to_owned(), Value::from(0)));
    }
    let mut prev: Option<&Value> = None;
    for d in fold {
        if d.get("parentUuid").filter(|p| !p.is_null()) != prev {
            bad.push(("chain broken".to_owned(), d.get("uuid").cloned().unwrap_or(Value::Null)));
            break;
        }
        prev = d.get("uuid").filter(|u| truthy(Some(u))).or(prev);
    }
    let prompt = |x: &Value| -> f64 {
        ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().filter_map(|k| x.get(*k).and_then(Value::as_f64)).sum()
    };
    for d in fold {
        let Some(u) = d.get("message").and_then(|m| m.get("usage")).filter(|u| u.is_object()) else { continue };
        let its: Vec<&Value> = u.get("iterations").and_then(Value::as_array).into_iter().flatten()
            .filter(|x| matches!(str_of(x, "type"), Some("message" | "fallback_message"))).collect();
        if !its.is_empty() && prompt(u) != 0.0 && prompt(u) != its.iter().map(|x| prompt(x)).sum::<f64>() {
            bad.push(("usage top-level and its message iterations disagree".to_owned(), d.get("uuid").cloned().unwrap_or(Value::Null)));
        }
    }
    bad
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn verify_refuses_fifo_and_directory() {
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-foldverify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pipe = dir.join("pipe.jsonl");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status().unwrap();
        assert!(made.success());
        let empty = HashSet::new();
        let walked = Walked {
            source_id: "",
            hist_ids: &empty,
            dropped: &empty,
            narrated: &empty,
            summaries_dropped: false,
            draft: false,
        };
        assert!(verify(&pipe, 0, &[], &walked).is_err());
        assert!(verify(&dir, 0, &[], &walked).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
