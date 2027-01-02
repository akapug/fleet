//! Each criteria goal lives on the canonical task record (`follow.jsonl`) with `criteria_goal: true` and
//! `goal: {v: 1, words, words_ref, why, criteria_version, next_key, criteria, cards, card, card_rev, ...}`.
//! Approval flows through the owner's decision card book (`fleetd_chat::owner_cards::Cards`), and chat citations
//! resolve through `fleetd_chat::locate::locate_rows`.

use crate::clock::{now, parse_stamp};
use crate::goals::{append, Stop};
use crate::owner::truthy;
use crate::record::{closed, s, Record, Row};
use crate::settings::Settings;
use crate::verbs::{self, said, Say};
use crate::Tasks;
use fleetd_chat::owner_cards::{card_rev, By, Cards, Refused};
use fleetd_infra::duty::Roster;
use fleetd_infra::ownerwords::of_another;
use fleetd_infra::fs::{read_no_follow, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(crate) const USAGE: &str = "usage: fab goal add TITLE... --owner SEAT --words-ref REF (--act TEXT (--due WHEN|--recheck DUR) | --from ID) [--why TEXT] [--project NAME] [--priority RANK] [--force-new --because TEXT]\n       fab goal propose ID | revise ID | measure ID KEY --pass VALUE|--fail VALUE --how CMD [--ref REF]\n       fab goal report ID POST | supersede ID --owner-ref REF [--by ID]\n       fab goal show ID [--json] | list --criteria [--all|--done] [--json] | cycle [--since WHEN|--days N] [--json] | sync\n       fab goal reconcile --cursor SHA256 (refuses without changing custody; for a whole copy run `fleetd moved-in` before first start)\nadd reads WORDS: then CRITERIA: on stdin. Each criterion is '- outcome :: proof'; exactly one '-!' tests his why.\nrevise reads CRITERIA: only. Approval, evidence after that approval, closed children and an actual report are required for done.";

/// What one goal may hold, in characters. A goal is read whole on one owner card, so its words stay short.
/// Criteria: more than seven is no longer one goal.
const MAX_CRITERIA: usize = 7;
const TEXT_MAX: usize = 200;
const PROOF_MAX: usize = 300;
const WORDS_MAX: usize = 6000;
const REF_MAX: usize = 300;
const WHY_MAX: usize = 1200;
/// A measured value, and how it was measured.
const FIELD_MAX: usize = 600;
/// An owner card's context holds no more (the card's own bound).
const CARD_CONTEXT_MAX: usize = 4000;

fn check_field_max(text: &str, limit: usize, over: &str) -> Result<(), String> {
    if text.chars().count() > limit {
        Err(over.to_owned())
    } else {
        Ok(())
    }
}

struct Parsed {
    sub: String,
    words: Vec<String>,
    opts: BTreeMap<String, String>,
    switches: BTreeSet<String>,
}

fn flags_for(sub: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    Some(match sub {
        "add" => (
            &[
                "--owner", "--words-ref", "--why", "--from", "--project", "--because", "--act",
                "--due", "--recheck", "--priority",
            ],
            &["--force-new"],
        ),
        "propose" | "revise" | "report" | "sync" => (&[], &[]),
        "measure" => (&["--pass", "--fail", "--how", "--ref"], &[]),
        "supersede" => (&["--owner-ref", "--by"], &[]),
        "show" => (&[], &["--json"]),
        "list" => (&[], &["--criteria", "--all", "--done", "--json"]),
        "cycle" => (&["--since", "--days"], &["--json"]),
        "reconcile" => (&["--cursor"], &[]),
        _ => return None,
    })
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let Some((first, rest)) = args.split_first() else {
        return Err(USAGE.to_owned());
    };
    let Some((valued, switches)) = flags_for(first) else {
        return Err(USAGE.to_owned());
    };
    let mut opts = BTreeMap::new();
    let mut sw = BTreeSet::new();
    let mut words = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let word = &rest[i];
        i += 1;
        let (key, eq_val) = match word.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (word.as_str(), None),
        };
        if valued.contains(&key) {
            if opts.contains_key(key) {
                return Err(format!("{key} given twice"));
            }
            let value = match eq_val {
                Some(v) => v,
                None => {
                    if i >= rest.len() || rest[i].starts_with("--") {
                        return Err(format!("{key} wants a value"));
                    }
                    let v = rest[i].as_str();
                    i += 1;
                    v
                }
            };
            if value.trim().is_empty() {
                return Err(format!("{key} wants a nonempty value"));
            }
            opts.insert(key.to_owned(), value.to_owned());
        } else if switches.contains(&word.as_str()) {
            if !sw.insert(word.clone()) {
                return Err(format!("{word} given twice"));
            }
        } else if word.starts_with('-') {
            return Err(format!("unknown flag {word}"));
        } else {
            words.push(word.clone());
        }
    }
    Ok(Parsed { sub: first.clone(), words, opts, switches: sw })
}

#[derive(Clone)]
struct RawCriterion {
    text: String,
    proof: String,
    why_test: bool,
}

fn body_sections(body: Option<&str>, words: bool) -> Result<(String, Vec<RawCriterion>), String> {
    let mut section: Option<&str> = if words { None } else { Some("criteria") };
    let mut said_lines: Vec<&str> = Vec::new();
    let mut criteria: Vec<RawCriterion> = Vec::new();
    let mut saw: BTreeSet<&str> = BTreeSet::new();
    for line in body.unwrap_or("").lines() {
        let head = line.trim().to_ascii_uppercase();
        if head == "WORDS:" || head == "CRITERIA:" {
            let tag = if head == "WORDS:" { "words" } else { "criteria" };
            if saw.contains(tag) || (tag == "words" && (!words || section.is_some())) {
                return Err("WORDS: is fixed testimony; give it once before CRITERIA:".into());
            }
            saw.insert(tag);
            section = Some(tag);
        } else if section == Some("words") {
            said_lines.push(line);
        } else if !line.trim().is_empty() {
            let text = line.trim();
            if section != Some("criteria") || !text.starts_with('-') || !text.contains("::") {
                return Err("criterion requires '- outcome :: proof'".into());
            }
            let why = text.starts_with("-!");
            let after = &text[if why { 2 } else { 1 }..];
            let (outcome, proof) = after
                .split_once("::")
                .ok_or_else(|| "criterion requires '- outcome :: proof'".to_owned())?;
            if outcome.trim().is_empty() || proof.trim().is_empty() {
                return Err("criterion needs both an outcome and proof".into());
            }
            criteria.push(RawCriterion {
                text: outcome.trim().to_owned(),
                proof: proof.trim().to_owned(),
                why_test: why,
            });
        }
    }
    let joined = said_lines.join("\n").trim_matches('\n').to_owned();
    if words && joined.trim().is_empty() {
        return Err("no WORDS: a goal carries the owner's words verbatim".into());
    }
    Ok((joined, criteria))
}

