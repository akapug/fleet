
use fleetd_chat::names::recipient_matches;
use fleetd_infra::json::truthy;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) type Rows = BTreeMap<String, Value>;

/// 40 or 64 lowercase hex digits.
pub(super) fn full_tip(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Resolve against all rows, including ended ones. Even an exact id may prefix a second id.
#[cfg(test)]
pub(crate) fn resolve<'a>(rows: &'a Rows, prefix: &str) -> Result<&'a Value, String> {
    use std::ops::Bound::{Included, Unbounded};
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return Err("a row id is required".into());
    }
    let mut hits = rows.range::<str, _>((Included(prefix), Unbounded)).take_while(|(id, _)| id.starts_with(prefix));
    let Some((_, row)) = hits.next() else {
        return Err(format!("no row {prefix} (fab dispatch list)"));
    };
    match hits.count() {
        0 => Ok(row),
        more => Err(format!("{prefix} is ambiguous: {} rows start with it", more + 1)),
    }
}

const ROW_FIELDS: &[&str] = &[
    "id", "ts", "recipient", "lane", "slot", "tip", "kind", "sender", "deadline_s", "supersedes", "chain_root",
    "repo_id", "repo_root", "task", "status", "superseded_by", "polarity", "verdict_ref", "reviewed_tip",
    "land_ticket", "author_family", "reviewer_family", "plan_cases", "plan_rev", "plan_part",
    "delivery_ref", "patch_tip", "operation_key", "unit_parent", "unit_key", "unit_caller", "unit_address",
];

fn short(value: &Value) -> Value {
    if let Some(text) = value.as_str() {
        if let Some((end, _)) = text.char_indices().nth(1000) {
            return Value::String(format!("{}…", &text[..end]));
        }
    }
    value.clone()
}

fn one_line(value: &Value, cap: usize) -> bool {
    value.as_str().is_some_and(|text| {
        !text.is_empty() && text.chars().enumerate().all(|(i, c)| {
            i < cap && !c.is_control() && !fleetd_infra::text::is_format(c) && !matches!(c, '\u{2028}' | '\u{2029}')
        })
    })
}

/// `dispatchread._unbound_verdict_record`: a refused read can name a stale tip.
/// Undeclared reads drop empty fields and supply a refusal, never a polarity.
pub(super) fn unbound(row: &Value, ev: &Value, undeclared: bool) -> Option<Value> {
    let tip = ev["reviewed_tip"].as_str()?;
    let ts = ev["ts"].as_str()?;
    if !truthy(&row["tip"]) || !(40..=64).contains(&tip.len())
        || !tip.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || !ts.starts_with("20") || fleetd_infra::time::UtcTimestamp::parse_utc_seconds(ts).is_none()
        || (!undeclared && !truthy(&ev["refused"]))
    {
        return None;
    }
    let mut record = json!({"ts":ts});
    if undeclared {
        record["refused"] = "the verdict declared no polarity, so it authorizes nothing".into();
    }
    for (key, value) in ev.as_object()? {
        if undeclared && (!truthy(value) || matches!(key.as_str(), "polarity" | "refused")) {
            continue;
        }
        let valid = match key.as_str() {
            "verdict_ref" => one_line(value, 4096),
            "reviewed_tip" | "polarity" | "basis" | "patch_tip" | "no_patch_because" | "refused" | "recorded_by" => {
                one_line(value, 3000)
            }
            "findings" | "findings_carried" | "notes" | "design_findings" | "worse_than_main_paths" => {
                let list = value.as_array()?;
                !list.is_empty() && list.iter().all(|item| one_line(item, 3000))
            }
            _ => continue,
        };
        if !valid {
            return None;
        }
        record[key] = value.clone();
    }
    Some(record)
}

fn keep(row: &mut Value, record: Value) {
    match &mut row["unbound_verdicts"] {
        Value::Array(records) => records.push(record),
        slot => *slot = Value::Array(vec![record]),
    }
}

fn direct_reader(row: &Value, ev: &Value) -> bool {
    let reader = ev["sender"].as_str().unwrap_or_default();
    recipient_matches(reader, row["recipient"].as_str().unwrap_or_default())
        && !recipient_matches(reader, row["sender"].as_str().unwrap_or_default())
        && !["reviewer_model", "reviewer_run", "advisory", "discharges_model_run"].iter().any(|k| truthy(&ev[*k]))
}

fn exact_patch(row: &Value, patch: &Value) -> bool {
    patch.as_str().is_some_and(full_tip) && patch != &row["tip"]
}

