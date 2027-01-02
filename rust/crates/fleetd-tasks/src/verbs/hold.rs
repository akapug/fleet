use super::close;
use super::read::{obj, plain};
use super::{closed, full_task_id, legacy, s, text, truthy, Home, Record, Row, Settings, Tasks, Value};

pub(crate) fn qa_remedy(id: &str) -> (String, &'static str) {
    let goal = id
        .strip_prefix("goal/")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let command = format!("fab {} observed {id} --evidence EVIDENCE --close", if goal { "goal" } else { "task" });
    let who = if goal {
        "have an independent seat record what worked and cite the result or receipt"
    } else {
        "record a check with the landed sha or receipt"
    };
    (command, who)
}

pub(crate) fn bare_verdict(note: &str, row: &Row) -> bool {
    text::bare_verdict(note)
        && !row
            .get("comments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|c| text::specific(c.get("text").and_then(Value::as_str).unwrap_or("")))
}

pub(crate) fn row_evidence(row: &Row) -> bool {
    ["observed", "landed", "qa_close"]
        .iter()
        .any(|k| row.get(*k).is_some_and(Value::is_object))
}

pub(crate) fn open_children(record: &Record, id: &str) -> Vec<String> {
    let mut below: std::collections::HashMap<&str, Vec<&Row>> = std::collections::HashMap::new();
    for row in record.records() {
        for link in ["parent", "continues"] {
            if let Some(up) = row
                .get(link)
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            {
                below.entry(up).or_default().push(row);
            }
        }
    }
    let (mut seen, mut pending, mut opened) =
        (vec![id.to_owned()], vec![id.to_owned()], Vec::new());
    while let Some(next) = pending.pop() {
        for child in below.get(next.as_str()).into_iter().flatten() {
            let cid = s(child, "id").to_owned();
            if seen.contains(&cid) {
                continue;
            }
            seen.push(cid.clone());
            pending.push(cid.clone());
            if !closed(child) {
                opened.push(cid);
            }
        }
    }
    opened.sort();
    opened
}

pub(crate) fn close_cause_refusal(cause: Option<&str>) -> Option<String> {
    cause.filter(|c| !crate::duetruth::cause_ok(c)).map(|bad| {
        format!("--cause {bad} is not one of {}", crate::duetruth::CAUSES.join(", "))
    })
}

/// commit crate::commitproof found on the trunk, the seen-working record the hold would ask an `observed --close`
/// for, so it closes in one step. So is a lead's close that ends a pending proposal or is a `met-by` the door
/// passed (`close::Decision::checked`).
pub(crate) fn hold_why(row: &Row, reason: &str, fold: Option<&Result<(), String>>, proved: bool) -> Option<String> {
    if proved || close::is_owner_withdrawn(reason) {
        return None;
    }
    let land_sha = obj(row, "landed").and_then(|l| l.get("sha")).unwrap_or(&Value::Null);
    if obj(row, "observed").is_some_and(|o| !o.is_empty() && o.get("sha").unwrap_or(&Value::Null) == land_sha) {
        return None;
    }
    if text::fold_named(reason).is_some() {
        return match fold {
            None => Some("the close names a fold, but no task record was read to prove the row it names exists".into()),
            Some(Err(why)) => Some(why.clone()),
            Some(Ok(())) => None,
        };
    }
    if let Some(qa) = obj(row, "qa_close") {
        return Some(qa.get("why").filter(|w| truthy(w)).map_or("a prior close still owes its check".into(), plain));
    }
    if obj(row, "landed").is_some() {
        return Some("its land is stamped on the row".into());
    }
    if text::land_cited(reason) {
        return Some("the close reason cites a land".into());
    }
    if row.get("comments").and_then(Value::as_array).into_iter().flatten()
        .any(|c| text::land_cited(c.get("text").and_then(Value::as_str).unwrap_or("")))
    {
        return Some("a comment cites a land".into());
    }
    None
}

fn fold_target_of(row: &Row) -> Option<String> {
    let shut = row.get("closed")?;
    if let Some(target) = shut.get("expert_confirm").and_then(|c| c.get("duplicate_of")).and_then(Value::as_str) {
        if full_task_id(target) {
            return Some(target.to_owned());
        }
    }
    let why = s(shut.as_object()?, "why");
    let rest = why.strip_prefix("duplicate-of ")?.trim_start();
    let id: String = rest.chars().take_while(|c| c.is_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')).collect();
    full_task_id(&id).then_some(id)
}

fn ended_as_duplicate(target: &str, distinct_from: Option<&str>, native: &Option<Row>, legacy: &Option<Row>, t: &Tasks, st: &Settings) -> Option<String> {
    let read_row = |id: &str| -> Option<Row> {
        let row = t.with_record(|r| { r.refresh()?; r.full(id) }).ok().flatten();
        let routed = if row.as_ref().is_some_and(|n| !closed(n)) {
            None
        } else {
            t.union_rows(st).ok().and_then(|rows| rows.get(id).cloned())
        };
        match legacy::pick(row.as_ref(), routed.as_ref()) {
            Home::Absent => None,
            Home::Native => row,
            Home::Legacy => routed,
        }
    };
    let mut seen: Vec<String> = Vec::new();
    let mut cur_row = match legacy::pick(native.as_ref(), legacy.as_ref()) {
        Home::Absent => return None,
        Home::Native => native.clone(),
        Home::Legacy => legacy.clone(),
    };
    for _ in 0..64 {
        let next = cur_row.as_ref().and_then(fold_target_of)?;
        if seen.contains(&next) || Some(next.as_str()) == distinct_from {
            let row = distinct_from.unwrap_or(target);
            return Some(format!(
                "{target} ended as a duplicate of {next}, which is the row this close names; two rows cannot end as \
                 duplicates of each other, or both end with the work undone. Close {row} on its own change, or fold it \
                 into a row that ended with a commit or a measurement."
            ));
        }
        seen.push(next.clone());
        cur_row = read_row(&next);
        cur_row.as_ref()?;
    }
    None
}

pub(crate) fn fold_verdict(t: &Tasks, st: &Settings, target: &str, distinct_from: Option<&str>) -> Result<(), String> {
    let unknown = |why: String| format!("the fold names {target}, whose record is UNKNOWN: {why}");
    let native = t.with_record(|r| {
        r.refresh()?;
        r.full(target)
    }).map_err(unknown)?;
    let legacy = if native.as_ref().is_some_and(|n| !closed(n)) {
        None
    } else {
        let rows = t.union_rows(st).map_err(|why| unknown(format!("the canonical task fold is UNKNOWN: {why}")))?;
        rows.get(target).cloned()
    };
    if let Some(why) = ended_as_duplicate(target, distinct_from, &native, &legacy, t, st) {
        return Err(why);
    }
    match legacy::pick(native.as_ref(), legacy.as_ref()) {
        Home::Absent => Err(format!("the fold names {target}, which is in neither the native record nor the routed task union; a fold must name a row that exists")),
        Home::Legacy if legacy.as_ref().is_some_and(|r| distinct_from == Some(s(r, "id"))) => {
            Err(format!("{target} resolves to this same task; duplicate-of needs another task"))
        }
        _ => Ok(()),
    }
}
