
use crate::argv::{self, Arity, Flag};
use crate::verbs::Say;
use fleetd_chat::names::recipient_matches;
use fleetd_infra::text::repr;
use serde_json::{json, Map, Value};

const REVIEW: &str = "fab review done <row-id-prefix> clean|concur|fix [--patch-tip SHA] [--finding TEXT]... <evidence...>";
const DISPATCH: &str = "usage: fab dispatch verdict <row-id-prefix> <tip> --concur|--fix [--measured|--inferred|--unverified] [--patch-tip SHA] [--finding TEXT]... [--reviewer-model M --reviewer-run R [--author-model A]] <evidence...>";
const FLAGS: &[Flag] = &[
    Flag("--patch-tip", "patch_tip", Arity::Value),
    Flag("--finding", "findings", Arity::Many),
    Flag("--concur", "concur", Arity::Switch),
    Flag("--fix", "fix", Arity::Switch),
    Flag("--measured", "measured", Arity::Switch),
    Flag("--inferred", "inferred", Arity::Switch),
    Flag("--unverified", "unverified", Arity::Switch),
    Flag("--reviewer-model", "reviewer_model", Arity::Value),
    Flag("--reviewer-run", "reviewer_run", Arity::Value),
    Flag("--author-model", "author_model", Arity::Value),
];

pub(super) struct Request {
    pub(super) prefix: String,
    tip: Option<String>,
    fields: Map<String, Value>,
}