fn build_criteria(
    parsed: &[RawCriterion],
    version: u64,
    prior: &[Value],
    mut next_key: u64,
) -> Result<(Vec<Value>, u64), String> {
    let why_count = parsed.iter().filter(|c| c.why_test).count();
    if parsed.is_empty() || parsed.len() > MAX_CRITERIA || why_count != 1 {
        return Err(format!("give at least one criterion, at most {MAX_CRITERIA}, exactly one marked -! for his why"));
    }
    let mut old_map: BTreeMap<(String, String, bool), Value> = BTreeMap::new();
    for c in prior {
        if let (Some(t), Some(p)) = (
            c.get("text").and_then(Value::as_str),
            c.get("proof").and_then(Value::as_str),
        ) {
            let w = c.get("why_test").and_then(Value::as_bool).unwrap_or(false);
            old_map.insert((t.to_owned(), p.to_owned(), w), c.clone());
        }
    }
    let mut out = Vec::with_capacity(parsed.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for c in parsed {
        check_field_max(c.text.as_str(), TEXT_MAX, "criterion text exceeds 200 characters")?;
        check_field_max(c.proof.as_str(), PROOF_MAX, "criterion proof exceeds 300 characters")?;
        if !seen.insert(c.text.to_lowercase()) {
            return Err("repeated criterion".into());
        }
        let key = (c.text.clone(), c.proof.clone(), c.why_test);
        if let Some(existing) = old_map.get(&key) {
            out.push(existing.clone());
        } else {
            out.push(json!({
                "key": format!("c{next_key}"),
                "text": c.text,
                "proof": c.proof,
                "why_test": c.why_test,
                "version": version,
                "evidence": [],
            }));
            next_key += 1;
        }
    }
    Ok((out, next_key))
}

fn open_cards(root: &Path, st: &Settings) -> Result<Cards, String> {
    let mut cards = Cards::new(root.join(&st.decisions_file), st.ledger);
    let mut names: Vec<String> = st
        .owner_names
        .iter()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        names.push("owner".to_owned());
    }
    cards.set_owner_names(names);
    cards.max_options = st.max_options;
    cards.citations = st.citations;
    cards.citation_due_h = st.citation_due_h;
    cards.refuse_commands = st.refuse_pasted_command;
    cards
        .book
        .read()
        .map_err(|why| format!("decision ledger UNKNOWN: {why}"))?;
    Ok(cards)
}

fn approved_at(goal: &Map<String, Value>, cards: &Cards) -> Option<f64> {
    let cid = goal.get("card").and_then(Value::as_str)?;
    let card = cards.book.rows.get(cid)?;
    let verdict = card.get("verdict").and_then(Value::as_object)?;
    let revision = card_rev(card)?;
    let v_rev = match verdict.get("rev") {
        None => 1,
        Some(v) => v.as_i64()?,
    };
    let g_rev = goal.get("card_rev")?.as_i64()?;
    let decided = card.get("status").and_then(Value::as_str) == Some("decided");
    let door = truthy(verdict.get("door"));
    // A person of a project may bear one of his names.
    let by_owner = !of_another(verdict)
        && verdict
            .get("by")
            .and_then(Value::as_str)
            .is_some_and(|b| cards.is_owner(b));
    let yes = verdict.get("choice").and_then(Value::as_str) == Some("yes");
    if decided && door && by_owner && yes && v_rev == revision && g_rev == revision {
        verdict.get("ts").and_then(Value::as_str).and_then(parse_stamp)
    } else {
        None
    }
}

fn latest_evidence(criterion: &Value) -> Option<&Map<String, Value>> {
    let ver = criterion.get("version")?;
    criterion
        .get("evidence")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_object)
        .rfind(|e| e.get("version") == Some(ver))
}

fn independent_why(criterion: &Value, accountable: &str, after: f64, author: Option<&str>) -> bool {
    let Some(ver) = criterion.get("version") else {
        return false;
    };
    let ev: Vec<&Map<String, Value>> = criterion
        .get("evidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|e| e.get("version") == Some(ver))
        .collect();
    if ev.last().is_none_or(|e| e.get("pass") != Some(&Value::Bool(true))) {
        return false;
    }
    let floor = ev
        .iter()
        .enumerate()
        .filter(|(_, e)| e.get("pass") != Some(&Value::Bool(true)))
        .map(|(i, _)| i + 1)
        .max()
        .unwrap_or(0);
    let same = |a: &str, b: Option<&str>| {
        b.is_some_and(|b| !b.is_empty() && a.trim().eq_ignore_ascii_case(b.trim()))
    };
    ev[floor..].iter().rev().any(|e| {
        let by = e.get("by").and_then(Value::as_str).unwrap_or("");
        let ts = e.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        e.get("pass") == Some(&Value::Bool(true))
            && ts >= after
            && !by.is_empty()
            && !same(by, Some(accountable))
            && !same(by, e.get("accountable").and_then(Value::as_str))
            && !same(by, author)
            && !same(by, e.get("author").and_then(Value::as_str))
    })
}

fn is_criteria_row(row: &Row) -> bool {
    row.get("goal")
        .and_then(Value::as_object)
        .and_then(|g| g.get("v"))
        .and_then(Value::as_i64)
        == Some(1)
}

fn goal_badge(row: &Row) -> String {
    let Some(goal) = row.get("goal").and_then(Value::as_object) else {
        return "[goal 0/0]".into();
    };
    let crit = goal
        .get("criteria")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let met = crit
        .iter()
        .filter(|c| latest_evidence(c).and_then(|e| e.get("pass")) == Some(&Value::Bool(true)))
        .count();
    let word = if truthy(goal.get("superseded")) {
        "superseded"
    } else if truthy(goal.get("report_ref")) {
        "done"
    } else {
        "goal"
    };
    format!("[{word} {met}/{}]", crit.len())
}

fn task_show_lines(row: &Row) -> Vec<String> {
    let Some(goal) = row.get("goal").and_then(Value::as_object) else {
        return Vec::new();
    };
    let card = goal
        .get("card")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("NOT FILED");
    let mut out = vec![
        format!(
            "{:<14} {} criteria v{}, card {card} — state and children: `fab goal show {}`",
            "goal",
            goal_badge(row),
            goal.get("criteria_version").and_then(Value::as_u64).unwrap_or(1),
            s(row, "id")
        ),
        format!("{:<14} {}", "said at", goal.get("words_ref").and_then(Value::as_str).unwrap_or("")),
        format!(
            "{:<14} {}",
            "why",
            goal.get("why")
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
                .unwrap_or("not recorded")
        ),
    ];
    for c in goal
        .get("criteria")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let key = c.get("key").and_then(Value::as_str).unwrap_or("");
        let why_tag = if truthy(c.get("why_test")) { " [why]" } else { "" };
        let text = c.get("text").and_then(Value::as_str).unwrap_or("");
        let proof = c.get("proof").and_then(Value::as_str).unwrap_or("");
        let tail = match latest_evidence(c) {
            None => String::new(),
            Some(e) => format!(
                " — latest {} {:?} by {}",
                if e.get("pass") == Some(&Value::Bool(true)) { "PASS" } else { "FAIL" },
                e.get("value").and_then(Value::as_str).unwrap_or(""),
                e.get("by").and_then(Value::as_str).unwrap_or("")
            ),
        };
        out.push(format!("{:<14} {key}{why_tag} {text} :: {proof}{tail}", "criterion"));
    }
    out
}

