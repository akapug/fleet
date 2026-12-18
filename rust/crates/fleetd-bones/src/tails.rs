
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::secs;
use crate::loops::{
    decode_decisions_line, decode_journal_line, decode_kernel_line, decode_ledger_line, BusEvent, ColdSeeker,
    CursorMark, DecodeAction, FileTail, LoopState, LoopsSettings, RawEvent, LOOP_LEDGER,
};
use crate::{heal, Bones, Mounter};
use fleetd_infra::tail::{seek_since, stat_key};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read as IoRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
pub(crate) use fleetd_infra::json::truthy_opt as truthy;

/// Bisection grain & line probe count matching `fleetd_infra::ledger_resume`.
const SEEK_GRAIN: u64 = 64 << 10;
const SEEK_PROBE: usize = 64;
/// `calibrate` scans back `calibrate.days` (default 7d), so a row written at wall time W can carry `t >= W - 7d`.
const LABELS_SEEK_SLACK_S: f64 = 7.0 * 86_400.0;
/// Safety slack for monotonic ledgers against clock/ordering jitter.
const MONOTONIC_SEEK_SLACK_S: f64 = 3_600.0;
/// Backward step size when `release` walks past `bones.retain_days` to cover the last non-flip-intent deploy.
const RELEASE_BACK_CHUNK: u64 = 256 << 10;

/// The loop ratings the four loop tails fold and `fleet q loops` reads.
pub type Fold = Arc<Mutex<LoopState>>;

pub type Decoder = Box<dyn FnMut(&str, f64) -> DecodeAction + Send>;

/// One file of a tail and how its lines decode.
struct Read {
    tail: FileTail,
    decode: Decoder,
}

/// A tail job: its reads, and the loop ratings its events fold too (with their horizon), if it is a loop tail, or the
/// heal projection (with its window in days) and each read's fault and skips, if it is a heal tail.
struct Tail {
    reads: Vec<Read>,
    fold: Option<(Fold, f64)>,
    heal: Option<(heal::Fold, f64)>,
    max_bytes: u64,
    /// The cursor `reads[0]` held for the inode it rotated away from, kept until `reads[1]`
    /// has adopted it — a rotation can land while a run is between the two reads, after which
    /// `reads[0]`'s identity already names the new file and the old cursor would be lost.
    donor: Option<CursorMark>,
}

/// If `reads[0]` rotated and its prior inode now lives at `reads[1]` (e.g. `inject-ledger.jsonl` -> `.1`),
/// hand off `reads[0]`'s cursor so `reads[1]` resumes at the exact byte offset with zero dropped or duplicated lines.
/// `donor` is the mark `reads[0]` held for that inode before a poll moved it to a new file; without it a rotation
/// landing between this run's two reads would reset `reads[1]` to byte 0 and re-emit the whole rotated file.
fn handoff_rotated(reads: &mut [Read], donor: Option<CursorMark>) {
    if reads.len() < 2 { return; }
    let mark = match donor {
        Some(mark) => mark,
        None => {
            let Some(mark) = reads[0].tail.mark() else { return };
            if stat_key(&reads[0].tail.path).ok().flatten().is_some_and(|st| (st.dev, st.ino) == mark.identity) { return; }
            mark
        }
    };
    if reads[1].tail.identity == Some(mark.identity) { return; }
    let Ok(Some(rot)) = stat_key(&reads[1].tail.path) else { return };
    if (rot.dev, rot.ino) == mark.identity && rot.size >= mark.offset {
        reads[1].tail.adopt_mark(&mark);
    }
}