fn clean(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Dispatch reads only a contiguous option prefix. Review extracts patch and findings anywhere
/// before `--`. In either case remove just the separator immediately before the evidence.
fn parts(rest: &[String], flags: &[Flag], review: bool) -> Result<(Map<String, Value>, Vec<String>), String> {
    let mut seen = std::collections::HashSet::new();
    let mut cut = 0;
    while let Some(word) = rest.get(cut) {
        if word == "--" { break; }
        let Some(Flag(_, key, arity)) = flags.iter().find(|f| f.0 == word) else {
            if review {
                cut += 1;
                continue;
            }
            if word.starts_with("--") { return Err(format!("unknown argument {}", repr(word))); }
            break;
        };
        if *arity != Arity::Many && !seen.insert(key) { return Err(format!("{word} repeated")); }
        cut += 1;
        if *arity != Arity::Switch {
            if rest.get(cut).is_none_or(|v| v.starts_with("--")) {
                return Err(format!("{word} needs a value"));
            }
            cut += 1;
        }
    }
    let (fields, mut evidence) = argv::take(&rest[..cut], flags)?;
    if evidence.is_empty() && rest.get(cut).is_some_and(|s| s == "--") { cut += 1; }
    evidence.extend_from_slice(&rest[cut..]);
    Ok((fields, evidence))
}

pub(super) fn parse(verb: &str, args: &[String]) -> Result<Request, Say> {
    let review = verb == "fab review";
    if argv::asks_help(args) {
        return Err(if review { super::say_line(&format!("usage: {REVIEW}")) } else { super::say_line(DISPATCH) });
    }
    let usage = || Say::default().fail(2, if review { REVIEW } else { DISPATCH });
    let [sub, prefix, third, rest @ ..] = args else { return Err(usage()) };
    let flags = match (verb, sub.as_str(), third.as_str()) {
        ("fab review", "done", "clean" | "concur" | "fix") => &FLAGS[..2],
        ("fab dispatch", "verdict", _) => FLAGS,
        _ => return Err(usage()),
    };
    let (mut fields, evidence) = parts(rest, flags, review)
        .map_err(|why| Say::default().fail(2, &format!("{verb}: {why}")))?;
    let polarity = if review {
        if third == "fix" { "fix" } else { "concur" }
    } else {
        match (fields.remove("concur"), fields.remove("fix")) {
            (Some(_), None) => "concur",
            (None, Some(_)) => "fix",
            _ => return Err(usage()),
        }
    };
    for basis in ["measured", "inferred", "unverified"] {
        if fields.remove(basis).is_some() && fields.insert("basis".into(), json!(basis)).is_some() {
            return Err(usage());
        }
    }
    if evidence.is_empty() { return Err(usage()); }
    let tip = (!review).then(|| third.clone());
    let refuse = |why| refusal(tip.is_some(), why);
    let evidence = clean(&evidence.join(" "));
    if evidence.is_empty() { return Err(refuse("a verdict names its evidence")); }
    let model = super::truthy(fields.get("reviewer_model"));
    if model != super::truthy(fields.get("reviewer_run")) {
        return Err(refuse("a model's read names both --reviewer-model and --reviewer-run"));
    }
    if model {
        fields.entry("author_model").or_insert(Value::Null);
    } else {
        for key in ["author_model", "reviewer_model", "reviewer_run"] { fields.remove(key); }
    }
    if let Some(Value::Array(findings)) = fields.get_mut("findings") {
        for finding in findings {
            let text = clean(finding.as_str().unwrap_or_default());
            if text.is_empty() { return Err(refuse("a finding needs nonblank text")); }
            *finding = Value::String(text);
        }
        if polarity != "fix" { return Err(refuse("findings require a fix verdict (--fix)")); }
    }
    fields.insert("verdict_ref".into(), Value::String(evidence));
    fields.insert("polarity".into(), json!(polarity));
    Ok(Request { prefix: prefix.clone(), tip, fields })
}

fn refusal(dispatch: bool, why: &str) -> Say {
    let verb = if dispatch { "fab dispatch verdict" } else { "fab review" };
    Say::default().fail(1, &format!("{verb}: {why}"))
}

fn shown(text: &str) -> String { text.chars().take(12).collect() }

pub(super) fn verify(seat: &str, row: &Value, patch: &str, words: &[String]) -> Result<Value, Say> {
    let refuse = |why: &str| Say::default().fail(1, &format!("fab dispatch verify: {why}"));
    let words = match words { [sep, rest @ ..] if sep == "--" => rest, _ => words };
    let evidence = clean(&words.join(" "));
    if evidence.is_empty() { return Err(refuse("name the evidence for this patch")); }
    let seq = row["seq"].as_u64().and_then(|n| n.checked_add(1)).ok_or_else(|| refuse("invalid row sequence"))?;
    let ev = json!({"v":4,"event":"author-verification","id":row["id"],"seq":seq,"ts":super::now_ts(),
        "sender":seat,"patch_tip":patch,"evidence":evidence});
    super::reviewrows::check_verification(row, &ev).map_err(refuse)?;
    if !row["author_verification"].is_null() {
        return Err(super::say_line(&format!("patch {patch} already verified; nothing was written")));
    }
    Ok(ev)
}

impl Request {
    pub(super) fn prepare(&self, seat: &str, row: &Value) -> Result<Value, Say> {
        let refuse = |why: &str| refusal(self.tip.is_some(), why);
        let id = row["id"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| refuse("row has no id"))?;
        let short = shown(id);
        let seq = match row.get("seq") {
            None | Some(Value::Null) => 1,
            Some(n) => n.as_u64().and_then(|n| n.checked_add(1)).ok_or_else(|| refuse("invalid row sequence"))?,
        };
        let head = row["tip"].as_str().unwrap_or_default();
        let tip = self.tip.as_deref().unwrap_or(head);
        let recipient = row["recipient"].as_str().unwrap_or_default();
        let model = self.fields.contains_key("reviewer_model");
        let mut ev = Value::Object(self.fields.clone());
        ev["id"] = json!(id);
        ev["seq"] = json!(seq);
        ev["ts"] = json!(super::now_ts());
        ev["reviewed_tip"] = json!(head);
        ev["sender"] = json!(seat);
        if super::truthy(row.get("land_ticket")) {
            if self.tip.as_deref() != Some(head) {
                return Err(refuse("a land review requires fab dispatch verdict with the full reviewed tip"));
            }
            super::reviewrows::check_land_read(row, &ev).map_err(refuse)?;
        }
        if !model && !recipient_matches(seat, recipient) {
            return self.unbound(row, ev, seat, format!("row {short} is addressed to {recipient}, and its read is that seat's to record; you are {seat}. A model run's read names --reviewer-model and --reviewer-run"));
        }
        if let Some(status @ ("closed" | "cancelled")) = row["status"].as_str() {
            return Err(refuse(&format!("row {short} is {status}: nothing was recorded")));
        }
        if tip.is_empty() || !head.starts_with(tip) {
            ev["reviewed_tip"] = json!(tip);
            return self.unbound(row, ev, seat, format!("row {short} reads {}, not {tip}: a verdict binds the exact tip", shown(head)));
        }
        let fields = ev.as_object_mut().unwrap();
        fields.entry("basis").or_insert_with(|| json!("measured"));
        fields.entry("patch_tip").or_insert(Value::Null);
        if !model && row["status"] == "verdict" && !super::truthy(row.get("retracted"))
            && !super::truthy(row.get("cancelled_after_read"))
            && ["polarity", "reviewed_tip", "verdict_ref", "patch_tip", "basis"].iter().all(|k| row[*k] == ev[*k])
            && row["findings"].as_array().map(Vec::as_slice).unwrap_or_default()
                == ev["findings"].as_array().map(Vec::as_slice).unwrap_or_default()
        {
            let polarity = ev["polarity"].as_str().unwrap().to_ascii_uppercase();
            return Err(super::say_line(&format!("row {short}: already {polarity} at {}: nothing was written and nobody was told", shown(head))));
        }
        ev["event"] = json!("verdict");
        ev["v"] = json!(4);
        Ok(ev)
    }

    fn unbound(&self, row: &Value, mut ev: Value, seat: &str, why: String) -> Result<Value, Say> {
        const KEPT: &[&str] = &[
            "reviewed_tip", "polarity", "basis", "verdict_ref", "patch_tip", "no_patch_because", "recorded_by",
            "findings", "findings_carried", "notes", "design_findings", "worse_than_main_paths",
        ];
        let fields = ev.as_object_mut().unwrap();
        fields.retain(|k, v| !matches!(k.as_str(), "sender" | "reviewer_model" | "reviewer_run" | "author_model") && super::truthy(Some(v)));
        ev["event"] = json!("unbound-verdict");
        ev["v"] = json!(3);
        ev["refused"] = json!(clean(&why));
        ev["recorded_by"] = json!(seat);
        let id = shown(row["id"].as_str().unwrap());
        let reason = why.trim_end_matches(['.', ' ']);
        if super::reviewrows::unbound(row, &ev, false).is_none() {
            return Err(refusal(self.tip.is_some(), &format!("{reason}. The review's findings were NOT kept on dispatch {id}: the record would not read back, so nothing was recorded; keep them yourself and run this same verdict again once the refusal above is cured")));
        }
        if row["unbound_verdicts"].as_array().is_some_and(|kept| {
            kept.iter().any(|prior| KEPT.iter().all(|k| prior[*k] == ev[*k]))
        }) {
            return Err(refusal(self.tip.is_some(), &format!("{reason}. THE REVIEW IS KEPT, NOT LOST (task/48): its findings, note and evidence are already recorded on dispatch {id} as an UNBOUND verdict, which authorizes nothing — `fab dispatch show {id}` prints them. Once the refusal above is cured, run this same verdict again to bind it")));
        }
        Ok(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn row() -> Value {
        json!({"id":"row-1234567890", "tip":TIP, "seq":4, "recipient":"@SEAT-X", "status":"open"})
    }

    fn request(words: &[&str]) -> Result<Request, Say> {
        let verb = if words[0] == "done" { "fab review" } else { "fab dispatch" };
        parse(verb, &words.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn read(words: &[&str]) -> Request {
        request(words).unwrap_or_else(|s| panic!("{:?}", s.notes()))
    }

    fn event(req: &Request, seat: &str, row: &Value) -> Value {
        req.prepare(seat, row).unwrap_or_else(|s| panic!("{:?} {:?}", s.lines(), s.notes()))
    }

    #[test]
    fn evidence_is_not_a_second_option_list() {
        let req = read(&["verdict", "row", "aaa", "--concur", "read\n  it", "--unverified", "--finding", "literal"]);
        assert_eq!(req.prefix, "row");
        let ev = event(&req, "seat-x", &row());
        assert!(fleetd_infra::time::strict_ts_epoch(ev["ts"].as_str().unwrap()).is_some());
        assert_eq!(ev, json!({"v":4,"event":"verdict","seq":5,"id":row()["id"],"ts":ev["ts"],
            "sender":"seat-x","reviewed_tip":TIP,"verdict_ref":"read it --unverified --finding literal",
            "polarity":"concur","basis":"measured","patch_tip":null}));
        for words in [
            &["verdict","row",TIP,"--fix","--","--unverified","--","literal"][..],
            &["done","row","clean","--","--unverified","--","literal"],
        ] {
            assert_eq!(event(&read(words), "seat-x", &row())["verdict_ref"], "--unverified -- literal");
        }
    }

    #[test]
    fn malformed_flags_and_missing_or_inconsistent_evidence_refuse() {
        for words in [
            &["done","row","fix"][..], &["done","row","other","proof"],
            &["verdict","row",TIP,"--fix","--concur","proof"],
            &["verdict","row",TIP,"--fix","--inferred","--measured","proof"],
            &["verdict","row",TIP,"--fix","--fix","proof"],
            &["verdict","row",TIP,"--other","--fix","proof"],
            &["verdict","row",TIP,"--fix","--finding","--inferred","proof"],
            &["done","row","clean","--patch-tip",TIP,"--patch-tip",TIP,"proof"],
        ] {
            assert_eq!(request(words).err().unwrap().code, 2, "{words:?}");
        }
        for words in [
            &["done","row","fix","  "][..], &["done","row","clean","--finding","hole","proof"],
            &["done","row","fix","--finding","\n","proof"],
            &["verdict","row",TIP,"--fix","--reviewer-run","run-a","proof"],
            &["verdict","row",TIP,"--fix","--reviewer-model","model-a","proof"],
        ] {
            assert_eq!(request(words).err().unwrap().code, 1, "{words:?}");
        }
    }

    #[test]
    fn fix_keeps_ordered_findings_and_only_a_standing_repeat_is_unchanged() {
        let req = read(&["done","row","fix","--finding"," first\n  issue ","proof","--patch-tip",OTHER,"--finding","second"]);
        let mut held = row();
        let ev = event(&req, "seat-x", &held);
        assert_eq!(ev["findings"], json!(["first issue","second"]));
        assert_eq!(ev["patch_tip"], OTHER);
        held.as_object_mut().unwrap().extend(ev.as_object().unwrap().clone());
        held["status"] = json!("verdict");
        let same = req.prepare("seat-x", &held).unwrap_err();
        assert_eq!(same.code, 0);
        assert!(same.stdout().contains("already FIX at aaaaaaaaaaaa: nothing was written and nobody was told"));
        for flag in ["retracted", "cancelled_after_read"] {
            let mut row = held.clone();
            row[flag] = json!(true);
            assert_eq!(event(&req, "seat-x", &row)["seq"], 6);
        }
        for status in ["closed", "cancelled"] {
            held["status"] = json!(status);
            assert_eq!(req.prepare("seat-x", &held).unwrap_err().code, 1);
        }
    }

    #[test]
    fn wrong_recipient_or_stale_tip_is_kept_once_and_never_binds() {
        let req = read(&["verdict","row",OTHER,"--fix","--inferred","--finding","edge","proof"]);
        for (seat, tip) in [("seat-y", TIP), ("seat-x", OTHER)] {
            let mut held = row();
            let mut ev = event(&req, seat, &held);
            assert_eq!(ev["event"], "unbound-verdict");
            assert_eq!(ev["v"], 3);
            assert_eq!(ev["reviewed_tip"], tip);
            assert_eq!(ev["recorded_by"], seat);
            assert_eq!(ev["basis"], "inferred");
            assert_eq!(ev["findings"], json!(["edge"]));
            assert!(ev.get("sender").is_none());
            ev["ts"] = json!("earlier");
            ev["refused"] = json!("different wording");
            held["unbound_verdicts"] = json!([ev]);
            let retry = req.prepare(seat, &held).unwrap_err();
            assert_eq!(retry.code, 1);
            assert!(retry.notes()[0].contains("already recorded"));
        }
        for text in ["bad\u{202e}".to_string(), "x".repeat(4097)] {
            let bad = read(&["done","row","clean",&text]);
            assert!(bad.prepare("seat-y", &row()).unwrap_err().notes()[0].contains("NOT kept"));
        }
        let short = read(&["verdict","row","bbb","--concur","proof"]);
        assert!(short.prepare("seat-x", &row()).unwrap_err().notes()[0].contains("exact tip"));
    }

    #[test]
    fn land_review_requires_recipient_and_full_distinct_ids() {
        let mut target = row();
        target["sender"] = json!("seat-y");
        target["land_ticket"] = json!("ticket");
        for (seat, args) in [
            ("seat-y", &["verdict", "row", TIP, "--concur", "proof"][..]),
            ("seat-x", &["verdict", "row", TIP, "--concur", "--reviewer-model", "m", "--reviewer-run", "r", "proof"]),
            ("seat-x", &["verdict", "row", "aaa", "--fix", "proof"]),
            ("seat-x", &["done", "row", "fix", "proof"]),
            ("seat-x", &["verdict", "row", TIP, "--fix", "--patch-tip", TIP, "proof"]),
            ("seat-x", &["verdict", "row", TIP, "--fix", "--patch-tip", "bbb", "proof"]),
            ("seat-x", &["verdict", "row", TIP, "--concur", "--patch-tip", OTHER, "proof"]),
        ] {
            assert_eq!(read(args).prepare(seat, &target).unwrap_err().code, 1, "{args:?}");
        }
        for polarity in ["--concur", "--fix"] {
            let req = read(&["verdict", "row", TIP, polarity, "proof"]);
            assert_eq!(event(&req, "seat-x", &target)["event"], "verdict");
        }
        let req = read(&["verdict", "row", TIP, "--fix", "--patch-tip", OTHER, "proof"]);
        assert_eq!(event(&req, "seat-x", &target)["patch_tip"], OTHER);
    }

    #[test]
    fn only_dispatch_metadata_can_name_a_model_run() {
        let literal = read(&["done","row","clean","--reviewer-model","model-a","--reviewer-run","run-a","proof"]);
        assert_eq!(event(&literal, "seat-y", &row())["event"], "unbound-verdict");
        let model = read(&["verdict","row",TIP,"--concur","--reviewer-model","model-a","--reviewer-run","run-a","--author-model","model-b","proof"]);
        let ev = event(&model, "seat-y", &row());
        assert_eq!(ev["event"], "verdict");
        assert_eq!(ev["reviewer_model"], "model-a");
        assert_eq!(ev["reviewer_run"], "run-a");
        assert_eq!(ev["author_model"], "model-b");
    }
}