fn entry(r: &Record, row: &Row, cards: &Cards) -> Value {
    let rid = s(row, "id");
    let goal = row.get("goal").and_then(Value::as_object).cloned().unwrap_or_default();
    let approved = approved_at(&goal, cards);
    let criteria = goal
        .get("criteria")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let met = criteria
        .iter()
        .filter(|c| {
            let Some(ap) = approved else { return false };
            latest_evidence(c).is_some_and(|e| {
                e.get("pass") == Some(&Value::Bool(true))
                    && e.get("ts").and_then(Value::as_f64).unwrap_or(0.0) >= ap
            })
        })
        .count();
    let open_kids = verbs::open_children(r, rid);
    let state = if truthy(goal.get("superseded")) {
        "superseded"
    } else if truthy(goal.get("report_ref")) {
        "done"
    } else if !criteria.is_empty() && met == criteria.len() && open_kids.is_empty() {
        "criteria-measured"
    } else if approved.is_some() {
        "in-progress"
    } else {
        "proposed"
    };
    let card_val = goal
        .get("card")
        .and_then(Value::as_str)
        .and_then(|cid| cards.book.rows.get(cid))
        .map(|c| Value::Object(c.clone()))
        .unwrap_or(Value::Null);
    json!({
        "id": rid,
        "title": s(row, "title"),
        "accountable": s(row, "owner"),
        "state": state,
        "pct": [met, criteria.len()],
        "criteria_version": goal.get("criteria_version"),
        "card": card_val,
        "goal": Value::Object(goal),
        "children": {"open": open_kids.len(), "closed": 0, "rows": open_kids},
    })
}

/// The words and options of the card that asks the owner to approve `goal`, or why there can be none. A verb that writes the
/// goal first asks this first, so a refused card never leaves a goal behind that waits on it.
fn card_text(cards: &Cards, title: &str, goal: &Map<String, Value>) -> Result<(String, Vec<Value>), String> {
    let words = goal.get("words").and_then(Value::as_str).unwrap_or("");
    let crit_lines: Vec<String> = goal
        .get("criteria")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| {
            format!(
                "{} {} :: {}",
                if truthy(c.get("why_test")) { "-!" } else { "-" },
                c.get("text").and_then(Value::as_str).unwrap_or(""),
                c.get("proof").and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect();
    let context = format!("WORDS:\n{words}\n\nCRITERIA:\n{}", crit_lines.join("\n"));
    check_field_max(context.as_str(), CARD_CONTEXT_MAX, "criteria do not fit one owner card")?;
    let options = vec![json!({
        "key": "yes",
        "label": "Yes, done means these",
        "consequence": "Every criterion and child must pass, then report to the owner."
    })];
    match cards.pasted_command(title, &context, &options) {
        Some(why) => Err(why),
        None => Ok((context, options)),
    }
}

fn propose_card(
    t: &Tasks,
    r: &mut Record,
    cards: &mut Cards,
    row: &Row,
    by: &str,
    revise: bool,
) -> Result<(Row, bool), String> {
    let goal = row
        .get("goal")
        .and_then(Value::as_object)
        .ok_or_else(|| "row carries no criteria goal".to_owned())?;
    let rid = s(row, "id").to_owned();
    let version = goal.get("criteria_version").and_then(Value::as_u64).unwrap_or(1);
    let refs = vec![rid.clone(), format!("goal-criteria:v{version}")];
    let title = s(row, "title").to_owned();
    let owner = s(row, "owner").to_owned();
    let (context, options) = card_text(cards, &title, goal)?;

    let carries = |cand: &Row| {
        cand.get("title").and_then(Value::as_str) == Some(title.as_str())
            && cand.get("context").and_then(Value::as_str) == Some(context.as_str())
            && refs.iter().all(|rf| {
                cand.get("refs")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(rf.as_str())))
            })
    };

    let existing_cid = goal.get("card").and_then(Value::as_str).map(str::to_owned);
    let mut card: Option<Row> = existing_cid
        .as_deref()
        .and_then(|cid| cards.book.rows.get(cid).cloned());
    if card.is_none() {
        card = cards
            .book
            .rows
            .values()
            .filter(|c| {
                carries(c)
                    && matches!(
                        c.get("status").and_then(Value::as_str),
                        Some("open" | "decided")
                    )
            })
            .max_by(|a, b| {
                a.get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("ts").and_then(Value::as_str).unwrap_or(""))
            })
            .cloned();
    }

    let bound_card = if let Some(c) = card.as_ref().filter(|c| carries(c)) {
        if existing_cid.as_deref() == c.get("id").and_then(Value::as_str)
            && goal.get("card_rev").and_then(Value::as_i64) == card_rev(c)
        {
            return Ok((row.clone(), false));
        }
        c.clone()
    } else if let Some(c) = card
        .as_ref()
        .filter(|c| c.get("status").and_then(Value::as_str) == Some("open"))
    {
        if owner != by || c.get("asker").and_then(Value::as_str) != Some(by) {
            return Err("only the accountable card asker may revise these criteria".into());
        }
        if !revise {
            return Err("the card carries another criteria revision; revise to reconcile".into());
        }
        let cid = c.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        let rev = card_rev(c);
        match cards.revise(t.chat_port(), &cid, &context, options, &title, rev, By::seat(Some(by)), Some(refs), &Map::new()) {
            Ok((updated, _)) => updated,
            Err(Refused::Same(_)) => c.clone(),
            Err(why) => return Err(why.text().to_owned()),
        }
    } else {
        cards.file_decision(&title, &context, options, &owner, refs, Some(by.to_owned()), &Map::new())?
    };

    let cid = bound_card
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "criteria card not recorded".to_owned())?
        .to_owned();
    let rev = card_rev(&bound_card);
    let mut new = row.clone();
    let mut new_goal = goal.clone();
    new_goal.insert("card".into(), Value::from(cid.as_str()));
    new_goal.insert("card_rev".into(), rev.map(Value::from).unwrap_or(Value::Null));
    let mut history: Vec<Value> = new_goal
        .get("cards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !history.iter().any(|v| v.as_str() == Some(cid.as_str())) {
        history.push(Value::from(cid.as_str()));
    }
    new_goal.insert("cards".into(), Value::Array(history));
    new.insert("goal".into(), Value::Object(new_goal));
    let written = append(r, new, "revise", by, Value::from("propose criteria card"), Some(row.clone()), false)
        .map_err(|e| format!("card {cid} recorded; goal binding needs reconciliation: {}", stop_text(e)))?;
    Ok((written, true))
}

