//! The projection folds each `seat.memory` event the memory bound emits and answers `fleet q seat-memory` from the newest
//! event of each seat. With no event folded and no hold on record it answers rc 0 that zero seats were asked, recycled or
//! held.

#![forbid(unsafe_code)]

use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::seat_passes::SeatMemState;
use fleetd_bones::Bones;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The projection `fleet q seat-memory` reads.
pub const PROJECTION: &str = "seat-memory";
pub const EVENT: &str = "seat.memory";
/// The duty that owns the projection.
const DUTY: u8 = 2;
const DOC: &str = "seats relaunched at idle for passing their family's memory ceiling (seats.memory_ceiling_mb)";

/// The rows the memory bound's record holds (crate::seatmem::RECORD: `seats` asks in flight, `unchanged` holds,
/// `busy` holds), each as the `seat.memory` row it stands for, dated when the record dates it; the newest per seat.
/// An unchanged count the bound has not yet said (no `told`) was never an event, and is no row.
pub fn record_rows(doc: &Value) -> Vec<(f64, Value)> {
    let record = crate::seatmem::RECORD;
    let part = |name: &str| doc.get(name).and_then(Value::as_object).into_iter().flatten();
    let at = |e: &Value, key: &str| e.get(key).and_then(Value::as_f64);
    let mut rows: std::collections::BTreeMap<String, (f64, Value)> = std::collections::BTreeMap::new();
    let mut keep = |seat: &str, when: f64, row: Value| {
        if rows.get(seat).is_none_or(|(t, _)| *t < when) {
            rows.insert(seat.to_owned(), (when, row));
        }
    };
    for (seat, e) in part("seats") {
        let Some(when) = at(e, "at") else { continue };
        let rc = e.get("rc").cloned().unwrap_or(Value::Null);
        let action = if rc.is_null() || rc.as_i64() == Some(0) { "relaunch" } else { "refused" };
        keep(seat, when, json!({"seat": seat, "action": action, "pid": e.get("pid"), "kb": e.get("kb"), "session": e.get("session"),
                                "nodes": e.get("nodes"), "ceiling_nodes": e.get("ceiling_nodes"), "rc": rc, "said": format!("{action} asked, as {record} holds it")}));
    }
    for (seat, e) in part("unchanged") {
        let Some(when) = at(e, "told") else { continue };
        let count = e.get("count").and_then(Value::as_i64).unwrap_or(0);
        keep(seat, when, json!({"seat": seat, "action": "held", "kb": e.get("after_kb"), "session": e.get("session"),
                                "after_kb": e.get("after_kb"), "count": count,
                                "said": format!("held: its last {count} relaunch(es) in a row left it over its ceiling, as {record} holds it")}));
    }
    for (seat, e) in part("busy") {
        let Some(when) = at(e, "since") else { continue };
        let session = e.get("session").and_then(Value::as_str).unwrap_or("?");
        let stands = |key: &str| e.get(key).is_some_and(|p| !p.is_null());
        let asked = if stands("seat_asked") { "seat asked to end its turn, " } else { "" };
        let paged = if stands("paged") { "paged" } else { "not paged yet" };
        keep(seat, when, json!({"seat": seat, "action": "busy", "pid": e.get("pid"), "session": session,
                                "said": format!("held busy on conversation {session} ({asked}{paged}), as {record} holds it")}));
    }
    rows.into_values().collect()
}

struct Projection {
    state: Arc<Mutex<SeatMemState>>,
    /// The memory bound's record, folded once at the start; None once folded.
    record: Option<PathBuf>,
}

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let mut state = hold(&self.state);
        let mut heard = false;
        if let Some(path) = self.record.take() {
            match crate::bodies::read_record(&path) {
                Ok(None) => {}
                Ok(Some(doc)) => {
                    for (at, row) in record_rows(&doc) {
                        let seat = row.get("seat").and_then(Value::as_str).unwrap_or_default();
                        if !state.seats.contains_key(seat) {
                            state.apply(at, &row);
                            heard = true;
                        }
                    }
                }
                Err(why) => return Outcome::Failed(format!("{} {why}", path.display())),
            }
        }
        for ev in ctx.events() {
            if ev.etype == EVENT {
                state.apply(secs(ev.at), &ev.data);
                heard = true;
            }
        }
        if heard { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        Some(hold(&self.state).query())
    }
}

/// Mount `fleet q seat-memory`, duty 2's projection over `state`, which the memory bound's pass shares
/// (crate::seatmem::mount): at its start it folds the holds of `record`, then each `seat.memory` event.
pub fn mount(bones: &Bones, state: Arc<Mutex<SeatMemState>>, record: PathBuf) -> Result<(), String> {
    bones.project(PROJECTION, DUTY, Mount {
        inputs: vec![Input::Event(EVENT.into())],
        due_in: None,
        at_start: true,
        doc: DOC.into(),
        body: Box::new(Projection { state, record: Some(record) }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn the_projection_folds_each_seat_memory_event_and_answers_the_newest_row_per_seat() {
        let root = std::env::temp_dir().join(format!("fleetd-seats-memoryproj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bones = Bones::start(&root).unwrap();
        mount(&bones, Arc::default(), root.join("no-record.json")).unwrap();
        let q = || bones.cli(&["q".into(), PROJECTION.into()]).lines;
        assert_eq!(
            q(),
            vec!["seat-memory: 0 seat(s) asked, recycled or held for passing their family's ceiling (seats.memory_ceiling_mb)"]
        );
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl fleetd_bones::clock::Body for FenceBody {
            fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
                let _ = self.0.send(());
                fleetd_bones::clock::Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("memoryproj-test-fence", DUTY, fleetd_bones::clock::Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: false,
            doc: "test synchronization fence".into(),
            body: Box::new(FenceBody(ftx)),
        }).unwrap();
        bones.post(EVENT, "alpha@10", json!({
            "seat": "alpha", "action": "relaunch", "pid": 10, "kb": 1_572_864, "ceiling_kb": 1_048_576, "said": "asked"
        })).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let lines = q();
            if lines.len() == 2 {
                assert!(lines[0].starts_with("seat-memory: 1 seat(s)"), "{lines:?}");
                assert!(lines[1].contains("alpha") && lines[1].contains("relaunch"), "{lines:?}");
                assert!(lines[1].contains("pid 10 at 1536 MB over 1024 MB: asked"), "{lines:?}");
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the seat.memory event never folded: {lines:?}");
            bones.ask("q:memoryproj-test-fence").unwrap();
            frx.recv_timeout(left).expect("seat.memory fence timed out");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_record_holds_become_rows_newest_per_seat_and_an_untold_count_is_none() {
        let doc = json!({"v": 1,
            "seats": {"a": {"pid": 1, "kb": 2048, "session": "s", "at": 50.0, "rc": null}},
            "unchanged": {"a": {"session": "s", "after_kb": 4096, "count": 1, "at": 60.0, "told": 60.0},
                          "c": {"session": "s", "after_kb": 4096, "count": 1, "at": 60.0}},
            "busy": {"b": {"pid": 2, "session": "s", "since": 70.0, "paged": 80.0}}});
        let rows = record_rows(&doc);
        let seats: Vec<(&str, &str, f64)> = rows.iter().map(|(at, r)| (r["seat"].as_str().unwrap(), r["action"].as_str().unwrap(), *at)).collect();
        assert_eq!(seats, vec![("a", "held", 60.0), ("b", "busy", 70.0)], "{rows:?}");
        assert!(rows[1].1["said"].as_str().unwrap().contains("(paged)"), "{rows:?}");
    }
}
