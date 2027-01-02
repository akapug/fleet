//! A run of a seat's own program inside that seat's session: it carries the seat's name and is not the seat. Two readers: the
//! Stop chain's holds (fleetd-hooks `chat_stop`) and the wait that fleet's hook keeps (fleetd-chat `chat.wait`).

use serde_json::{Map, Value};

/// Whether the caller `from`, in session `sid`, is a run the seat of `record` started inside its own session, not
/// the seat's enrolled session: an `agy --print` helper inherits FLEET_CHAT_NAME, so it was held for the seat's
/// beacon and the seat's rows. Four facts say so together: the caller's session is not the one the seat's record
/// holds; the record's session process is alive under the start it was recorded with; and the nearest process above
/// the caller that runs the same program as that session is another process. A fold, a `/clear` or a resume keeps
/// the recorded process or ends it, so a seat whose record lags its new session is still the seat; a record or a
/// tree that does not read says no.
pub fn nested_run(record: &Map<String, Value>, sid: &str, from: Option<u32>) -> bool {
    let text = |key: &str| record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let Some(enrolled) = text("session") else { return false };
    let Some(pid) = record.get("session_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) else { return false };
    let born = fleetd_infra::proc::process_starttime(pid).map(|at| format!("proc:{at}"));
    if sid == enrolled || born.is_none() || born.as_deref() != text("session_pid_identity") {
        return false;
    }
    let Some((program, _)) = fleetd_infra::proc::process_comm_and_ppid(pid) else { return false };
    runs_under_another(from, pid, &program, fleetd_infra::proc::process_comm_and_ppid)
}

/// Whether the nearest process from `from` up that runs `program` is one other than `session`. No such process, or a tree
/// that stops reading first: false.
fn runs_under_another(from: Option<u32>, session: u32, program: &str, parent: impl Fn(u32) -> Option<(String, u32)>) -> bool {
    let mut at = from.unwrap_or(0);
    for _ in 0..NESTED_LINEAGE_MAX {
        if at <= 1 {
            return false;
        }
        let Some((comm, up)) = parent(at) else { return false };
        if at == session || comm == program {
            return at != session;
        }
        at = up;
    }
    false
}

/// How far up [`nested_run`] reads: a hook runs a few shells under its own harness.
const NESTED_LINEAGE_MAX: usize = 16;

#[cfg(test)]
mod tests {
    use super::runs_under_another;

    /// A seat's own session holds a turn end for the seat; a helper run of the same program under its name does not.
    #[test]
    fn only_a_nearer_run_of_the_same_program_is_nested() {
        let tree = |pid: u32| {
            let row = |comm: &str, up: u32| Some((comm.to_owned(), up));
            match pid {
                100 => row("agy", 1),     // the seat's enrolled session
                110 => row("bash", 100),  // its hook shell
                200 => row("agy", 110),   // a one-shot run it started
                210 => row("sh", 200),    // that run's hook shell
                300 => row("node", 1),    // another program altogether
                _ => None,
            }
        };
        let nested = |from: Option<u32>| runs_under_another(from, 100, "agy", tree);
        assert!(nested(Some(210)) && nested(Some(200)), "the one-shot run's own Stop");
        assert!(!nested(Some(110)) && !nested(Some(100)), "the seat's own Stop holds as before");
        assert!(!nested(Some(300)) && !nested(Some(999)) && !nested(None), "what cannot be told is the seat's own");
        assert!(!runs_under_another(Some(5), 100, "agy", |_| Some(("sh".into(), 5))), "a tree with no end stops reading");
    }
}