pub(crate) fn locate_chat_row(t: &Tasks, ref_id: &str, verb: &str) -> Result<(Row, String), String> {
    let store = t.chat_store();
    let located = fleetd_chat::locate::locate_rows(&store, &[ref_id.to_owned()], verb);
    let (rid, room) = located
        .into_iter()
        .next()
        .ok_or_else(|| format!("chat row not found: {ref_id}"))??;
    let checked = fleetd_chat::rows::read_checked_render(&store, &room);
    let found = checked
        .rows
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(rid.as_str()))
        .cloned()
        .ok_or_else(|| format!("chat row not found: {ref_id}"))?;
    Ok((found, room))
}

fn verify_owner_word(t: &Tasks, cards: &Cards, row: &Row, ref_id: &str) -> Result<Value, String> {
    check_field_max(ref_id, REF_MAX, "owner reference exceeds 300 characters")?;
    let goal = row
        .get("goal")
        .and_then(Value::as_object)
        .ok_or_else(|| "no criteria goal".to_owned())?;
    let cid = goal.get("card").and_then(Value::as_str).unwrap_or("");
    let card = cards.book.rows.get(cid);
    let revision = card.and_then(card_rev);
    let stamp = card
        .and_then(|c| c.get("rev_ts").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (revision == Some(1))
                .then(|| card.and_then(|c| c.get("ts").and_then(Value::as_str)))
                .flatten()
        });
    let threshold = revision
        .and_then(|_| stamp.and_then(parse_stamp))
        .ok_or_else(|| "criteria card revision time is UNKNOWN".to_owned())?;

    let at = if let Some(rest) = ref_id.strip_prefix("card:") {
        let (target_cid, stamp_filter) = rest
            .split_once('@')
            .map_or((rest, ""), |(c, s)| (c, s));
        let in_goal = goal
            .get("cards")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(target_cid)));
        if !in_goal {
            return Err("owner ref is not this goal's card".into());
        }
        let comments: Vec<&Map<String, Value>> = cards
            .book
            .rows
            .get(target_cid)
            .and_then(|c| c.get("comments"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter(|c| {
                truthy(c.get("door"))
                    && c.get("by").and_then(Value::as_str).is_some_and(|b| cards.is_owner(b))
                    && (stamp_filter.is_empty() || c.get("ts").and_then(Value::as_str) == Some(stamp_filter))
            })
            .collect();
        if comments.len() != 1 {
            return Err("owner ref is missing or ambiguous; a Yes verdict cannot replace or dispute a goal".into());
        }
        comments[0].get("ts").and_then(Value::as_str).and_then(parse_stamp)
    } else {
        let (found, _room) = locate_chat_row(t, ref_id, "fab goal")
            .map_err(|why| format!("owner ref did not resolve to his later authenticated post: {why}"))?;
        let chat_settings = fleetd_chat::settings::Settings::new(t.root());
        if !fleetd_chat::needs_act::owner_rail(&found, &chat_settings) || truthy(found.get("react")) {
            return Err(format!("owner ref did not resolve to his later authenticated post: {ref_id}"));
        }
        found.get("ts").and_then(Value::as_str).and_then(parse_stamp)
    };
    let Some(at) = at else {
        return Err("owner word must postdate the current criteria revision, not the words that asked for it".into());
    };
    if at <= threshold || goal.get("words_ref").and_then(Value::as_str) == Some(ref_id) {
        return Err("owner word must postdate the current criteria revision, not the words that asked for it".into());
    }
    if let Some(rep_ts) = goal
        .get("report")
        .and_then(|r| r.get("ts"))
        .and_then(Value::as_f64)
    {
        if at <= rep_ts {
            return Err("owner dispute must postdate the done report".into());
        }
    }
    Ok(json!({"ref": ref_id, "ts": at}))
}

/// The state this write moved the row through, when it moved one: the row it left, the row it landed as, and the
/// reason. `None` when the state stands, so a revise that only records evidence tells nobody. `prev_state` is read
/// before the append because the append moves the row it was read from.
fn moved(prev_state: &str, saved: &Row, reason: &str) -> Option<crate::goals::StateChange> {
    let to = s(saved, "state").to_owned();
    (!prev_state.is_empty() && prev_state != to).then(|| (saved.clone(), prev_state.to_owned(), to, reason.to_owned()))
}