// Check both the writer and replay: model attribution must not disappear in the projection.
pub(super) fn check_land_read(row: &Value, ev: &Value) -> Result<(), &'static str> {
    if !direct_reader(row, ev) {
        return Err("a land review must be recorded by its recipient, not a proxy or model");
    }
    if !row["tip"].as_str().is_some_and(full_tip) || ev["reviewed_tip"] != row["tip"] {
        return Err("a land review requires the full reviewed tip");
    }
    if !ev["patch_tip"].is_null() && (ev["polarity"] != "fix" || !exact_patch(row, &ev["patch_tip"])) {
        return Err("only a FIX can name a patch, with a full commit ID distinct from the reviewed tip");
    }
    Ok(())
}

pub(super) fn check_verification(row: &Value, ev: &Value) -> Result<(), &'static str> {
    if !recipient_matches(ev["sender"].as_str().unwrap_or_default(), row["sender"].as_str().unwrap_or_default()) {
        return Err("only the dispatch sender can verify the patch");
    }
    if row["kind"] != "review" || row["status"] != "verdict" || row["polarity"] != "fix"
        || ["retracted", "cancelled_after_read", "superseded_by", "close_reason"].iter().any(|k| truthy(&row[*k]))
        || !recipient_matches(row["verdict_sender"].as_str().unwrap_or_default(), row["recipient"].as_str().unwrap_or_default())
        || !row["tip"].as_str().is_some_and(full_tip) || row["reviewed_tip"] != row["tip"]
        || !exact_patch(row, &ev["patch_tip"]) || ev["patch_tip"] != row["patch_tip"]
    {
        return Err("expected the full patch ID of a standing recipient FIX on the exact tip");
    }
    if !one_line(&ev["evidence"], 4096) || ev["evidence"].as_str().unwrap_or_default().trim().is_empty()
        || ev["ts"].as_str().and_then(fleetd_infra::time::strict_ts_epoch).is_none()
    {
        return Err("expected dated, nonblank verification evidence (up to 4096 characters)");
    }
    Ok(())
}

fn read(row: &mut Value, ev: &Value, advisory: bool) {
    if !truthy(&ev["polarity"]) {
        if let Some(record) = unbound(row, ev, true) {
            keep(row, record);
        }
        return;
    }
    if !advisory && (truthy(&row["land_ticket"]) || truthy(&ev["patch_tip"])) && direct_reader(row, ev) {
        row["verdict_sender"] = ev["sender"].clone();
    }
    row["status"] = "verdict".into();
    row["polarity"] = ev["polarity"].clone();
    row["verdict_ref"] = short(&ev["verdict_ref"]);
    row["verdict_ts"] = ev["ts"].clone();
    if advisory || truthy(&ev["reviewed_tip"]) {
        row["reviewed_tip"] = ev["reviewed_tip"].clone();
    }
    if !advisory {
        row["patch_tip"] = ev["patch_tip"].clone();
        row["basis"] = ev["basis"].clone();
        for key in ["findings", "finding_tasks"] {
            if truthy(&ev[key]) {
                row[key] = ev[key].clone();
            }
        }
        if truthy(&ev["findings_standalone"]) {
            row["findings_standalone"] = true.into();
        }
    }
}

