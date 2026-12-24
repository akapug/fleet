
use crate::bodies::{epoch, Lands};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::loops::{DecodeAction, FileTail, RawEvent};
use fleetd_bones::seat_passes::SeatValueState;
use fleetd_bones::Bones;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const PRICES: &str = "timer:kernel:source:seat-value-prices";
pub const ATTRIBUTION: &str = "timer:kernel:tail:seat-value-attribution";
pub const MOOD: &str = "timer:kernel:tail:seat-value-mood";
pub const BACKFILL: &str = ".state/seat-value-attribution.jsonl";

type State = Arc<Mutex<SeatValueState>>;

/// A declared `price_month` as dollars, or None (unstated, negative, or prose with no plain number).
pub fn price(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|p| *p >= 0.0 && p.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            let t = t.strip_prefix('$').map_or(t, str::trim_start);
            let (whole, frac) = t.split_once('.').map_or((t, None), |(w, f)| (w, Some(f)));
            let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
            (digits(whole) && frac.is_none_or(digits)).then(|| t.parse::<f64>().ok()).flatten()
        }
        _ => None,
    }
}

pub fn declared(path: &Path) -> Value {
    let (doc, mut why) = match crate::wake::read::read_regular(path) {
        Ok(None) => (None, Some(format!("{} is absent", path.display()))),
        Err(e) => (None, Some(format!("{}: {e}", path.display()))),
        Ok(Some(bytes)) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Ok(doc) => (Some(doc), None),
            Err(_) => (None, Some(format!("{}: JSONDecodeError", path.display()))),
        },
    };
    let mut accounts = Map::new();
    match doc.as_ref().and_then(|d| d.get("accounts")).and_then(Value::as_object) {
        Some(map) => {
            for (key, value) in map.iter().filter(|(_, v)| v.is_object()) {
                accounts.insert(key.clone(), json!({"price_month": value.get("price_month").and_then(price),
                                                    "plan": value.get("plan"), "vendor": value.get("vendor")}));
            }
        }
        None if why.is_none() => why = Some("declared inventory has no accounts map".into()),
        None => {}
    }
    json!({"accounts": accounts, "why": why})
}

struct Prices {
    path: PathBuf,
    previous: Option<Value>,
    state: State,
}

impl Body for Prices {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let data = declared(&self.path);
        if self.previous.as_ref() == Some(&data) {
            return Outcome::Unchanged;
        }
        hold(&self.state).apply("seat.value_prices", epoch(ctx.now), &data);
        ctx.emit("seat.value_prices", "seat-value-prices", data.clone());
        self.previous = Some(data);
        Outcome::Changed
    }
}

/// A row's own instant: `at` when it is not null, else `ts` (ISO or a number), else now.
fn row_at(row: &Map<String, Value>, now: f64) -> f64 {
    let at = match row.get("at") {
        Some(v) if !v.is_null() => Some(v),
        _ => row.get("ts"),
    };
    match at {
        None => now,
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map_or(now, UtcTimestamp::as_unix_f64),
        Some(v) => v.as_f64().unwrap_or(now),
    }
}

pub fn decode(kind: &str, line: &str, now: f64) -> DecodeAction {
    let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { return DecodeAction::Events(Vec::new()) };
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Bool(true)) => true,
    };
    let (key, data) = if kind == "seat.value_attribution" {
        let Some(sha) = row.get("sha").and_then(Value::as_str) else { return DecodeAction::Events(Vec::new()) };
        if row.get("inferred") != Some(&Value::Bool(true)) || !truthy(row.get("evidence")) {
            return DecodeAction::Events(Vec::new());
        }
        (sha.to_owned(), Value::Object(row.clone()))
    } else {
        if !truthy(row.get("seat")) {
            return DecodeAction::Events(Vec::new());
        }
        let kept: Map<String, Value> = ["seat", "word", "rating", "lane", "at", "ts"].iter()
            .map(|k| ((*k).to_owned(), row.get(*k).cloned().unwrap_or(Value::Null))).collect();
        (row["seat"].as_str().map_or_else(|| row["seat"].to_string(), str::to_owned), Value::Object(kept))
    };
    DecodeAction::Events(vec![RawEvent { etype: kind.into(), at: row_at(&row, now), key, data }])
}

