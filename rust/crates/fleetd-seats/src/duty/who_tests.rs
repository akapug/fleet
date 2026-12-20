//! `SeatsDuty::who_is_now`: one answer to "who is this now", for every router that stored a seat name earlier.
use super::*;
use crate::wake::rest;
use std::sync::atomic::{AtomicU64, Ordering};

struct Estate { root: PathBuf, global: PathBuf, duty: SeatsDuty }

impl Drop for Estate {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
}

impl Estate {
    fn new(settings: Value) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-who-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        std::fs::create_dir_all(state.join("seats")).unwrap();
        std::fs::write(global.join("settings.json"), settings.to_string()).unwrap();
        let duty = SeatsDuty::new(&global, &state, None);
        Estate { root, global, duty }
    }

    fn seat(&self, name: &str) {
        let mut rec = json!({"v": 2, "seat": name, "harness": "claude-native"});
        record::put_map(&self.duty.register(), name, rec.as_object_mut().unwrap()).unwrap();
    }

    /// The rename lineage: `old` was renamed to `new`.
    fn renamed(&self, old: &str, new: &str) {
        let dir = self.global.join(".state");
        std::fs::create_dir_all(&dir).unwrap();
        let doc = json!({"by_name": {old: "a1", new: "a1"}, "actors": {"a1": {"canonical_name": new, "aliases": [old]}}});
        std::fs::write(dir.join("actors.json"), doc.to_string()).unwrap();
    }

    fn rest(&self, name: &str) {
        rest::mark(&self.global, name, "a pause", "lead-a", "owner", None, record::now_epoch()).unwrap();
    }
}

fn known(got: Result<Resolved, crate::Error>) -> Now {
    match got.expect("the records read") {
        Resolved::Known(now) => now,
        Resolved::Unknown => panic!("the name is UNKNOWN"),
    }
}

#[test]
fn a_name_no_record_knows_is_unknown_and_a_current_name_is_not() {
    let e = Estate::new(json!({}));
    e.seat("seat-new");
    assert_eq!(e.duty.who_is_now("nobody-by-this-name").unwrap(), Resolved::Unknown);
    assert_eq!(e.duty.who_is_now("  ").unwrap(), Resolved::Unknown);
    let now = known(e.duty.who_is_now("seat-new"));
    assert_eq!((now.current.as_str(), now.state, now.renamed(), now.cover), ("seat-new", SeatNow::Live, false, None));
}

#[test]
fn a_former_name_resolves_to_the_seat_it_became() {
    let e = Estate::new(json!({}));
    e.renamed("seat-old", "seat-new");
    e.seat("seat-new");
    let now = known(e.duty.who_is_now("seat-old"));
    assert_eq!((now.current.as_str(), now.renamed(), now.route_to()), ("seat-new", true, "seat-new"));
    assert!(e.duty.same_seat("seat-old", "seat-new"));
    assert!(!e.duty.same_seat("seat-old", "seat-other"));
}

#[test]
fn a_former_name_whose_own_record_still_stands_is_its_own_seat() {
    let e = Estate::new(json!({}));
    e.renamed("seat-old", "seat-new");
    e.seat("seat-new");
    e.seat("seat-old");
    assert_eq!(known(e.duty.who_is_now("seat-old")).current, "seat-old");
}

#[test]
fn a_resting_seats_work_reaches_its_cover() {
    let e = Estate::new(json!({"seats.integrator_seat": "lead-a"}));
    e.seat("seat-b");
    e.seat("lead-a");
    e.rest("seat-b");
    let now = known(e.duty.who_is_now("seat-b"));
    assert_eq!((now.state, now.cover.as_deref(), now.route_to()), (SeatNow::Resting, Some("lead-a"), "lead-a"));
    assert_eq!(known(e.duty.who_is_now("lead-a")).state, SeatNow::Live);
}

#[test]
fn a_hold_setting_names_no_cover() {
    let e = Estate::new(json!({"seats.integrator_seat": "lead-a", "seats.rest_rows_to": "hold"}));
    e.seat("seat-b");
    e.seat("lead-a");
    e.rest("seat-b");
    let now = known(e.duty.who_is_now("seat-b"));
    assert_eq!((now.state, now.cover.as_deref(), now.route_to()), (SeatNow::Resting, None, "seat-b"));
}

#[test]
fn a_rest_record_that_does_not_read_holds_the_seat_never_frees_it() {
    let e = Estate::new(json!({}));
    e.seat("seat-b");
    e.rest("seat-b");
    std::fs::write(crate::lifecycle::rest_path(&e.global, "seat-b"), "{ not json").unwrap();
    assert_eq!(known(e.duty.who_is_now("seat-b")).state, SeatNow::Resting);
}