impl Body for Tail {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let (mut polled, mut faults, mut budget) = (Vec::new(), Vec::new(), self.max_bytes);
        let mut more_why: Option<String> = None;
        for i in 0..self.reads.len() {
            if i == 1 {
                handoff_rotated(&mut self.reads, self.donor);
                if self.donor.is_some_and(|d| self.reads[1].tail.identity == Some(d.identity)) {
                    self.donor = None;
                }
            }
            let pre = if i == 0 && self.reads.len() > 1 { self.reads[0].tail.mark() } else { None };
            let (slice, tail_name, tail_why) = {
                let Read { tail, decode } = &mut self.reads[i];
                (tail.poll_bounded(now, budget, decode), tail.name.clone(), tail.why.clone())
            };
            if let (Some(before), Some(after)) = (pre, self.reads[0].tail.identity) {
                if after != before.identity {
                    self.donor = Some(before);
                }
            }
            let (has_more, remaining, bytes_read) = (slice.has_more(), slice.remaining_bytes, slice.bytes_read);
            polled.extend(slice.events.into_iter().map(|e| (tail_name.clone(), e)));
            if let Some(why) = tail_why { faults.push(format!("{tail_name}: {why}")); }
            if has_more {
                more_why = Some(format!("tail {tail_name}: {remaining} bytes past bones.ledger_read_max_bytes"));
                break;
            }
            budget = budget.saturating_sub(bytes_read);
            if budget == 0 {
                more_why = self.reads[i + 1..].iter().find_map(|next| {
                    let rem = next.tail.unread_bytes();
                    (rem > 0).then(|| format!("tail {}: {rem} bytes past bones.ledger_read_max_bytes", next.tail.name))
                });
                break;
            }
        }
        if let Some(why) = more_why { ctx.more(why); }
        // The ratings fold the whole batch under one hold, so a reader never sees part of a read.
        if let Some((fold, horizon)) = &self.fold {
            let mut state = hold(fold);
            for (source, e) in &polled {
                let ev = BusEvent { seq: 0, etype: e.etype.clone(), at: e.at, key: e.key.clone(), data: e.data.clone(), source: source.clone() };
                state.apply(&ev, *horizon);
            }
        }
        if let Some((heal, window_days)) = &self.heal {
            let mut state = hold(heal);
            for r in &self.reads {
                let t = &r.tail;
                let read = heal::SourceRead { name: t.name.clone(), why: t.why.clone(), skipped: t.skipped, skip_why: t.skip_why.clone() };
                match state.sources.iter_mut().find(|s| s.name == t.name) {
                    Some(s) => *s = read,
                    None => state.sources.push(read),
                }
            }
            for (_, e) in &polled {
                state.apply(&e.etype, e.at, &e.key, &e.data, *window_days);
            }
        }
        let moved = !polled.is_empty();
        for (_, e) in polled {
            ctx.emit_at(&e.etype, &e.key, e.data, instant(e.at));
        }
        match (faults.is_empty(), moved) {
            (false, _) => Outcome::Failed(faults.join("; ")),
            (true, true) => Outcome::Changed,
            (true, false) => Outcome::Unchanged,
        }
    }
}

fn instant(at: f64) -> SystemTime {
    crate::clock::safe_system_time(at)
}

pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => fleetd_infra::pyjson::float_repr(n.as_f64().unwrap_or_default()),
        other => other.to_string(),
    }
}

/// Python truthiness of a JSON value.
fn row(line: &str) -> Option<Map<String, Value>> {
    match fleetd_infra::json::decode::<Value>(line.as_bytes()) {
        Ok(Value::Object(o)) => Some(o),
        _ => None,
    }
}

fn events(e: Vec<RawEvent>) -> DecodeAction {
    DecodeAction::Events(e)
}

fn get(o: &Map<String, Value>, k: &str) -> Value {
    o.get(k).cloned().unwrap_or(Value::Null)
}

fn release(line: &str, actions: &[String]) -> DecodeAction {
    let Some(o) = row(line) else { return events(Vec::new()) };
    let action = o.get("action").and_then(Value::as_str).filter(|a| actions.iter().any(|x| x == a));
    let (Some(action), Some(commit)) = (action, o.get("commit").and_then(Value::as_str)) else {
        return events(Vec::new());
    };
    let Some(at) = o.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc) else {
        return events(Vec::new());
    };
    let head: String = commit.chars().take(12).collect();
    events(vec![RawEvent {
        etype: "release.flipped".into(),
        at: at.as_unix_f64(),
        key: format!("release/{head}@{}", py_str(&get(&o, "ts"))),
        data: json!({"commit": commit, "action": action}),
    }])
}

fn seat_lsp(line: &str) -> DecodeAction {
    let Some(o) = row(line) else { return events(Vec::new()) };
    let Some(at) = o.get("at").filter(|v| v.is_number()).and_then(Value::as_f64) else {
        return events(Vec::new());
    };
    let seat = o.get("seat");
    if seat.is_some_and(|s| !s.is_null() && !s.is_string()) {
        return events(Vec::new());
    }
    let Some(seat) = seat else { return DecodeAction::Fault("KeyError".into()) };
    let who = if truthy(Some(seat)) { py_str(seat) } else { "all".into() };
    events(vec![RawEvent {
        etype: "seat.lsp_cap".into(),
        at,
        key: format!("lspcap/{who}/{}", py_str(&o["at"])),
        data: json!({"seat": seat, "state": get(&o, "state"), "cap_mb": get(&o, "cap_mb"),
                     "ceiling_mb": get(&o, "ceiling_mb"), "why": get(&o, "why")}),
    }])
}