/// Dispatch and retarget project the ask without advancing its count. For all
/// other events `seq` counts applied events, not the last sequence on disk.
pub(crate) fn apply_event(rows: &mut Rows, ev: &Value) {
    let Some(id) = ev["id"].as_str() else { return };
    let event = ev["event"].as_str().unwrap_or_default();
    if ev.get("recipient").is_some()
        && (matches!(event, "dispatch" | "retarget") || (ev["event"].is_null() && !rows.contains_key(id)))
    {
        let row = rows.entry(id.to_owned()).or_insert_with(|| json!({"id":id, "status":"open", "seq":0}));
        // A replacement ask cannot inherit the previous seat's read or ticket.
        let reset_read = truthy(&row["land_ticket"]) || truthy(&ev["land_ticket"]) || truthy(&row["verdict_sender"]);
        if let Some(fields) = row.as_object_mut() {
            for key in ["author_verification", "verdict_sender", "land_ticket", "author_family", "reviewer_family"] {
                fields.remove(key);
            }
            if reset_read {
                for key in ["polarity", "reviewed_tip", "verdict_ref", "verdict_ts", "patch_tip", "basis", "findings",
                    "finding_tasks", "findings_standalone", "retracted", "cancelled_after_read"] {
                    fields.remove(key);
                }
                if fields.get("status").is_some_and(|s| s == "verdict") { fields.insert("status".into(), "open".into()); }
            }
        }
        for &key in ROW_FIELDS {
            // A ticket's read comes only from a checked verdict event, never inline ask fields.
            if reset_read && matches!(key, "polarity" | "reviewed_tip" | "verdict_ref" | "patch_tip") { continue; }
            if let Some(value) = ev.get(key) {
                if key != "superseded_by" || truthy(value) {
                    row[key] = short(value);
                }
            }
        }
        if !truthy(&row["recipient"]) {
            row["recipient"] = ev["recipient_display"].clone();
        }
        if truthy(&ev["message_hash"]) {
            row["message_hash"] = ev["message_hash"].clone();
        }
        // The fold keeps no message body, so a READ FIRST is read here, once: its standing and the row that carries it on
        // say so from the row alone.
        if let Some(body) = ev["message_body"].as_str() {
            if fleetd_chat::meld::review::read_first(body) {
                row["read_first"] = true.into();
            } else {
                row.as_object_mut().unwrap().remove("read_first");
            }
        }
        if event != "dispatch" {
            if truthy(&ev["status"]) {
                row["status"] = super::py(ev.get("status")).into();
            } else if !truthy(&row["status"]) {
                row["status"] = "open".into();
            }
        }
        return;
    }

    let Some(row) = rows.get_mut(id) else { return };
    if row["close_reason"] == "retire" {
        return;
    }
    let open = row["status"] == "open";
    let held = row["status"] == "held";
    let verdict = row["status"] == "verdict";
    let ended = verdict || row["status"] == "cancelled" || row["status"] == "closed";
    let advisory = ev["advisory"] == true;
    let closed_by = match event {
        "close-landed" => Some("landed"),
        "discharge" => Some("discharged"),
        "abandon" => Some("abandon"),
        "retire" => Some("retire"),
        "withdraw" => Some("withdrawn"),
        _ => None,
    };
    // A late ordinary cancellation marks the read but neither changes its word nor consumes a sequence.
    if event == "cancel" && verdict && !truthy(&row["close_reason"]) {
        row.as_object_mut().unwrap().remove("author_verification");
        row["cancelled_after_read"] = true.into();
    }
    let clean = verdict && event == "hold" && truthy(&ev["source_clean_tip"]) && ev["source_clean_tip"] == row["reviewed_tip"];
    let terminal = closed_by.is_some() || matches!(event, "close" | "author-verification" | "verdict-retract" | "mr-closure-evidence")
        || clean || (event == "cancel" && advisory);
    if ended && !terminal {
        return;
    }
    let Some(next) = row["seq"].as_u64().unwrap_or(0).checked_add(1) else { return };
    match event {
        "delivered" => row["delivery_ref"] = ev["delivery_ref"].clone(),
        "superseded" => row["superseded_by"] = ev["successor"].clone(),
        "hold" => {
            row["status"] = "held".into();
            row["hold_reason"] = short(&ev["reason"]);
        }
        "release" => {
            if held {
                row["status"] = if truthy(&row["polarity"]) { "verdict" } else { "open" }.into();
            }
            row["hold_reason"] = Value::Null;
        }
        "cancel" if open || (held && !truthy(&row["polarity"])) || advisory => {
            row["status"] = "cancelled".into();
            row["close_reason"] = short(&ev["reason"]);
        }
        "verdict" => {
            if !open || row["tip"] != ev["reviewed_tip"].as_str().unwrap_or_default().to_lowercase() {
                return;
            }
            if truthy(&row["land_ticket"]) && check_land_read(row, ev).is_err() { return; }
            read(row, ev, false);
        }
        "advisory-read" if open && (ev["answers_row"] == id || truthy(&ev["discharges_model_run"])) => {
            if truthy(&row["land_ticket"]) { return; }
            read(row, ev, true);
        }
        "unbound-verdict" if open || held => {
            let Some(record) = unbound(row, ev, false) else { return };
            keep(row, record);
        }
        "author-verification" => {
            if ev["seq"] != next || !row["author_verification"].is_null() || check_verification(row, ev).is_err() {
                return;
            }
            row["author_verification"] = json!({"patch_tip":ev["patch_tip"], "sender":ev["sender"],
                "ts":ev["ts"], "evidence":ev["evidence"]});
        }
        "verdict-retract" => {
            row.as_object_mut().unwrap().remove("author_verification");
            row["retracted"] = true.into();
        }
        "close" => {
            if ev["seq"] != next {
                return;
            }
            if !ended || matches!(ev["close_reason"].as_str(), Some("landed" | "discharged" | "delivered-report")) {
                row["status"] = "closed".into();
            }
            row["close_reason"] = short(&ev["close_reason"]);
        }
        // An attempted ticket never moves. A different commit gets a new ticket,
        // not a verdict attributed to the old attempt's reviewer and clock.
        "retip" if truthy(&ev["tip"]) && !truthy(&row["land_ticket"]) => row["tip"] = ev["tip"].clone(),
        _ => {
            if let Some(reason) = closed_by {
                row["status"] = "closed".into();
                row["close_reason"] = if truthy(&ev["close_reason"]) { short(&ev["close_reason"]) } else { reason.into() };
                if truthy(&ev["retire_reason"]) {
                    row["retire_reason"] = short(&ev["retire_reason"]);
                } else if event == "retire" && truthy(&ev["reason"]) {
                    row["retire_reason"] = short(&ev["reason"]);
                }
            }
        }
    }
    // Unprojected events on active rows and terminal evidence still occupy a slot.
    row["seq"] = next.into();
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TS: &str = "2026-11-01T01:00:00Z";

    fn replay(events: &[Value]) -> Value {
        let mut rows = Rows::new();
        apply_event(&mut rows, &json!({"event":"dispatch", "id":"a", "recipient":"seat-x", "tip":TIP}));
        for event in events {
            apply_event(&mut rows, event);
        }
        rows.remove("a").unwrap()
    }

    #[test]
    fn legacy_dispatch_and_retarget_project_only_row_fields() {
        let mut rows = Rows::new();
        apply_event(&mut rows, &json!({"event":"cancel", "id":"a"}));
        apply_event(&mut rows, &json!({"id":1, "recipient":"seat-x"}));
        assert!(rows.is_empty());
        apply_event(&mut rows, &json!({"id":"a", "recipient":null, "recipient_display":"seat-x", "message":"body",
            "message_hash":"hash", "seq":9, "repo_id":"project-p", "unit_caller":["node-a", "seat-x", "project-p"]}));
        assert_eq!(rows["a"], json!({"id":"a", "recipient":"seat-x", "status":"open", "seq":0,
            "message_hash":"hash", "repo_id":"project-p", "unit_caller":["node-a", "seat-x", "project-p"]}));
        apply_event(&mut rows, &json!({"event":"superseded", "id":"a", "successor":"ab"}));
        apply_event(&mut rows, &json!({"event":"retarget", "id":"a", "recipient":"seat-x", "superseded_by":null,
            "lane":"é".repeat(1001), "status":"held"}));
        assert_eq!(rows["a"]["lane"], format!("{}…", "é".repeat(1000)));
        assert_eq!(rows["a"]["superseded_by"], "ab");
        assert_eq!(rows["a"]["status"], "held");
        assert_eq!(rows["a"]["seq"], 1);
    }

    #[test]
    fn only_close_requires_exact_next_count() {
        // Among the original delivery, notification and close events below.
        let row = replay(&[
            json!({"id":"a", "event":"delivered", "seq":14, "delivery_ref":"receipt"}),
            json!({"id":"a", "event":"notify-failed"}),
            json!({"id":"a", "event":"close", "seq":4, "close_reason":"landed"}),
            json!({"id":"a", "event":"close", "seq":3, "close_reason":"carried"}),
            json!({"id":"a", "event":"close", "seq":3, "close_reason":"withdrawn"}),
            json!({"id":"a", "event":"retip", "tip":OTHER}),
        ]);
        assert_eq!(row, json!({"id":"a", "recipient":"seat-x", "tip":TIP, "delivery_ref":"receipt",
            "status":"closed", "seq":3, "close_reason":"carried"}));
    }

    #[test]
    fn verdict_binds_own_tip_and_late_cancel_marks_without_counting() {
        let row = replay(&[
            json!({"id":"a", "event":"retip", "tip":OTHER}),
            json!({"id":"a", "event":"verdict", "reviewed_tip":TIP, "polarity":"concur"}),
            json!({"id":"a", "event":"verdict", "reviewed_tip":OTHER.to_uppercase(), "polarity":"fix", "ts":TS,
                "verdict_ref":"evidence", "patch_tip":TIP, "basis":"measured", "findings":["issue"],
                "finding_tasks":["task/1"], "findings_standalone":true}),
            json!({"id":"a", "event":"superseded", "successor":"ab"}),
            json!({"id":"a", "event":"cancel", "reason":"late"}),
            json!({"id":"a", "event":"close", "seq":3, "close_reason":"withdrawn"}),
            json!({"id":"a", "event":"verdict-retract"}),
        ]);
        assert_eq!(row, json!({"id":"a", "recipient":"seat-x", "tip":OTHER, "seq":4, "status":"verdict",
            "polarity":"fix", "reviewed_tip":OTHER.to_uppercase(), "verdict_ts":TS, "verdict_ref":"evidence",
            "patch_tip":TIP, "basis":"measured", "findings":["issue"], "finding_tasks":["task/1"],
            "findings_standalone":true, "cancelled_after_read":true, "close_reason":"withdrawn", "retracted":true}));
    }

    #[test]
    fn only_matching_clean_hold_reopens_a_read_and_release_restores_it() {
        let row = replay(&[
            json!({"id":"a", "event":"hold", "reason":"wait"}),
            json!({"id":"a", "event":"verdict", "polarity":"fix", "reviewed_tip":TIP}),
            json!({"id":"a", "event":"release"}),
            json!({"id":"a", "event":"verdict", "polarity":"concur", "reviewed_tip":TIP}),
            json!({"id":"a", "event":"hold", "source_clean_tip":OTHER}),
            json!({"id":"a", "event":"hold", "source_clean_tip":TIP}),
            json!({"id":"a", "event":"cancel"}),
            json!({"id":"a", "event":"release"}),
        ]);
        assert_eq!(row["status"], "verdict");
        assert_eq!(row["polarity"], "concur");
        assert_eq!(row.get("hold_reason"), Some(&Value::Null));
        assert_eq!(row["seq"], 6);
    }

    #[test]
    fn close_records_a_reason_but_only_landed_reasons_replace_a_cancel() {
        for (reason, status) in [("withdrawn", "cancelled"), ("landed", "closed"), ("discharged", "closed"),
            ("delivered-report", "closed")] {
            let row = replay(&[
                json!({"id":"a", "event":"hold"}),
                json!({"id":"a", "event":"cancel", "reason":"moved"}),
                json!({"id":"a", "event":"release"}),
                json!({"id":"a", "event":"close", "seq":3, "close_reason":reason}),
            ]);
            assert_eq!(row["status"], status);
            assert_eq!(row["close_reason"], reason);
            assert_eq!(row["seq"], 3);
        }
    }

    #[test]
    fn terminal_exceptions_stop_at_retirement() {
        for (name, reason) in [("close-landed", "landed"), ("discharge", "discharged"), ("abandon", "abandon"),
            ("withdraw", "withdrawn"), ("retire", "retire")] {
            let row = replay(&[json!({"id":"a", "event":"cancel"}), json!({"id":"a", "event":name})]);
            assert_eq!(row["status"], "closed");
            assert_eq!(row["close_reason"], reason);
        }
        let row = replay(&[
            json!({"id":"a", "event":"cancel"}),
            json!({"id":"a", "event":"mr-closure-evidence"}),
            json!({"id":"a", "event":"close", "seq":3, "close_reason":"delivered-report"}),
            json!({"id":"a", "event":"retire", "reason":"gone"}),
            json!({"id":"a", "event":"verdict-retract"}),
            json!({"id":"a", "event":"close-landed"}),
        ]);
        assert_eq!(row["seq"], 4);
        assert_eq!(row["close_reason"], "retire");
        assert_eq!(row["retire_reason"], "gone");
        assert!(row.get("retracted").is_none());
    }

    #[test]
    fn advisory_must_answer_or_discharge_and_can_be_cancelled() {
        let row = replay(&[
            json!({"id":"a", "event":"advisory-read", "answers_row":"ab", "polarity":"fix"}),
            json!({"id":"a", "event":"advisory-read", "discharges_model_run":true, "polarity":"concur", "ts":TS}),
            json!({"id":"a", "event":"cancel", "advisory":true, "reason":"moved"}),
        ]);
        assert_eq!(row["status"], "cancelled");
        assert_eq!(row["polarity"], "concur");
        assert_eq!(row["verdict_ts"], TS);
        assert_eq!(row["cancelled_after_read"], true);
        assert_eq!(row["seq"], 3);
    }

    #[test]
    fn undeclared_reads_count_but_never_decide() {
        let row = replay(&[
            json!({"id":"a", "event":"verdict", "reviewed_tip":TIP, "ts":TS, "verdict_ref":"read", "polarity":"", "notes":[]}),
            json!({"id":"a", "event":"advisory-read", "answers_row":"a", "ts":TS}),
        ]);
        assert_eq!(row["status"], "open");
        assert!(row.get("polarity").is_none());
        assert_eq!(row["seq"], 2);
        assert_eq!(row["unbound_verdicts"], json!([{"reviewed_tip":TIP, "ts":TS, "verdict_ref":"read",
            "refused":"the verdict declared no polarity, so it authorizes nothing"}]));
    }

    #[test]
    fn held_read_keeps_valid_stale_tip_refusals_only() {
        let kept = json!({"id":"a", "event":"unbound-verdict", "reviewed_tip":OTHER, "ts":TS,
            "polarity":"fix", "refused":"moved", "findings":["issue"], "verdict_ref":"é".repeat(4096)});
        for (key, bad) in [("ts", json!("2026-02-30T00:00:00Z")), ("ts", json!("2026-1-01T00:00:00Z")),
            ("reviewed_tip", json!("abc")), ("notes", json!([])), ("notes", json!(["a\u{200b}b"])),
            ("basis", json!(false)), ("refused", json!("")), ("findings", json!(["x".repeat(3001)]))] {
            let mut ev = kept.clone();
            ev[key] = bad;
            assert_eq!(replay(&[ev])["seq"], 0, "{key}");
        }
        let row = replay(&[json!({"id":"a", "event":"hold"}), kept.clone(), kept]);
        assert_eq!(row["status"], "held");
        assert_eq!(row["seq"], 3);
        let records = row["unbound_verdicts"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["reviewed_tip"], OTHER);
        assert_eq!(records[0]["findings"], json!(["issue"]));
        assert!(records[0].get("event").is_none());
    }

    #[test]
    fn land_replay_rejects_proxies_and_invalidates_stale_verification() {
        let ask = json!({"event":"dispatch","id":"a","kind":"review","sender":"author","recipient":"seat-x",
            "tip":TIP,"land_ticket":"T","author_family":"one","reviewer_family":"two"});
        let fix = json!({"event":"verdict","id":"a","sender":"seat-x","reviewed_tip":TIP,"polarity":"fix","patch_tip":OTHER});
        let verify = json!({"event":"author-verification","id":"a","seq":2,"ts":TS,"sender":"author","patch_tip":OTHER,"evidence":"tested"});
        for (key, value) in [("sender", "other"), ("reviewer_model", "model"), ("reviewer_run", "run"),
            ("patch_tip", TIP), ("patch_tip", "short"), ("reviewed_tip", "aaa"), ("event", "advisory-read")] {
            let mut bad = fix.clone();
            bad[key] = json!(value);
            bad["answers_row"] = json!("a");
            assert_eq!(replay(&[ask.clone(), bad, verify.clone()])["status"], "open", "{key}");
        }
        let moved = replay(&[ask.clone(), json!({"event":"retip", "id":"a", "tip":OTHER})]);
        assert_eq!(moved["tip"], TIP);
        let events = [ask, fix, verify];
        let row = replay(&events);
        assert_eq!(row["author_verification"]["patch_tip"], OTHER);
        assert_eq!(row["land_ticket"], "T");
        assert_eq!(row["author_family"], "one");
        assert_eq!(row["reviewer_family"], "two");
        for op in ["verdict-retract", "cancel", "retarget"] {
            let mut history = events.to_vec();
            history.push(json!({"event":op,"id":"a","recipient":"other"}));
            history.push(events[2].clone());
            let row = replay(&history);
            assert!(row.get("author_verification").is_none(), "{row}");
            if op == "retarget" {
                for key in ["land_ticket", "author_family", "reviewer_family", "patch_tip", "verdict_sender", "polarity"] {
                    assert!(row.get(key).is_none(), "{row}");
                }
            }
        }
    }

    #[test]
    fn resolve_counts_ended_rows_even_for_exact_ids() {
        let mut rows = Rows::new();
        for id in ["a", "ab", "ac", "b"] {
            apply_event(&mut rows, &json!({"id":id, "recipient":"seat-x", "status":"closed"}));
        }
        assert_eq!(resolve(&rows, "  ab ").unwrap()["id"], "ab");
        assert_eq!(resolve(&rows, " ").unwrap_err(), "a row id is required");
        assert_eq!(resolve(&rows, " A ").unwrap_err(), "no row A (fab dispatch list)");
        assert_eq!(resolve(&rows, "a").unwrap_err(), "a is ambiguous: 3 rows start with it");
    }
}
