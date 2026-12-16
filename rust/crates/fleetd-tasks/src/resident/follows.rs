//! The follow ledger as a kernel tail (gen3 `fleetd/bones/follows.py:60` `mount`:
//! `kernel.source(FileTail("follow", <global>/<follow.ledger_file>, decode))`). Each row past the cursor is one
//! `follow.record` event at the row's own instant, keyed `<id>@<at>` as gen3's `decode` keys it. The body keeps no state
//! of its own — gen3's `FileTail` keeps only its byte cursor, and the fold that
//! `fleet q follow` reads is the projection's (gen3 `kernel.project("follow", ...)`, a row of its own, still unmounted).
//! A line that is not a JSON object with a string `id` is no record and is skipped, and a pass whose file did not move
//! reads no byte.
//!
//! The mount runs no at-start pass, which gen3's `FileTail` does have (fleetd/bones/events.py:209 resets to offset 0 on
//! a new identity, so gen3's first pass reads the whole ledger). The at-start pass is the one pass whose whole read is
//! paid for at the worst moment — a restart over stores that did not change — and this ledger is the one file the
//! kernel gets bulk-appended to: `tests/follow_wake_coalesce.rs:1` records 758 wakes, 59.2 s CPU and 3.3 GB read from
//! unrelated `follow.jsonl` appends, cured by inspecting only appended bytes. `lifecycle.rs`'s restart bound is the
//! same property measured (its `plant_stores` puts 40 000 rows in `follow.jsonl`): a start pass here reads all of them.
//! What the at-start pass would have folded, the first append after the start carries — a tail is a cursor, not the
//! record. Ledger row `timer:kernel:tail:follow`'s own `check` asks that an append fold within one wake, which is what
//! this gives; the at-start leg is owed post-0.1, and the row stays `gap`/`v01:"post"` until it is built.

use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::work_passes::decode_follow;
use fleetd_bones::Bones;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

/// The ledger registration this is the body of (ledger/duty5.jsonl, `timer:kernel:tail:follow`).
pub const TAIL: &str = "timer:kernel:tail:follow";

struct Tail;

impl Body for Tail {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        // gen3 `decode(line, now)`: the row's own `at` when it is a number, else the run's.
        let now = secs(ctx.now);
        let mut said = Vec::new();
        for (_, delta) in &ctx.deltas {
            for raw in delta.bytes.split(|b| *b == b'\n') {
                let Some(rec) = std::str::from_utf8(raw).ok().and_then(|l| decode_follow(l, now)) else { continue };
                // The key gen3 writes is `"%s@%s" % (row["id"], at)`; `py_str` is Python's `%s` of the JSON value, so a
                // float reads as gen3 wrote it. An `at` no `SystemTime` can hold still folds into the record's instant
                // and is emitted at the run's own, as gen3's kernel clamps an out-of-range `emit(at=)`.
                let key = format!("{}@{}", rec.id, fleetd_bones::tails::py_str(&serde_json::json!(rec.at)));
                let instant = match Duration::try_from_secs_f64(rec.at.max(0.0)) {
                    Ok(d) => UNIX_EPOCH.checked_add(d).unwrap_or(ctx.now),
                    Err(_) => ctx.now,
                };
                said.push((key, instant));
            }
        }
        for (key, at) in &said {
            ctx.emit_at("follow.record", key, serde_json::Value::Null, *at);
        }
        if said.is_empty() { Outcome::Unchanged } else { Outcome::Changed }
    }
}

/// Mount the follow tail on `ledger`, the ledger file `follow.ledger_file` names under the front's global dir.
pub fn mount(bones: &Bones, ledger: PathBuf) -> Result<(), String> {
    let doc = "the follow ledger, one follow.record per row: the promises a seat made";
    bones.mount(TAIL, Mount { inputs: vec![Input::Ledger(ledger)], due_in: None, at_start: false, doc: doc.into(), body: Box::new(Tail) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_bones::clock::Outcome;
    use std::io::Write;

    #[test]
    fn an_at_no_system_time_holds_still_emits_at_the_runs_own_instant() {
        // gen3's decode takes any JSON number as `at`; a row of 1e30 must not panic the clock thread.
        let dir = std::env::temp_dir().join(format!("g5-follow-huge-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("follow.jsonl");
        std::fs::write(&ledger, "").unwrap();
        let bones = Bones::start(&dir).unwrap();
        mount(&bones, ledger.clone()).unwrap();
        // Appended after the mount, since a start over an unchanged file reads no byte.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&ledger)
            .unwrap()
            .write_all(b"{\"id\":\"task/1\",\"at\":1e30,\"owner\":\"seat-a\"}\n")
            .unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < end {
            if bones.job(TAIL).is_some_and(|j| j.runs > 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let job = bones.job(TAIL).expect("mounted");
        assert_eq!(job.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Changed), "{job:?}");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The property `fleetd-front`'s `lifecycle.rs` restart bound rests on (a restart over unchanged stores reads almost
    /// nothing: `UNCHANGED_SLACK_BYTES`). A start pass would read the whole ledger it is mounted on — 40 000 planted rows
    /// cost 8.2 MB against that bound's 740 KB ceiling — so the mount reads no byte of a ledger that was already there.
    #[test]
    fn a_start_over_an_already_written_ledger_reads_no_byte() {
        let dir = std::env::temp_dir().join(format!("g5-follow-no-start-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("follow.jsonl");
        std::fs::write(
            &ledger,
            (0..64)
                .map(|n| serde_json::json!({"id": format!("task/{n}"), "kind": "task", "state": "open", "at": 1795999500.0}).to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let bones = Bones::start(&dir).unwrap();
        mount(&bones, ledger.clone()).unwrap();
        // Longer than the clock's own turn: a start pass would have run by now and said Changed.
        std::thread::sleep(Duration::from_millis(1500));
        let job = bones.job(TAIL).expect("mounted");
        assert_eq!(job.runs, 0, "a start over an unchanged ledger ran: {job:?}");
        assert!(job.last.is_none(), "{job:?}");

        // The first append after the start is what folds; the ledger's own history is not owed.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&ledger)
            .unwrap()
            .write_all(b"{\"id\":\"task/64\",\"kind\":\"task\",\"state\":\"open\",\"at\":1795999600.0}\n")
            .unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < end {
            if bones.job(TAIL).is_some_and(|j| j.runs > 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let job = bones.job(TAIL).expect("mounted");
        assert_eq!(job.runs, 1, "the append woke it once: {job:?}");
        assert_eq!(job.last.as_ref().map(|r| &r.outcome), Some(&Outcome::Changed), "{job:?}");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}