fn label(line: &str, now: f64, window_s: f64) -> DecodeAction {
    let Some(o) = row(line) else { return DecodeAction::Fault("ValueError".into()) };
    let Some(rule) = o.get("rule").and_then(Value::as_str) else { return DecodeAction::Fault("ValueError".into()) };
    let t = get(&o, "t");
    if t.is_null() {
        return DecodeAction::Skip(format!("undated {} row for {rule}", py_str(&get(&o, "label"))));
    }
    let Some(at) = t.as_f64() else { return DecodeAction::Fault("ValueError".into()) };
    let force = o.get("force").and_then(Value::as_str).filter(|f| ["whisper", "steer", "block"].contains(f));
    let Some(force) = force.filter(|_| at >= now - window_s) else { return events(Vec::new()) };
    if !rule.starts_with("store:") && !rule.starts_with("guard:") {
        return events(Vec::new());
    }
    let cell = match o.get("cell") {
        Some(Value::Array(ws)) => Value::from(ws.iter().filter(|w| truthy(Some(w))).map(py_str).collect::<Vec<_>>()),
        _ => Value::Null,
    };
    let how = o.get("how").and_then(Value::as_str).filter(|h| ["MEASURED", "INFERRED"].contains(h)).unwrap_or("MEASURED");
    events(vec![RawEvent {
        etype: "rule.label".into(),
        at,
        key: format!("label/{}/{}/{rule}/{}", py_str(&get(&o, "session")), py_str(&get(&o, "turn")), py_str(&t)),
        data: json!({"rule": rule, "force": force, "label": get(&o, "label"), "how": how, "cell": cell}),
    }])
}

fn inject(line: &str, now: f64, window_s: f64) -> DecodeAction {
    if !["\"pinned\"", "\"suppressed_pinned\"", "\"pinned_over_budget\""].iter().any(|k| line.contains(k)) {
        return events(Vec::new());
    }
    let Some(o) = row(line) else { return events(Vec::new()) };
    let strs = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let fired = o.get("fired").and_then(|f| f.get("pinned"));
    let budget = o.get("pinned_over_budget");
    let measured = budget.and_then(Value::as_array).is_some_and(|b| b.iter().all(Value::is_string));
    let dropped = if measured { strs(budget) } else { Vec::new() };
    let held = o.get("suppressed_pinned");
    let at = o.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64);
    let Some(at) = at.filter(|at| *at >= now - window_s) else { return events(Vec::new()) };
    if !(truthy(fired) || !dropped.is_empty() || truthy(held)) {
        return events(Vec::new());
    }
    let attempt = o.get("_fleet_inject_ledger").and_then(|l| l.get("attempt")).filter(|a| truthy(Some(a)));
    let ident = attempt.map_or_else(
        || format!("{}/{}/{}", py_str(&get(&o, "session")), py_str(&get(&o, "turn")), py_str(&get(&o, "ts"))),
        py_str,
    );
    events(vec![RawEvent {
        etype: "rule.pinned".into(),
        at,
        key: format!("pinned/{ident}"),
        data: json!({"pinned": strs(fired), "dropped": dropped, "budget_measured": measured,
                     "held": strs(held).len(), "why": get(&o, "pinned_over_why")}),
    }])
}

fn epoch(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) if !s.is_empty() => {
            UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64)
        }
        _ => None,
    }
}

fn owner_push(line: &str, now: f64, horizon_s: f64) -> DecodeAction {
    if line.trim().is_empty() {
        return events(Vec::new());
    }
    let Some(o) = row(line) else {
        return DecodeAction::Fault("ValueError".into());
    };
    let id = o.get("id").filter(|v| truthy(Some(v)));
    if !fleetd_infra::json::py_eq_int(o.get("v"), 1) || id.is_none() {
        return events(Vec::new());
    }
    let Some(at) = fleetd_infra::json::py_float(o.get("at")).filter(|t| t.is_finite()) else {
        return DecodeAction::Fault("ValueError".into());
    };
    if at < now - horizon_s {
        return events(Vec::new());
    }
    let id = id.expect("checked");
    events(vec![RawEvent {
        etype: "owner.push".into(),
        at,
        key: format!("{}/{}", py_str(id), py_str(o.get("phase").unwrap_or(&Value::Null))),
        data: Value::Object(o),
    }])
}