/// Hand the write's state move to [`run`], which tells. `prev_state` is read before the append moves the row.
fn record(prev_state: &str, saved: &Row, reason: &str, state_change: &mut Option<crate::goals::StateChange>) {
    if let Some(change) = moved(prev_state, saved, reason) {
        *state_change = Some(change);
    }
}

fn stop_text(e: Stop) -> String {
    match e {
        Stop::No(why) | Stop::Same(why) => why,
        Stop::Held { why, .. } => why,
    }
}

fn encode_sorted(v: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(v, None, true)
}

fn bounded_goal_view_path(root: &Path) -> Result<PathBuf, String> {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let state = canon_root.join(".state");
    if let Ok(m) = std::fs::symlink_metadata(&state) {
        if m.file_type().is_symlink() {
            return Err(format!("linked estate path: {}", state.display()));
        }
    }
    let path = state.join("goal-view.json");
    if let Ok(m) = std::fs::symlink_metadata(&path) {
        if m.file_type().is_symlink() {
            return Err(format!("linked estate path: {}", path.display()));
        }
    }
    Ok(path)
}

pub(crate) fn run(
    t: &Tasks,
    args: &[String],
    seat: Option<&str>,
    roster: &dyn Roster,
    body: Option<&str>,
) -> (Say, Option<crate::goals::StateChange>) {
    let mut say = Say::default();
    let Some(by) = seat.filter(|s| !s.is_empty()) else {
        return (say.fail(2, "fab goal: author UNKNOWN; no seat key proved"), None);
    };
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(why) => return (say.fail(2, &format!("fab goal: {why}")), None),
    };
    let mut state_change = None;
    let res = execute(t, &parsed, by, roster, body, &mut say, &mut state_change);
    match res {
        Ok(()) => (say, state_change),
        Err(why) => (say.fail(2, &format!("fab goal: {why}")), None),
    }
}

