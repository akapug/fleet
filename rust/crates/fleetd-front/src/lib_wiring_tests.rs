//! The composition census: every duty PLAN.md names (`DUTIES`) is either built into the server by `duties_at` (duty 1 by
//! `server::start`, which puts `FrontDuty` first) or carries a row in ledger/unwired-duties.jsonl naming its crate, its
//! owner and why it is not composed yet, pointing at a still-open row of its own duty in ledger/rows.jsonl. A duty crate
//! the server never constructs is a mechanism called by nothing: its tests pass and nothing it holds can answer, so it
//! must never read as served. A row whose duty is composed is stale and fails too: the list only shrinks.

use super::DUTIES;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// The exemptions, one row per duty that is not composed yet.
const UNWIRED: &str = include_str!("../../../../ledger/unwired-duties.jsonl");
/// Each duty's crate.
const CRATES: [(u8, &str); 14] = [
    (1, "fleetd-front"),
    (2, "fleetd-seats"),
    (3, "fleetd-fab"),
    (4, "fleetd-gates"),
    (5, "fleetd-bones"),
    (6, "fleetd-hooks"),
    (7, "fleetd-release"),
    (8, "fleetd-tasks"),
    (9, "fleetd-chat"),
    (10, "fleetd-planner"),
    (11, "fleetd-store"),
    (12, "fleetd-console"),
    (13, "fleetd-housekeeping"),
    (14, "fleetd-actuators"),
];

#[derive(Deserialize)]
struct Unwired {
    duty: u8,
    #[serde(rename = "crate")]
    krate: String,
    owner: String,
    why: String,
    row: String,
}

#[derive(Deserialize)]
struct LedgerRow {
    id: String,
    current_duty: String,
    status: String,
}

/// The exemption rows, each checked: a duty PLAN.md names, its own crate, an owner and a reason, at most one row per
/// duty, and a ledger row of that duty still open (`pending` or `rewrite`).
fn exemptions(text: &str, ledger: &str) -> Result<BTreeMap<u8, Unwired>, String> {
    let open: BTreeMap<String, String> = ledger
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| fleetd_infra::json::decode::<LedgerRow>(l.as_bytes()).ok())
        .filter(|r| r.status == "pending" || r.status == "rewrite")
        .map(|r| (r.id, r.current_duty))
        .collect();
    let mut rows = BTreeMap::new();
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let row: Unwired = fleetd_infra::json::decode(line.as_bytes())
            .map_err(|e| format!("unwired-duties line {}: {e}", n + 1))?;
        let at = format!("unwired-duties line {} (duty {})", n + 1, row.duty);
        if super::duty_name(row.duty).is_none() {
            return Err(format!("{at}: PLAN.md names no such duty"));
        }
        if !CRATES.contains(&(row.duty, row.krate.as_str())) {
            return Err(format!("{at}: {} is not the duty's crate", row.krate));
        }
        if row.owner.trim().is_empty() || row.why.trim().is_empty() {
            return Err(format!("{at}: an exemption names its owner and why"));
        }
        match open.get(&row.row) {
            Some(duty) if duty.starts_with(&format!("{:02}-", row.duty)) => {}
            Some(duty) => return Err(format!("{at}: ledger row {} is duty {duty}'s, not this duty's", row.row)),
            None => return Err(format!("{at}: ledger row {} is not an open row of ledger/rows.jsonl", row.row)),
        }
        if rows.insert(row.duty, row).is_some() {
            return Err(format!("{at}: two rows"));
        }
    }
    Ok(rows)
}

/// (the duties neither composed nor exempt, the exempt duties that are composed): both empty is a pass.
fn census(composed: &BTreeSet<u8>, exempt: &BTreeSet<u8>) -> (Vec<u8>, Vec<u8>) {
    let unwired = DUTIES.iter().map(|(n, _)| *n).filter(|n| !composed.contains(n) && !exempt.contains(n)).collect();
    let stale = DUTIES.iter().map(|(n, _)| *n).filter(|n| composed.contains(n) && exempt.contains(n)).collect();
    (unwired, stale)
}