struct Tail {
    kind: &'static str,
    tail: FileTail,
    state: State,
}

impl Body for Tail {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let kind = self.kind;
        let got = self.tail.poll(epoch(ctx.now), |line, now| decode(kind, line, now));
        let moved = !got.is_empty();
        {
            let mut state = hold(&self.state);
            for e in &got {
                state.apply(&e.etype, e.at, &e.data);
            }
        }
        for e in got {
            let at = fleetd_infra::time::safe_system_time(e.at.max(0.0));
            ctx.emit_at(&e.etype, &e.key, e.data, at);
        }
        match (&self.tail.why, moved) {
            (Some(why), _) => Outcome::Failed(format!("{}: {why}", self.tail.name)),
            (None, false) => Outcome::Unchanged,
            (None, true) => Outcome::Changed,
        }
    }
}

/// Folds what the landing's logs say into `state`. One tip that landed twice is one land: the fold keys its contribution by
/// it. While they do not read, the projection names a `lands` gap, so its zero reads UNKNOWN, never a measured zero.
pub fn fold_lands(lands: Option<&Lands>, state: &mut SeatValueState) {
    let (landed, why) = lands.map_or_else(|| (Vec::new(), Some("no reader of the landing's logs is bound here".into())), |read| read());
    for l in landed {
        let seat = Some(&l.seat).filter(|s| *s != "unknown" && fleetd_infra::seat_name::valid_name(s));
        state.apply("land.cost", l.at_ms as f64 / 1000.0, &json!({"sha": l.tip, "by": seat}));
    }
    match why {
        None => state.gaps.remove("lands"),
        Some(why) => state.gaps.insert("lands".into(), format!("{why}; lands are UNKNOWN, not zero")),
    };
}

/// `fleet q seat-value [--seat S]`: the landing's logs are read when asked, so the answer holds every land they list.
struct SeatValue {
    state: State,
    lands: Option<Lands>,
}

impl Body for SeatValue {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let now = crate::bodies::now_epoch();
        let mut state = hold(&self.state);
        fold_lands(self.lands.as_ref(), &mut state);
        let seat = args.iter().position(|a| a == "--seat").and_then(|i| args.get(i + 1)).map(String::as_str);
        Some(state.query(seat, now))
    }
}

pub fn mount(bones: &Bones, global: &Path, lands: Option<Lands>) -> Result<(), String> {
    let state: State = Arc::new(Mutex::new(SeatValueState::default()));
    bones.project("seat-value", 2, Mount { inputs: Vec::new(), due_in: None, at_start: false,
                                           doc: "lands, native task closes, keeper charges, walls, mood and declared prices [--seat S]".into(),
                                           body: Box::new(SeatValue { state: Arc::clone(&state), lands }) })?;
    let path = global.join("accounts.json");
    bones.mount(PRICES, Mount { inputs: vec![Input::File(path.clone())], due_in: None, at_start: true,
                                doc: "the declared inventory's monthly prices, as seat.value_prices".into(),
                                body: Box::new(Prices { path, previous: None, state: Arc::clone(&state) }) })?;
    let tails = [(ATTRIBUTION, "seat-value-attribution", "seat.value_attribution", global.join(BACKFILL)),
                 (MOOD, "seat-value-mood", "seat.value_mood", global.join(".state").join("seat-mood.jsonl"))];
    for (id, name, kind, path) in tails {
        bones.mount(id, Mount { inputs: vec![Input::File(path.clone())], due_in: None, at_start: true,
                                doc: format!("{} rows, as {kind}", path.display()),
                                body: Box::new(Tail { kind, tail: FileTail::new(name, path), state: Arc::clone(&state) }) })?;
    }
    Ok(())
}