/// native-only: goals, which only the native record holds
fn execute(
    t: &Tasks,
    p: &Parsed,
    by: &str,
    roster: &dyn Roster,
    body: Option<&str>,
    say: &mut Say,
    state_change: &mut Option<crate::goals::StateChange>,
) -> Result<(), String> {
    if p.sub == "reconcile" {
        if !p.words.is_empty() {
            return Err(USAGE.to_owned());
        }
        let cursor = p.opts.get("--cursor").ok_or_else(|| USAGE.to_owned())?;
        if cursor.len() != 64 || !cursor.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("--cursor requires a 64-hex SHA256 digest".into());
        }
        // The goal handler receives the seat name, not the caller row needed for
        // live seats.manage authorization. A cursor identifies state, not authority.
        return Err("native custody unchanged: this command cannot verify seats.manage authority or complete recovery; preserve the ledger, append chain and cursor for operator review. A state folder that was copied here whole opens with `fleetd moved-in`, before Fleet first starts in it".into());
    }

    t.with_record(|r| {
        r.refresh()?;
        let mut cards = open_cards(r.root(), &r.settings)?;
        match p.sub.as_str() {
            "list" | "cycle" | "sync" => {
                if !p.words.is_empty() || (p.switches.contains("--all") && p.switches.contains("--done")) {
                    return Err(USAGE.to_owned());
                }
                let mut selected: Vec<Value> = Vec::new();
                for row in r.items(true).into_iter().filter(|row| is_criteria_row(row)) {
                    let full_row;
                    let row = if r.is_cold(s(row, "id")) {
                        full_row = r.full(s(row, "id"))?;
                        full_row.as_ref().unwrap_or(row)
                    } else {
                        row
                    };
                    selected.push(entry(r, row, &cards));
                }
                if p.sub == "cycle" {
                    if p.opts.contains_key("--since") && p.opts.contains_key("--days") {
                        return Err("--since and --days are alternatives".into());
                    }
                    let since = if let Some(raw) = p.opts.get("--since") {
                        parse_stamp(raw).ok_or_else(|| "invalid cycle time window".to_owned())?
                    } else {
                        let days: f64 = match p.opts.get("--days") {
                            None => 1.0,
                            Some(raw) => raw.parse::<f64>().map_err(|_| "--days must be a number".to_owned())?,
                        };
                        if p.opts.contains_key("--days") && (!days.is_finite() || days <= 0.0) {
                            return Err("invalid cycle time window".into());
                        }
                        now() - days * 86_400.0
                    };
                    selected.retain(|e| {
                        e["goal"]["captured_ts"].as_f64().unwrap_or(0.0) >= since
                    });
                } else if p.sub != "sync" && !p.switches.contains("--all") {
                    let want_done = p.switches.contains("--done");
                    selected.retain(|e| {
                        matches!(e["state"].as_str(), Some("done" | "superseded")) == want_done
                    });
                }
                let mut goals_map = Map::new();
                for e in &selected {
                    if let Some(id) = e["id"].as_str() {
                        goals_map.insert(id.to_owned(), e.clone());
                    }
                }
                let doc = json!({"goals": Value::Object(goals_map)});
                if p.sub == "sync" {
                    let path = bounded_goal_view_path(r.root())?;
                    let mut proj = Map::new();
                    proj.insert("v".into(), json!(1));
                    proj.insert("goals".into(), doc["goals"].clone());
                    let projection = Value::Object(proj);
                    if let Ok((existing, _)) = read_no_follow(&path, 16 << 20, false) {
                        if fleetd_infra::json::decode::<Value>(&existing).ok().as_ref() == Some(&projection) {
                            say.out(&said("goal view", "current"));
                            return Ok(());
                        }
                    }
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| format!("create .state: {e}"))?;
                    }
                    let payload = format!("{}\n", encode_sorted(&projection));
                    replace_atomic(&path, payload.as_bytes(), ReplaceOptions { mode: 0o600 })
                        .map_err(|e| format!("write goal-view.json: {e}"))?;
                }
                if p.switches.contains("--json") {
                    say.out(&encode_sorted(&doc));
                } else if selected.is_empty() {
                    say.out("no owner-criteria goals");
                } else {
                    for e in &selected {
                        say.out(&format!(
                            "{} {} {}/{} {}",
                            e["id"].as_str().unwrap_or(""),
                            e["state"].as_str().unwrap_or(""),
                            e["pct"][0].as_u64().unwrap_or(0),
                            e["pct"][1].as_u64().unwrap_or(0),
                            e["title"].as_str().unwrap_or("")
                        ));
                    }
                }
                Ok(())
            }
            "add" => {
                let (Some(raw_owner), Some(words_ref)) =
                    (p.opts.get("--owner"), p.opts.get("--words-ref"))
                else {
                    return Err(USAGE.to_owned());
                };
                if p.words.is_empty() {
                    return Err(USAGE.to_owned());
                }
                if p.opts.contains_key("--from") {
                    if ["--act", "--due", "--recheck", "--priority"]
                        .iter()
                        .any(|k| p.opts.contains_key(*k))
                    {
                        return Err(
                            "--from preserves the existing act and clock; do not replace them during capture"
                                .into(),
                        );
                    }
                } else if !p.opts.contains_key("--act")
                    || !(p.opts.contains_key("--due") || p.opts.contains_key("--recheck"))
                {
                    return Err(
                        "new criteria work requires --act TEXT and --due WHEN or --recheck DUR"
                            .into(),
                    );
                }
                let owner = raw_owner.trim_start_matches('@');
                if roster.known(owner) != Some(true) || cards.is_owner(owner) {
                    return Err(
                        "--owner must name a known accountable seat, not the owner or an unknown roster"
                            .into(),
                    );
                }
                let (words_text, parsed_criteria) = body_sections(body, true)?;
                check_field_max(words_text.as_str(), WORDS_MAX, "goal words exceed 6000 characters")?;
                check_field_max(words_ref.as_str(), REF_MAX, "goal ref exceeds 300 characters")?;
                if let Some(w) = p.opts.get("--why") {
                    check_field_max(w, WHY_MAX, "goal why exceeds 1200 characters")?;
                }
                let (criteria, next_key) = build_criteria(&parsed_criteria, 1, &[], 1)?;
                if p.switches.contains("--force-new") && !p.opts.contains_key("--because") {
                    return Err("--force-new requires --because".into());
                }
                let title = p.words.join(" ");
                if !p.switches.contains("--force-new")
                    && !p.opts.contains_key("--from")
                    && r.items(false).iter().any(|row| s(row, "title") == title)
                {
                    return Err(
                        "existing open row has that title; use --from or --force-new --because"
                            .into(),
                    );
                }
                let old = match p.opts.get("--from") {
                    Some(from_id) => {
                        let found = r.full(from_id)?;
                        let valid = found.as_ref().is_some_and(|row| {
                            !closed(row)
                                && !is_criteria_row(row)
                                && s(row, "owner").eq_ignore_ascii_case(owner)
                        });
                        if !valid {
                            return Err(
                                "--from must name an open owner-origin task held by the same accountable seat"
                                    .into(),
                            );
                        }
                        found
                    }
                    None => None,
                };
                if let Some(proj) = p.opts.get("--project") {
                    let moved = crate::update::moved_project(r.root(), proj)
                        .map_err(|_| "unknown --project".to_owned())?;
                    if let Some(existing) = &old {
                        let today = crate::custodyserve::Today::of(r.root());
                        let cur_proj = today.name(s(existing, "project"));
                        if !cur_proj.is_empty() && cur_proj != moved {
                            return Err("--from belongs to another project".into());
                        }
                    }
                }
                let goal_obj = json!({
                    "v": 1,
                    "words": words_text,
                    "words_ref": words_ref,
                    "why": p.opts.get("--why").map(String::as_str),
                    "criteria_version": 1,
                    "next_key": next_key,
                    "criteria": criteria,
                    "cards": [],
                    "card": Value::Null,
                    "card_rev": Value::Null,
                    "captured_by": by,
                    "captured_ts": now(),
                    "report_ref": Value::Null,
                    "report": Value::Null,
                    "superseded": Value::Null,
                });
                let carded = old.as_ref().map_or(title.as_str(), |row| s(row, "title"));
                card_text(&cards, carded, goal_obj.as_object().expect("made as one"))?;
                let written = if let Some(existing) = old {
                    let mut new = existing.clone();
                    new.insert("criteria_goal".into(), Value::Bool(true));
                    new.insert("goal".into(), goal_obj);
                    append(r, new, "revise", by, Value::from("capture criteria goal"), Some(existing), false)
                        .map_err(stop_text)?
                } else {
                    let mut fields = Map::new();
                    fields.insert("title".into(), Value::from(title));
                    fields.insert("owner".into(), Value::from(owner));
                    if let Some(act) = p.opts.get("--act") {
                        fields.insert("next".into(), Value::from(act.as_str()));
                    }
                    if let Some(due) = p.opts.get("--due") {
                        fields.insert("due".into(), Value::from(due.as_str()));
                    }
                    if let Some(recheck) = p.opts.get("--recheck") {
                        fields.insert("recheck".into(), Value::from(recheck.as_str()));
                    }
                    if let Some(prio) = p.opts.get("--priority") {
                        fields.insert("priority".into(), Value::from(prio.as_str()));
                    }
                    if let Some(proj) = p.opts.get("--project") {
                        let moved = crate::update::moved_project(r.root(), proj)?;
                        fields.insert("about".into(), Value::from(moved.as_str()));
                        fields.insert("project".into(), Value::from(moved));
                    }
                    let at = now();
                    let mut rec = verbs::admit(r, "task", &fields, by, at, roster)?;
                    rec.insert("criteria_goal".into(), Value::Bool(true));
                    rec.insert("goal".into(), goal_obj);
                    let top = r
                        .ids()
                        .filter_map(|id| id.strip_prefix("task/"))
                        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                        .filter_map(|n| n.parse::<u64>().ok())
                        .max()
                        .unwrap_or(0);
                    rec.insert("id".into(), Value::from(format!("task/{}", top + 1)));
                    append(r, rec, "add", by, Value::Null, None, false).map_err(stop_text)?
                };
                let (proposed, _) = propose_card(t, r, &mut cards, &written, by, false)?;
                let card_id = proposed
                    .get("goal")
                    .and_then(|g| g.get("card"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                say.out(&format!("{} captured; criteria card {card_id}", s(&proposed, "id")));
                Ok(())
            }
            sub => {
                let expected = if matches!(sub, "measure" | "report") { 2 } else { 1 };
                if p.words.len() != expected {
                    return Err(USAGE.to_owned());
                }
                let rid = &p.words[0];
                let Some(row) = r.full(rid)?.filter(is_criteria_row) else {
                    return Err(format!("no owner-criteria goal {rid}"));
                };
                if sub == "show" {
                    let e = entry(r, &row, &cards);
                    if p.switches.contains("--json") {
                        say.out(&encode_sorted(&e));
                    } else {
                        say.out(&format!(
                            "{} {} {} {}/{}",
                            s(&row, "id"),
                            s(&row, "title"),
                            e["state"].as_str().unwrap_or(""),
                            e["pct"][0].as_u64().unwrap_or(0),
                            e["pct"][1].as_u64().unwrap_or(0)
                        ));
                        say.out(&format!(
                            "WORDS: {}",
                            row["goal"]["words"].as_str().unwrap_or("")
                        ));
                        for line in task_show_lines(&row) {
                            say.out(&line);
                        }
                    }
                    return Ok(());
                }
                let goal = row
                    .get("goal")
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or_else(|| format!("no owner-criteria goal {rid}"))?;
                if truthy(goal.get("superseded")) {
                    return Err("goal superseded; no further writes".into());
                }
                match sub {
                    "propose" => {
                        let (_, changed) = propose_card(t, r, &mut cards, &row, by, false)?;
                        if !changed {
                            say.out(&said(s(&row, "id"), "bound to this criteria card"));
                            return Ok(());
                        }
                        say.out(&format!("{} propose recorded", s(&row, "id")));
                        Ok(())
                    }
                    "revise" => {
                        if truthy(goal.get("report_ref")) {
                            return Err("goal already reported done".into());
                        }
                        let card = goal
                            .get("card")
                            .and_then(Value::as_str)
                            .and_then(|cid| cards.book.rows.get(cid));
                        let open_other = card.is_some_and(|c| {
                            c.get("status").and_then(Value::as_str) == Some("open")
                                && c.get("asker").and_then(Value::as_str) != Some(by)
                        });
                        if s(&row, "owner") != by || open_other {
                            return Err("only the accountable card asker may revise these criteria".into());
                        }
                        let (_, parsed_crit) = body_sections(body, false)?;
                        let cur_ver = goal.get("criteria_version").and_then(Value::as_u64).unwrap_or(1);
                        let cur_next = goal.get("next_key").and_then(Value::as_u64).unwrap_or(1);
                        let prior = goal
                            .get("criteria")
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let (revised, next_key) =
                            build_criteria(&parsed_crit, cur_ver + 1, prior, cur_next)?;
                        if revised == prior {
                            if card.is_some_and(|c| goal.get("card_rev").and_then(Value::as_i64) == card_rev(c)) {
                                say.out(&said(s(&row, "id"), "at these criteria"));
                                return Ok(());
                            }
                            propose_card(t, r, &mut cards, &row, by, true)?;
                            say.out(&format!("{} criteria card reconciled", s(&row, "id")));
                            return Ok(());
                        }
                        let mut new = row.clone();
                        let mut new_goal = goal;
                        new_goal.insert("criteria".into(), Value::Array(revised));
                        new_goal.insert("next_key".into(), Value::from(next_key));
                        new_goal.insert("criteria_version".into(), Value::from(cur_ver + 1));
                        new_goal.insert("card_rev".into(), Value::Null);
                        card_text(&cards, s(&row, "title"), &new_goal)?;
                        new.insert("goal".into(), Value::Object(new_goal));
                        let saved = append(r, new, "revise", by, Value::from("revise criteria"), Some(row), false)
                            .map_err(stop_text)?;
                        propose_card(t, r, &mut cards, &saved, by, true)?;
                        say.out(&format!("{} revise recorded", s(&saved, "id")));
                        Ok(())
                    }
                    "measure" => {
                        let has_pass = p.opts.contains_key("--pass");
                        let has_fail = p.opts.contains_key("--fail");
                        let how = p.opts.get("--how");
                        if has_pass == has_fail || how.is_none() {
                            return Err("measure requires exactly one --pass/--fail and --how".into());
                        }
                        let key = &p.words[1];
                        let val_str = if has_pass {
                            p.opts["--pass"].as_str()
                        } else {
                            p.opts["--fail"].as_str()
                        };
                        let how_str = how.unwrap().as_str();
                        let ref_opt = p.opts.get("--ref").map(String::as_str);
                        check_field_max(
                            val_str,
                            FIELD_MAX,
                            &format!("{} exceeds 600 characters", if has_pass { "--pass" } else { "--fail" }),
                        )?;
                        check_field_max(how_str, FIELD_MAX, "--how exceeds 600 characters")?;
                        if let Some(rf) = ref_opt {
                            check_field_max(rf, REF_MAX, "--ref exceeds 300 characters")?;
                        }
                        let mut new = row.clone();
                        let mut new_goal = goal.clone();
                        let approved = approved_at(&new_goal, &cards);
                        if truthy(new_goal.get("report_ref")) && !has_pass {
                            let rf = ref_opt.ok_or_else(|| {
                                "reopening done requires --fail --ref to his later word".to_owned()
                            })?;
                            let said_word = verify_owner_word(t, &cards, &row, rf)?;
                            let mut reopen_item = said_word.as_object().cloned().unwrap_or_default();
                            reopen_item.insert("key".into(), Value::from(key.as_str()));
                            reopen_item.insert("report_ref".into(), new_goal.get("report_ref").cloned().unwrap_or(Value::Null));
                            let mut reopened = new_goal
                                .get("reopened")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            reopened.push(Value::Object(reopen_item));
                            new_goal.insert("reopened".into(), Value::Array(reopened));
                            new_goal.insert("report_ref".into(), Value::Null);
                            new_goal.insert("report".into(), Value::Null);
                            new.insert("state".into(), Value::from("active"));
                        }
                        let mut crits = new_goal
                            .get("criteria")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let Some(target) = crits
                            .iter_mut()
                            .find(|c| c.get("key").and_then(Value::as_str) == Some(key.as_str()))
                        else {
                            return Err("no such criterion".into());
                        };
                        let ver = target.get("version").cloned().unwrap_or_else(|| json!(1));
                        let ev_entry = json!({
                            "version": ver,
                            "value": val_str,
                            "how": how_str,
                            "ref": ref_opt,
                            "by": by,
                            "ts": now(),
                            "accountable": s(&row, "owner"),
                            "author": new_goal.get("captured_by").cloned().unwrap_or(Value::Null),
                            "pre_approval": approved.is_none(),
                            "pass": has_pass,
                        });
                        if let Some(arr) = target.get_mut("evidence").and_then(Value::as_array_mut) {
                            arr.push(ev_entry);
                        } else if let Some(obj) = target.as_object_mut() {
                            obj.insert("evidence".into(), Value::Array(vec![ev_entry]));
                        }
                        new_goal.insert("criteria".into(), Value::Array(crits));
                        new.insert("goal".into(), Value::Object(new_goal));
                        let prev_state = s(&row, "state").to_owned();
                        let saved = append(r, new, "revise", by, Value::from(format!("measure {key}")), Some(row), false)
                            .map_err(stop_text)?;
                        record(&prev_state, &saved, &format!("measure {key}"), state_change);
                        say.out(&format!("{} measure recorded", s(&saved, "id")));
                        Ok(())
                    }
                    "supersede" => {
                        let owner_ref = p
                            .opts
                            .get("--owner-ref")
                            .ok_or_else(|| "supersede requires --owner-ref".to_owned())?;
                        let said_word = verify_owner_word(t, &cards, &row, owner_ref)?;
                        if let Some(by_id) = p.opts.get("--by") {
                            if by_id == s(&row, "id") || r.get(by_id).is_none() {
                                return Err("--by must name another existing task".into());
                            }
                        }
                        let mut new = row.clone();
                        let mut new_goal = goal;
                        new_goal.insert(
                            "superseded".into(),
                            json!({
                                "owner_ref": owner_ref,
                                "owner_said": said_word,
                                "by": p.opts.get("--by").map(String::as_str),
                            }),
                        );
                        new.insert("goal".into(), Value::Object(new_goal));
                        new.insert("state".into(), Value::from("abandoned"));
                        new.insert("closed".into(), json!({"why": format!("superseded ({owner_ref})"), "by": by, "at": now(), "rank": "told"}));
                        let reason = format!("superseded ({owner_ref})");
                        let prev_state = s(&row, "state").to_owned();
                        let saved = append(r, new, "abandoned", by, Value::from(reason.clone()), Some(row), false)
                            .map_err(stop_text)?;
                        record(&prev_state, &saved, &reason, state_change);
                        say.out(&format!("{} supersede recorded", s(&saved, "id")));
                        Ok(())
                    }
                    "report" => {
                        if by != s(&row, "owner") {
                            return Err("only the accountable seat may report this goal".into());
                        }
                        let post_ref = &p.words[1];
                        check_field_max(post_ref, REF_MAX, "report reference exceeds 300 characters")?;
                        let (post, room) = locate_chat_row(t, post_ref, "fab goal report")
                            .map_err(|_| "report must resolve to the accountable seat's actual chat post".to_owned())?;
                        if post.get("from").and_then(Value::as_str) != Some(by) || truthy(post.get("react")) {
                            return Err("report must resolve to the accountable seat's actual chat post".into());
                        }
                        let post_id = post.get("id").and_then(Value::as_str).unwrap_or(post_ref);
                        if goal.get("report_ref").and_then(Value::as_str) == Some(post_id) {
                            say.out(&said(s(&row, "id"), "reported with this post"));
                            return Ok(());
                        }
                        let e = entry(r, &row, &cards);
                        if e["state"].as_str() != Some("criteria-measured") {
                            return Err("report requires the owner's Yes at this revision, all criteria measured after it and all children closed".into());
                        }
                        let crits = goal
                            .get("criteria")
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let Some(why_crit) = crits.iter().find(|c| truthy(c.get("why_test"))) else {
                            return Err("the why-criterion must be re-run by a seat other than the accountable seat".into());
                        };
                        let ap = approved_at(&goal, &cards).unwrap_or(0.0);
                        let author = goal.get("captured_by").and_then(Value::as_str);
                        if !independent_why(why_crit, s(&row, "owner"), ap, author) {
                            return Err("the why-criterion must be re-run by a seat other than the accountable seat".into());
                        }
                        let post_ts = post.get("ts").and_then(Value::as_str).and_then(parse_stamp).unwrap_or(0.0);
                        let latest_ts = crits
                            .iter()
                            .filter_map(|c| latest_evidence(c).and_then(|ev| ev.get("ts")).and_then(Value::as_f64))
                            .fold(0.0_f64, f64::max);
                        if post_ts < latest_ts {
                            return Err("report post predates the measurements".into());
                        }
                        let mut new = row.clone();
                        let mut new_goal = goal;
                        new_goal.insert("report_ref".into(), Value::from(post_id));
                        new_goal.insert("report".into(), json!({"ref": post_id, "by": by, "ts": now(), "room": room}));
                        new.insert("goal".into(), Value::Object(new_goal));
                        new.insert("state".into(), Value::from("done"));
                        new.insert("closed".into(), json!({"why": format!("reported {post_id}"), "by": by, "at": now(), "rank": "told"}));
                        let reason = format!("reported {post_id}");
                        let prev_state = s(&row, "state").to_owned();
                        let saved = append(r, new, "done", by, Value::from(reason.clone()), Some(row), false)
                            .map_err(stop_text)?;
                        record(&prev_state, &saved, &reason, state_change);
                        say.out(&format!("{} report recorded", s(&saved, "id")));
                        Ok(())
                    }
                    _ => Err(USAGE.to_owned()),
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: refusal: a goal counts as approved by the owner although another person of his name pressed
    #[test]
    fn a_goal_is_approved_by_the_owner_and_by_nobody_who_bears_his_name() {
        let mut cards = Cards::new(std::env::temp_dir().join(format!("goal-by-{}", std::process::id())), Default::default());
        cards.set_owner_names(["sam".to_owned()]);
        let goal = json!({"card": "c1", "card_rev": 1});
        let mut approved = |more: Value| {
            let mut verdict = json!({"choice": "yes", "by": "sam", "door": "web", "ts": "2026-12-30T10:00:00Z", "rev": 1});
            verdict.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            cards.book.rows.insert("c1".to_owned(), json!({"id": "c1", "status": "decided", "rev": 1, "verdict": verdict}).as_object().unwrap().clone());
            approved_at(goal.as_object().unwrap(), &cards).is_some()
        };
        assert!(approved(json!({})));
        assert!(!approved(json!({"person": {"id": "sam", "name": "Sam", "role": "member", "by": "local_project"}, "project": "lantern"})));
    }
}
