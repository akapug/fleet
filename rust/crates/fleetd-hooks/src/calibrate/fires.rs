
use super::{jstr, Cfg};
use fleetd_infra::fs::open_no_follow;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io;
use std::path::Path;

struct SeatLog { turns: Vec<(f64, Value)> }
struct FireLogs { seats: BTreeMap<String, SeatLog> }

/// Each whole line of one log generation, through one bounded window (`fleetd_infra::lines`), never the file in one
/// buffer: `each(index, line)` in file order. A read that fails midway stops, after the lines before the fault were
/// handed over.
fn gen_each(path: &Path, mut each: impl FnMut(usize, &[u8])) {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let fh = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(_) => return,
    };
    if !matches!(fh.metadata(), Ok(meta) if meta.is_file()) {
        return;
    }
    let mut index = 0usize;
    let _ = fleetd_infra::lines::Lines::new(fh, 0).for_each(|line| {
        if !line.terminated {
            return;
        }
        each(index, line.bytes());
        index += 1;
    });
}

fn read_fire_logs(cfg: &Cfg) -> FireLogs {
    let dir = cfg.expand(&cfg.str("inject.fire_log_dir", "{global}/.state/whisper-fires"));
    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return FireLogs { seats: BTreeMap::new() },
        Err(_) => return FireLogs { seats: BTreeMap::new() },
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
            Err(_) => return FireLogs { seats: BTreeMap::new() },
        }
    }
    names.sort();
    let mut seats = BTreeMap::new();
    for name in names {
        let Some(seat) = name.strip_suffix(".jsonl") else { continue; };
        let mut turns = Vec::new();
        for gen in [dir.join(format!("{name}.1")), dir.join(&name)] {
            gen_each(&gen, |_, raw| {
                let parsed: Option<Value> = std::str::from_utf8(raw).ok().and_then(|s| serde_json::from_str(s).ok());
                let t = parsed.as_ref().and_then(|v| v.get("t")).and_then(|v| {
                    (!v.is_boolean()).then(|| v.as_f64().or_else(|| v.as_i64().map(|n| n as f64))).flatten()
                });
                let Some(t) = t else { return; };
                let line = parsed.unwrap();
                if jstr(&line, "kind") == "check" { return; }
                if !line.get("session").is_some_and(Value::is_string) || !line.get("fired").is_some_and(Value::is_array) {
                    return;
                }
                turns.push((t, line));
            });
        }
        turns.sort_by(|a, b| a.0.total_cmp(&b.0));
        seats.insert(seat.to_string(), SeatLog { turns });
    }
    FireLogs { seats }
}

/// The store hints each prompt turn was sent, by session, oldest first: `(time, bare ids)`, one entry a turn that sent
/// any. The fire log is what names them: a hint's first delivery is its gloss alone, with no tag and no id, so the
/// transcript's text cannot say which hint it was.
pub(super) fn sent_hints(cfg: &Cfg) -> HashMap<String, Vec<(f64, Vec<String>)>> {
    let mut by_session: HashMap<String, Vec<(f64, Vec<String>)>> = HashMap::new();
    for (t, line) in read_fire_logs(cfg).seats.into_values().flat_map(|s| s.turns) {
        let ids: Vec<String> = line.get("fired").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|v| v.as_str()?.split_once(':'))
            .filter(|(kind, _)| matches!(*kind, "prior" | "heuristic" | "lexicon" | "reference"))
            .map(|(_, id)| id.to_string()).collect();
        if !ids.is_empty() { by_session.entry(jstr(&line, "session").to_string()).or_default().push((t, ids)); }
    }
    for turns in by_session.values_mut() { turns.sort_by(|a, b| a.0.total_cmp(&b.0)); }
    by_session
}