fn owner_card(line: &str, now: f64, horizon_s: f64) -> DecodeAction {
    if !line.contains("\"verdict\"") {
        return events(Vec::new());
    }
    let Some(o) = row(line) else {
        return DecodeAction::Fault("ValueError".into());
    };
    let (Some(id), Some(verdict)) = (
        o.get("id").filter(|v| truthy(Some(v))),
        o.get("verdict").and_then(Value::as_object),
    ) else {
        return events(Vec::new());
    };
    let Some(at) = epoch(verdict.get("ts")) else {
        return events(Vec::new());
    };
    if at < now - horizon_s {
        return events(Vec::new());
    }
    events(vec![RawEvent {
        etype: "owner.card".into(),
        at,
        key: format!("{}@{}", py_str(id), at as i64),
        data: json!({"id": id, "status": o.get("status").cloned().unwrap_or(Value::Null)}),
    }])
}

fn ratings(r: Result<Vec<RawEvent>, String>) -> DecodeAction {
    match r {
        Ok(e) => DecodeAction::Events(e),
        Err(why) => DecodeAction::Fault(why),
    }
}

fn read(name: &str, path: PathBuf, decode: Decoder) -> Read {
    Read { tail: FileTail::new(name, path), decode }
}

fn read_seeking(name: &str, path: PathBuf, seeker: ColdSeeker, decode: Decoder) -> Read {
    Read { tail: FileTail::new(name, path).with_cold_seek(seeker), decode }
}

fn raw_obj(raw: &[u8]) -> Option<Map<String, Value>> {
    match fleetd_infra::json::decode::<Value>(raw) {
        Ok(Value::Object(o)) => Some(o),
        _ => None,
    }
}

fn ts_field_t(raw: &[u8]) -> Option<f64> {
    raw_obj(raw)?.get("t").and_then(Value::as_f64).filter(|t| t.is_finite())
}

fn ts_field_iso(raw: &[u8]) -> Option<f64> {
    raw_obj(raw)?
        .get("ts")
        .and_then(Value::as_str)
        .and_then(UtcTimestamp::parse_iso_utc)
        .map(UtcTimestamp::as_unix_f64)
}

fn ts_field_at(raw: &[u8]) -> Option<f64> {
    fleetd_infra::json::py_float(raw_obj(raw)?.get("at")).filter(|t| t.is_finite())
}

fn ts_field_epoch(raw: &[u8]) -> Option<f64> {
    fleetd_infra::json::py_float(raw_obj(raw)?.get("epoch")).filter(|t| t.is_finite())
}

fn ts_journal(raw: &[u8]) -> Option<f64> {
    epoch(raw_obj(raw)?.get("ts")).filter(|t| t.is_finite())
}

fn seek_window(window_s: f64, slack_s: f64, ts_of: fn(&[u8]) -> Option<f64>) -> ColdSeeker {
    Box::new(move |file, size, now| {
        if size <= SEEK_GRAIN {
            return Ok(0);
        }
        let since = now - window_s - slack_s;
        seek_since(file, size, since, SEEK_GRAIN, SEEK_PROBE, ts_of)
    })
}

fn align_next_line(file: &mut std::fs::File, offset: u64) -> std::io::Result<u64> {
    if offset == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut raw = Vec::new();
    let n = BufReader::new(file).read_until(b'\n', &mut raw)? as u64;
    Ok(offset + n)
}

fn scan_flips_range(
    file: &mut std::fs::File,
    start: u64,
    end: u64,
    actions: &[String],
) -> std::io::Result<Vec<(String, String)>> {
    if start >= end || actions.is_empty() {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(64 * 1024, IoRead::by_ref(file).take(end - start));
    let mut raw = Vec::new();
    let mut flips = Vec::new();
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n == 0 || !raw.ends_with(b"\n") {
            break;
        }
        let Ok(line) = std::str::from_utf8(&raw) else { continue };
        if !actions.iter().any(|a| line.contains(a.as_str())) {
            continue;
        }
        let Some(o) = row(line) else { continue };
        let Some(action) = o.get("action").and_then(Value::as_str).filter(|a| actions.iter().any(|x| x == a)) else {
            continue;
        };
        let Some(commit) = o.get("commit").and_then(Value::as_str) else { continue };
        if o.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).is_none() {
            continue;
        }
        flips.push((action.to_string(), commit.to_string()));
    }
    Ok(flips)
}