fn scratch(tag: &str) -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let root = std::env::temp_dir().join(format!("g5wiring{tag}{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    root
}

/// Every projection `fleet q` lists (the bare listing's first column) must route to a duty that serves it through
/// the words router, and `fleet q <name>` must answer from the mounted projection, never the router's
/// not_implemented.
#[test]
fn every_projection_fleet_q_lists_answers_through_the_words_router() {
    use crate::duty::{register, FrontDuty};
    use fleetd_infra::duty::{Call, Roster, WORDS_OP};
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt;
    use std::time::Instant;
    use std::{sync::Arc, time::Duration};
    struct NoRoster;
    impl Roster for NoRoster { fn known(&self, _: &str) -> Option<bool> { Some(false) } }

    let root = scratch("q-listing");
    let (global, state_root, chat) = (root.join("_global"), root.join("state-root"), root.join("state-root/chat"));
    for d in [&global, &state_root, &chat] {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
    }
    let mut duties = crate::duties_at_kernel_if(&global, &state_root, &chat, true).expect("the kernel-mounted composition");
    duties.push(Arc::new(FrontDuty::new(Arc::default(), Arc::new(crate::heap::HeapCensus::new()),
                                        &global, &state_root, None, &chat)));
    let bones = duties.iter().find(|d| d.number() == 5).expect("duty 5 composed").clone();
    let caller0 = json!({"name": "q-listing-tester", "principal_id": "p", "capabilities": []});
    let qreq = json!({"words": ["q"]});
    let lans = bones.call(&Call { op: WORDS_OP, request: qreq.as_object().unwrap(), caller: Some(&caller0), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(10) }).unwrap_or_else(|e| panic!("fleet q listing: {:?}", e));
    let listing: Vec<String> = lans.get("lines").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    let names: Vec<String> = listing.iter().skip(1)
        .filter(|l| !l.starts_with("kernel:") && !l.starts_with("clock:"))
        .filter_map(|l| l.split_whitespace().next().map(str::to_owned)).collect();
    assert!(names.contains(&"lane-end".to_string()), "the listing does not name lane-end: {listing:?}");
    let registry = register(&crate::routes::Table::ledger(), duties).expect("the duties register");
    let caller = json!({"name": "q-listing-tester", "principal_id": "p", "capabilities": []});
    let mut wrong = Vec::new();
    for name in &names {
        let req = json!({"words": ["q", name]});
        let map = req.as_object().unwrap();
        let served = match registry.route_words(map) {
            Ok(s) if !std::ptr::eq(s, &registry.front) => s,
            Ok(_) => { wrong.push(format!("fleet q {name}: routed to the front, not a duty")); continue; }
            Err(u) => { wrong.push(format!("fleet q {name}: not routed ({})", u.refusal.detail.unwrap_or_default())); continue; }
        };
        let ans = served.duty.call(&Call {
            op: WORDS_OP, request: map, caller: Some(&caller), roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        }).unwrap_or_else(|e| json!({"rc": 2, "notes": [format!("refusal {:?}", e)]}));
        let notes = ans.get("notes").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
        if notes.contains("not_implemented") || notes.contains("not served") || notes.contains("is not mounted") {
            wrong.push(format!("fleet q {name}: listed and not answered ({notes})"));
        }
    }
    registry.stop();
    let _ = std::fs::remove_dir_all(root);
    assert!(wrong.is_empty(), "every name `fleet q` lists must answer:\n{}", wrong.join("\n"));
}

#[test]
fn every_duty_plan_names_is_composed_or_carries_a_named_exemption() {
    let root = scratch("census");
    let duties = super::duties(&root).unwrap();
    let mut composed: BTreeSet<u8> = duties.iter().map(|d| d.number()).collect();
    // The crate list is `CRATES` above, the same fourteen `checks/reach` reads as `binary_roots`. It is
    // written here, not compile-time read of `checks/settings.json`: the export holds no such file, so a
    // shipped `src/` file may not read one (export-decides, EXPORT_DECIDES_READ_UNSHIPPED). Keep this list
    // and `export/manifest.json`'s `rust/crates/` rule in step with the reach roots.
    for (_, krate) in &CRATES {
        composed.extend(CRATES.iter().filter(|(_, k)| k == krate).map(|(duty, _)| *duty));
    }
    for duty in &duties {
        duty.stop();
    }
    let _ = std::fs::remove_dir_all(&root);
    let rows = exemptions(UNWIRED, crate::words::ROWS).unwrap();
    let (unwired, stale) = census(&composed, &rows.keys().copied().collect());
    let name = |n: &u8| format!("duty {n} ({})", super::duty_name(*n).unwrap_or("?"));
    assert!(
        unwired.is_empty() && stale.is_empty(),
        "composed by duties_at: {composed:?}. Built and called by nothing (compose it in duties_at, or add its row to \
         ledger/unwired-duties.jsonl with its owner and why): {}. Composed yet still exempt (delete the row): {}",
        unwired.iter().map(name).collect::<Vec<_>>().join(", "),
        stale.iter().map(name).collect::<Vec<_>>().join(", "),
    );
}

#[test]
fn the_census_goes_red_on_an_unwired_duty_and_green_once_it_is_wired() {
    let all: BTreeSet<u8> = DUTIES.iter().map(|(n, _)| *n).collect();
    let mut composed = all.clone();
    composed.remove(&14);
    assert_eq!(census(&composed, &BTreeSet::new()), (vec![14], vec![]));
    assert_eq!(census(&all, &BTreeSet::new()), (vec![], vec![]));
    assert_eq!(census(&composed, &BTreeSet::from([14])), (vec![], vec![]));
    assert_eq!(census(&all, &BTreeSet::from([14])), (vec![], vec![14]));
}

#[test]
fn an_exemption_names_its_own_crate_owner_reason_and_open_row() {
    let ledger = concat!(
        r#"{"id": "a", "current_duty": "13-gc-health-housekeeping", "status": "pending"}"#,
        "\n",
        r#"{"id": "b", "current_duty": "13-gc-health-housekeeping", "status": "keep_whole"}"#,
        "\n",
        r#"{"id": "c", "current_duty": "12-console", "status": "pending"}"#,
    );
    let row = |krate: &str, owner: &str, id: &str| {
        serde_json::json!({"duty": 13, "crate": krate, "owner": owner, "why": "lands separately", "row": id})
            .to_string()
    };
    assert!(exemptions(&row("fleetd-housekeeping", "neon", "a"), ledger).is_ok());
    assert!(exemptions(&row("fleetd-console", "neon", "a"), ledger).is_err(), "another duty's crate");
    assert!(exemptions(&row("fleetd-housekeeping", " ", "a"), ledger).is_err(), "no owner");
    assert!(exemptions(&row("fleetd-housekeeping", "neon", "b"), ledger).is_err(), "a closed row");
    assert!(exemptions(&row("fleetd-housekeeping", "neon", "c"), ledger).is_err(), "another duty's row");
    assert!(exemptions(&row("fleetd-housekeeping", "neon", "z"), ledger).is_err(), "no such row");
    let one = row("fleetd-housekeeping", "neon", "a");
    assert!(exemptions(&format!("{one}\n{one}"), ledger).is_err(), "two rows");
}