/// Cold-start seeker for `release`: bisects to `now - retain_s - slack`, then walks backward in bounded chunks
/// if needed until `[start..size]` covers the latest non-`flip-intent` flip AND a distinct prior commit (so
/// `LandsState.release` and `LandsState.flip.at` are exact even when the last deploy predates `retain_s`).
fn seek_release_tail(actions: Vec<String>, retain_s: f64) -> ColdSeeker {
    Box::new(move |file, size, now| {
        if size <= SEEK_GRAIN {
            return Ok(0);
        }
        let since = now - retain_s - MONOTONIC_SEEK_SLACK_S;
        let mut start = seek_since(file, size, since, SEEK_GRAIN, SEEK_PROBE, ts_journal)?;
        let mut end = size;
        let mut latest_commit: Option<String> = None;
        let mut has_non_intent = false;
        let mut covered_prior_commit = false;
        loop {
            let chunk = scan_flips_range(file, start, end, &actions)?;
            for (action, commit) in chunk.iter().rev() {
                if action != "flip-intent" {
                    has_non_intent = true;
                }
                match latest_commit.as_deref() {
                    None => latest_commit = Some(commit.clone()),
                    Some(lc) if lc != commit => covered_prior_commit = true,
                    _ => {}
                }
            }
            if (has_non_intent && covered_prior_commit) || start == 0 {
                break;
            }
            end = start;
            let step = start.saturating_sub(RELEASE_BACK_CHUNK);
            let aligned = if step == 0 { 0 } else { align_next_line(file, step)? };
            start = if aligned >= end { 0 } else { aligned };
        }
        Ok(start)
    })
}

fn mount_tail(bones: &Bones, name: &str, doc: &str, reads: Vec<Read>, fold: Option<(Fold, f64)>) -> Result<(), String> {
    mount_reads(bones, name, doc, Tail { reads, fold, heal: None, max_bytes: 0, donor: None })
}

fn mount_reads(bones: &Bones, name: &str, doc: &str, mut body: Tail) -> Result<(), String> {
    body.max_bytes = bones.settings().ledger_read_max_bytes;
    let inputs = body.reads.iter().map(|r| Input::File(r.tail.path.clone())).collect();
    let body = Box::new(body);
    let m = Mount { inputs, due_in: None, at_start: true, doc: doc.into(), body };
    bones.mount(&format!("timer:kernel:tail:{name}"), m)
}

/// Mount another duty's `kernel-filetail` job on `bones` over one or more append-only ledgers.
pub fn mount_custom(bones: &Bones, name: &str, doc: &str, sources: Vec<(String, PathBuf, Decoder)>) -> Result<(), String> {
    let reads = sources.into_iter().map(|(n, path, decode)| read(&n, path, decode)).collect();
    mount_tail(bones, name, doc, reads, None)
}

/// Mount duty 5's ledger tails on `bones` over the fleet global dir `global` (its state root): the release journal and the seat-lsp ledger always; with `fold` (`heal.enabled`), the rule labels and the inject ledger, folding `heal` (the projection `fleet q heal` reads), and the four loop records, the loop tails folding `fold` too.
pub fn mount(bones: &Bones, fold: Option<&Fold>, heal: Option<&heal::Fold>, fab: Option<&Path>, machine: Option<&str>, loops: &LoopsSettings) -> Result<(), String> {
    let settings = bones.settings();
    let global = bones.state_root().to_path_buf();
    let state = global.join(".state");
    let journal = global.join("artifacts").join("fleet").join("journal.jsonl");
    let actions = settings.release_flip_actions.clone();
    let flips = read_seeking(
        "release",
        journal.clone(),
        seek_release_tail(actions.clone(), settings.retain.as_secs_f64()),
        Box::new(move |l, _| release(l, &actions)),
    );
    mount_tail(bones, "release", "the release journal's flips, as release.flipped", vec![flips], None)?;
    let lsp = read("seat-lsp", state.join("seat-lsp.jsonl"), Box::new(|l, _| seat_lsp(l)));
    mount_tail(bones, "seat-lsp", "each seat's language-server cap, as seat.lsp_cap", vec![lsp], None)?;
    let Some(fold) = fold else { return Ok(()) };
    let window = settings.heal_window.as_secs_f64();
    let labels = read_seeking(
        "labels",
        state.join("calibrate").join("labels.jsonl"),
        seek_window(window, LABELS_SEEK_SLACK_S, ts_field_t),
        Box::new(move |l, now| label(l, now, window)),
    );
    let heals = || heal.map(|h| (Arc::clone(h), window / 86_400.0));
    mount_reads(bones, "labels", "calibrate's rule labels, as rule.label", Tail { reads: vec![labels], fold: None, heal: heals(), max_bytes: 0, donor: None })?;
    let ledger = state.join("inject-ledger.jsonl");
    let rotated = state.join("inject-ledger.jsonl.1");
    let injects = vec![
        read_seeking("inject", ledger, seek_window(window, MONOTONIC_SEEK_SLACK_S, ts_field_iso), Box::new(move |l, now| inject(l, now, window))),
        read_seeking("inject.1", rotated, seek_window(window, MONOTONIC_SEEK_SLACK_S, ts_field_iso), Box::new(move |l, now| inject(l, now, window))),
    ];
    mount_reads(bones, "inject", "the inject ledger's pinned fires, as rule.pinned", Tail { reads: injects, fold: None, heal: heals(), max_bytes: 0, donor: None })?;
    let horizon = loops.horizon_s();
    let folds = || Some((Arc::clone(fold), horizon));
    let own = read_seeking(
        "loop-outcomes",
        state.join(LOOP_LEDGER),
        seek_window(horizon, MONOTONIC_SEEK_SLACK_S, ts_field_at),
        Box::new(move |l, now| ratings(decode_ledger_line(l, now, horizon))),
    );
    mount_tail(bones, "loop-outcomes", "the loops' outcome ledger, folded into fleet q loops", vec![own], folds())?;
    let outcomes = global.join(&settings.outcomes_file);
    let kernel = read_seeking(
        "loop-kernel-outcomes",
        outcomes,
        seek_window(horizon, MONOTONIC_SEEK_SLACK_S, ts_field_at),
        Box::new(move |l, now| ratings(decode_kernel_line(l, now, horizon))),
    );
    mount_tail(bones, "loop-kernel-outcomes", "the kernel remedies' done rows, as loop episodes", vec![kernel], folds())?;
    let machine = machine.unwrap_or_default().to_string();
    let hands = read_seeking(
        "release-journal-hands",
        journal,
        seek_window(horizon, MONOTONIC_SEEK_SLACK_S, ts_journal),
        Box::new(move |l, now| ratings(decode_journal_line(l, now, horizon, &machine))),
    );
    mount_tail(bones, "release-journal-hands", "release flips done by hand, as loop.hand", vec![hands], folds())?;
    if let Some(fab) = fab {
        let decisions = fab.join(".state").join("release-follow").join("decisions.jsonl");
        let canary = read_seeking(
            "canary-decisions",
            decisions,
            seek_window(horizon, MONOTONIC_SEEK_SLACK_S, ts_field_epoch),
            Box::new(move |l, now| ratings(decode_decisions_line(l, now, horizon))),
        );
        mount_tail(bones, "canary-decisions", "the release follow's canary rollbacks, as loop episodes", vec![canary], folds())?;
    }
    Ok(())
}

fn land_cost(line: &str, _now: f64) -> DecodeAction {
    let Some(o) = row(line) else { return events(Vec::new()) };
    let (Some(sha), Some(at)) = (
        o.get("sha").and_then(Value::as_str),
        o.get("ts").and_then(Value::as_f64),
    ) else {
        return events(Vec::new());
    };
    let ident = o.get("id").map_or_else(|| sha.to_string(), py_str);
    let cost = o.get("cost").filter(|c| c.is_object()).cloned().unwrap_or(Value::Null);
    let mut data = Map::new();
    data.insert("sha".into(), sha.into());
    data.insert("by".into(), get(&o, "by"));
    data.insert("cost".into(), cost);
    for key in ["identity", "range", "tests"] {
        data.insert(key.into(), get(&o, key));
    }
    events(vec![RawEvent { etype: "land.cost".into(), at, key: format!("landcost/{ident}"), data: Value::Object(data) }])
}

pub fn mount_land_cost(mounter: &Mounter, ledger: &Path, heal_fold: &heal::Fold, window_days: f64, max_bytes: u64) -> Result<(), String> {
    let reads = vec![read("land-cost", ledger.to_path_buf(), Box::new(land_cost))];
    let inputs: Vec<Input> = reads.iter().map(|r| Input::File(r.tail.path.clone())).collect();
    let body = Tail { reads, fold: None, heal: Some((Arc::clone(heal_fold), window_days)), max_bytes, donor: None };
    let m = Mount { inputs, due_in: None, at_start: true, doc: "the land ledger's cost rows, as land.cost".into(), body: Box::new(body) };
    mounter.mount("timer:kernel:tail:land-cost", m)
}

pub fn mount_owner(bones: &Bones, owner_pushes: &Path, owner_decisions: &Path, window_h: f64) -> Result<(), String> {
    let horizon_s = window_h * 3600.0 + 86400.0;
    let pushes = read_seeking(
        "owner-pushes",
        owner_pushes.to_path_buf(),
        seek_window(horizon_s, MONOTONIC_SEEK_SLACK_S, ts_field_at),
        Box::new(move |l, now| owner_push(l, now, horizon_s)),
    );
    mount_tail(bones, "owner-pushes", "the owner push record, as owner.push", vec![pushes], None)?;
    let cards = read(
        "owner-cards",
        owner_decisions.to_path_buf(),
        Box::new(move |l, now| owner_card(l, now, horizon_s)),
    );
    mount_tail(bones, "owner-cards", "the decision cards' verdicts, as owner.card", vec![cards], None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_push_rejects_non_finite_at_and_uses_shared_py_readers() {
        for v in [json!(1), json!(1.0), json!(true)] {
            let line = json!({"v": v, "id": "p1", "at": " 1_000.5 ", "phase": "intent"}).to_string();
            match owner_push(&line, 1100.0, 3600.0) {
                DecodeAction::Events(evs) => {
                    assert_eq!(evs.len(), 1, "v {v}");
                    assert_eq!(evs[0].at, 1000.5);
                }
                other => panic!("expected event for v {v}: {other:?}"),
            }
        }
        let str_v = json!({"v": "1", "id": "p1", "at": 1000.0}).to_string();
        assert!(matches!(owner_push(&str_v, 1100.0, 3600.0), DecodeAction::Events(ref e) if e.is_empty()));
        for bad in ["nan", "NaN", "inf", "-inf", "Infinity"] {
            let line = json!({"v": 1, "id": "p1", "at": bad, "phase": "intent"}).to_string();
            assert!(
                matches!(owner_push(&line, 1100.0, 3600.0), DecodeAction::Fault(_)),
                "non-finite at={bad} must fault, not bypass horizon"
            );
        }
    }

    #[test]
    fn land_cost_decodes_rows_and_skips_bad_ones() {
        let line = json!({"id": "l1", "sha": "abc123", "ts": 1700000000.5, "by": "seat-a",
                          "cost": {"test_s": 3.5}, "identity": "dev", "range": "a..b", "tests": 4}).to_string();
        match land_cost(&line, 0.0) {
            DecodeAction::Events(evs) => {
                assert_eq!(evs.len(), 1);
                assert_eq!(evs[0].etype, "land.cost");
                assert_eq!(evs[0].at, 1700000000.5);
                assert_eq!(evs[0].key, "landcost/l1");
                assert_eq!(evs[0].data["sha"], "abc123");
                assert_eq!(evs[0].data["cost"]["test_s"], 3.5);
                assert_eq!(evs[0].data["tests"], 4);
            }
            other => panic!("expected one land.cost: {other:?}"),
        }
        let no_id = json!({"sha": "def456", "ts": 1700000001}).to_string();
        match land_cost(&no_id, 0.0) {
            DecodeAction::Events(evs) => assert_eq!(evs[0].key, "landcost/def456"),
            other => panic!("expected one land.cost: {other:?}"),
        }
        for bad in [
            "not json".to_string(),
            json!({"sha": "abc", "ts": "soon"}).to_string(),
            json!({"ts": 1}).to_string(),
            json!({"sha": "abc"}).to_string(),
        ] {
            assert!(matches!(land_cost(&bad, 0.0), DecodeAction::Events(ref e) if e.is_empty()), "{bad}");
        }
        // `cost` as a non-dict decodes to null, never the raw value.
        let bad_cost = json!({"sha": "abc", "ts": 1, "cost": "expensive"}).to_string();
        match land_cost(&bad_cost, 0.0) {
            DecodeAction::Events(evs) => assert!(evs[0].data["cost"].is_null()),
            other => panic!("expected one land.cost: {other:?}"),
        }
    }

    /// land flake job_47dd357cbd1a73d1d3c9437d: a rotation landing while a run is between `reads[0]`'s
    /// and `reads[1]`'s polls used to reset `reads[1]` to byte 0 and re-emit the whole rotated file.
    /// The donor mark must hand `reads[0]`'s pre-rotation cursor to `reads[1]` so only the unread tail emits.
    #[test]
    fn handoff_rotated_resumes_the_rotated_inode_at_the_donor_cursor() {
        use std::io::Write;
        use std::sync::atomic::{AtomicU32, Ordering};

        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "g5-tails-handoff-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("inject-ledger.jsonl");
        let rotated = dir.join("inject-ledger.jsonl.1");
        let read = |name: &str, path: PathBuf| Read {
            tail: FileTail::new(name, path),
            decode: Box::new(|line, _| {
                DecodeAction::Events(vec![RawEvent { etype: "e".into(), at: 0.0, key: line.to_string(), data: Value::Null }])
            }),
        };
        fn keys(slice: &crate::loops::PollSlice) -> Vec<&str> {
            slice.events.iter().map(|e| e.key.as_str()).collect()
        }

        // reads[0] fully drains `live` (inode A); reads[1] fully drains the old `.1` (inode B).
        std::fs::write(&live, "L0\nL1\nL2\nL3\n").unwrap();
        std::fs::write(&rotated, "O0\n").unwrap();
        let mut reads = vec![read("inject", live.clone()), read("inject.1", rotated.clone())];
        for r in &mut reads {
            r.tail.poll_bounded(0.0, u64::MAX, &mut r.decode);
        }
        assert_eq!(reads[0].tail.offset, 12);
        assert_eq!(reads[1].tail.offset, 3);

        // The production sequence: append to live, rename live -> .1 (replacing B), place a new live (inode C).
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&live).unwrap();
            f.write_all(b"L4\nL5\n").unwrap();
        }
        std::fs::rename(&live, &rotated).unwrap();
        std::fs::write(&live, "N0\n").unwrap();

        // Mid-run interleaving: reads[0]'s poll already moved onto inode C, so only the donor
        // mark still knows where inode A's unread tail begins.
        let donor = reads[0].tail.mark();
        let Read { tail, decode } = &mut reads[0];
        let slice = tail.poll_bounded(0.0, u64::MAX, decode);
        assert_ne!(tail.identity, donor.map(|d| d.identity));
        assert!(keys(&slice).contains(&"N0"), "reads[0] emits the new live file's row: {slice:?}");
        handoff_rotated(&mut reads, donor);
        assert_eq!(reads[1].tail.identity, donor.map(|d| d.identity));
        let Read { tail, decode } = &mut reads[1];
        let slice = tail.poll_bounded(0.0, u64::MAX, decode);
        assert_eq!(keys(&slice), ["L4", "L5"], "rotated .1 must resume at the donor offset, not re-emit L0-L3");

        // Without the donor the same poll resets reads[1] to byte 0 and re-emits the whole file —
        // the exact duplication the land gate caught.
        reads[1].tail.identity = Some((u64::MAX, u64::MAX));
        let Read { tail, decode } = &mut reads[1];
        let slice = tail.poll_bounded(0.0, u64::MAX, decode);
        let emitted: Vec<&str> = slice.events.iter().filter(|e| e.etype == "e").map(|e| e.key.as_str()).collect();
        assert_eq!(
            emitted,
            ["L0", "L1", "L2", "L3", "L4", "L5"],
            "an unhanded rotation re-reads .1 from byte 0"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn instant_does_not_panic_on_huge_or_non_finite_epochs() {
        for bad in [1e30_f64, 1e19_f64, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -1.0] {
            let _ = instant(bad);
        }
        assert_eq!(instant(f64::NAN), std::time::UNIX_EPOCH);
        assert_eq!(instant(-1.0), std::time::UNIX_EPOCH);
        assert!(instant(1_700_000_000.5) > std::time::UNIX_EPOCH);
    }
}
