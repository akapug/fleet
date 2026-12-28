//! The model `fleet loop` answers with: one seat's transcript read into its JSON and its text.
//!

use super::*;
use super::say::{Floor, FloorPart, Replay, Series};

fn facts() -> PyJson {
    PyJson::obj([
        ("fire_pct", PyJson::int(FIRE_PCT)),
        ("fire_pct_range", PyJson::Array(vec![PyJson::int(FIRE_PCT_RANGE.0), PyJson::int(FIRE_PCT_RANGE.1)])),
        (
            "price",
            PyJson::obj([
                ("cache_read", PyJson::Float(PRICE_CACHE_READ)),
                ("cache_write", PyJson::Float(PRICE_CACHE_WRITE)),
                ("output", PyJson::int(PRICE_OUTPUT)),
            ]),
        ),
        ("summary_tokens", PyJson::int(SUMMARY_TOKENS)),
        ("reground_reads", PyJson::int(REGROUND_READS)),
        ("slip_calls", PyJson::int(SLIP_CALLS)),
        ("chars_per_token", PyJson::Float(CHARS_PER_TOKEN)),
    ])
}

/// `budgets(setting)`: (setting, limit, what, unit), the settings first, then the fixed caps.
/// One injector budget row: (setting, limit, what, unit).
type Budget = (Option<&'static str>, i64, &'static str, &'static str);

fn budgets(mount: &LoopEstate) -> Result<Vec<Budget>, Why> {
    let mut out = Vec::new();
    for &(key, _default, what, unit, lo, hi) in BUDGETS {
        out.push((Some(key), int_setting(mount, key, lo, hi)?, what, unit));
    }
    out.extend(CAPS.iter().map(|&(limit, what, unit)| (None, limit, what, unit)));
    Ok(out)
}

/// What [`view`] read, kept for the text and the replay beside the JSON.
pub(super) struct Observed {
    pub series: Series,
    pub summary_tokens: i64,
    pub floor: Option<Floor>,
    pub floor_median: Option<i64>,
    pub window: Option<i64>,
}

pub(super) struct View {
    pub(super) py: PyJson,
    pub state: &'static str,
    seat: Option<String>,
    session: Option<String>,
    why: String,
    budgets: Vec<Budget>,
    pub observed: Option<Observed>,
}

/// `view(folds, path, ...)`: the Loop's model for one transcript.
#[allow(clippy::too_many_arguments)]
pub(super) fn view(
    lm: &Arc<LoopMount>,
    mount: &LoopEstate,
    path: Option<&Path>,
    fleet_home: &Path,
    seat: Option<&str>,
    session: Option<&str>,
    why: &str,
    wall_s: f64,
) -> Result<View, Why> {
    let budgets = budgets(mount)?;
    let budgets_json = PyJson::Array(
        budgets
            .iter()
            .map(|&(key, limit, what, unit)| {
                PyJson::obj([
                    ("setting", key.map_or(PyJson::Null, PyJson::str)),
                    ("limit", PyJson::int(limit)),
                    ("what", PyJson::str(what)),
                    ("unit", PyJson::str(unit)),
                ])
            })
            .collect(),
    );
    let mut out = PyJson::obj([
        ("state", PyJson::str("none")),
        ("seat", seat.map_or(PyJson::Null, PyJson::str)),
        ("session", session.map_or(PyJson::Null, PyJson::str)),
        ("transcript", path.map_or(PyJson::Null, |p| PyJson::str(&p.display().to_string()))),
        ("why", PyJson::str(why)),
        ("facts", facts()),
        ("budgets", budgets_json),
        ("S", PyJson::Array(Vec::new())),
        ("C", PyJson::Array(Vec::new())),
    ]);
    let mut v = View {
        py: PyJson::Null,
        state: "none",
        seat: seat.map(String::from),
        session: session.map(String::from),
        why: why.to_string(),
        budgets,
        observed: None,
    };
    let Some(path) = path else {
        if v.why.is_empty() {
            v.why = "no transcript".into();
        }
        out.set("why", PyJson::str(&v.why));
        v.py = out;
        return Ok(v);
    };
    /// Maximum transcript folds retained in memory at once.
    const LOOP_CACHE_MAX: usize = 6;
    let started = Instant::now();
    let cap = LOOP_CACHE_MAX;
    let home = super::fold::user_home();
    let slot = match lm.read_within(path, wall_s, cap, home) {
        Within::Ready(slot) => slot,
        Within::Folding(done, end) => {
            v.state = "folding";
            v.why = format!(
                "reading the transcript for the first time: {} of {} MB so far; it goes on behind this answer, ask again",
                done >> 20,
                end >> 20
            );
            out.set("state", PyJson::str("folding"));
            out.set("why", PyJson::str(&v.why));
            v.py = out;
            return Ok(v);
        }
        Within::Failed(e) => {
            v.why = format!("the transcript did not read: {}", e);
            out.set("why", PyJson::str(&v.why));
            v.py = out;
            return Ok(v);
        }
    };
    let held = relock(&slot.fold);
    let Some(f) = held.as_ref() else { return Err("the fold holds nothing".to_owned()) };
    let se = series(f);
    out.set("t0", se.t0.map_or(PyJson::Null, PyJson::int));
    out.set(
        "S",
        PyJson::Array(se.s.iter().map(|r| PyJson::Array(r.iter().map(|&x| PyJson::int(x)).collect())).collect()),
    );
    out.set(
        "C",
        PyJson::Array(
            se.c
                .iter()
                .map(|(t, pre, post, trig, k)| {
                    PyJson::Array(vec![PyJson::int(*t), PyJson::int(*pre), PyJson::int(*post), PyJson::str(trig), PyJson::int(*k as i64)])
                })
                .collect(),
        ),
    );
    let read_s = format!("{:.3}", started.elapsed().as_secs_f64()).parse::<f64>().unwrap_or(0.0);
    out.set("read_s", PyJson::Float(read_s));
    out.set("bytes", PyJson::int(f.offset as i64));
    out.set("cwd", f.cwd.as_deref().map_or(PyJson::Null, PyJson::str));
    if se.s.is_empty() {
        v.why = "this session has made no request yet".into();
        out.set("why", PyJson::str(&v.why));
        v.py = out;
        return Ok(v);
    }
    let exact = exact_index(fleet_home);
    let fl = floors(f);
    let (summary_tokens, summary) = summary_size(f, &exact);
    let mut facts = facts();
    facts.set("summary_tokens", PyJson::int(summary_tokens));
    facts.set("summary", summary);
    out.set("facts", facts);
    let flr = floor(f, &exact);
    let floor_median = median(&fl);
    let window = window_estimate(f);
    let ctx_now = se.s[se.s.len() - 1][1];
    let mut turns = Vec::new();
    for u in f.ups.iter().rev().take(12) {
        let tail = u.command.rsplit('/').next().unwrap_or(&u.command);
        turns.push(PyJson::obj([
            ("ts", ts_json(&u.ts)),
            ("bytes", PyJson::int(u.text.len() as i64)),
            ("text", PyJson::str(&u.text)),
            ("command", PyJson::str(&cp_prefix(tail, 120))),
        ]));
    }
    out.set("state", PyJson::str("observed"));
    out.set("floor", floor_json(flr.as_ref(), f, &exact));
    out.set("floors", PyJson::Array(fl[fl.len().saturating_sub(12)..].iter().map(|&x| PyJson::int(x)).collect()));
    out.set("floor_median", floor_median.map_or(PyJson::Null, PyJson::int));
    out.set("window_estimate", window.map_or(PyJson::Null, PyJson::int));
    out.set("ctx_now", PyJson::int(ctx_now));
    out.set("why", PyJson::str(""));
    out.set("turns", PyJson::Array(turns));
    v.state = "observed";
    v.why = String::new();
    v.py = out;
    v.observed = Some(Observed { series: se, summary_tokens, floor: flr, floor_median, window });
    Ok(v)
}

fn floor_json(fl: Option<&Floor>, f: &Fold, exact: &Exact) -> PyJson {
    let Some(fl) = fl else {
        return PyJson::obj([
            ("state", PyJson::str("none")),
            ("parts", PyJson::Array(Vec::new())),
            ("measured", PyJson::Null),
            ("why", PyJson::str("no request has been made since the last compaction")),
        ]);
    };
    let first = fl.first;
    let comp = fl.boundary.map(|b| &f.comp[b]);
    PyJson::obj([
        ("state", PyJson::str("observed")),
        (
            "measured",
            PyJson::obj([
                ("at", first.at.map_or(PyJson::Null, PyJson::Float)),
                ("ctx", PyJson::int(first.ctx)),
                ("cache_read", PyJson::int(first.cr)),
                ("cache_write", PyJson::int(first.cw)),
                ("input", PyJson::int(first.inp)),
            ]),
        ),
        (
            "parts",
            PyJson::Array(
                fl.parts
                    .iter()
                    .map(|p| {
                        PyJson::obj([
                            ("kind", PyJson::str(p.kind)),
                            ("name", PyJson::str(&p.name)),
                            ("chars", PyJson::int(p.chars)),
                            ("cjk", PyJson::int(p.cjk)),
                            ("estimate", PyJson::int(p.estimate)),
                            ("exact", p.exact.map_or(PyJson::Null, PyJson::int)),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("estimated_parts", PyJson::int(fl.estimated)),
        ("prefix", PyJson::int(first.cr)),
        ("remainder", PyJson::int(fl.remainder)),
        ("after", PyJson::str(if comp.is_some() { "compaction" } else { "session start" })),
        (
            "boundary",
            comp.map_or(PyJson::Null, |c| {
                PyJson::obj([
                    ("at", c.at.map_or(PyJson::Null, PyJson::Float)),
                    ("pre", PyJson::int(c.pre)),
                    ("post", PyJson::int(c.post)),
                    ("trigger", PyJson::str(&c.trig)),
                ])
            }),
        ),
        ("chars_per_token", PyJson::Float(CHARS_PER_TOKEN)),
        ("exact_source", exact.source.as_deref().map_or(PyJson::Null, PyJson::str)),
    ])
}

/// A transcript record's own value as the answer holds it.
fn ts_json(v: &JsonValue) -> PyJson {
    match v {
        JsonValue::Number(n) => n.as_f64().map_or(PyJson::Null, PyJson::Float),
        JsonValue::String(s) => PyJson::str(s),
        JsonValue::Bool(b) => PyJson::Bool(*b),
        JsonValue::Null => PyJson::Null,
        _ => PyJson::Null,
    }
}

/// `summary_lines(v, rep)`: the model as `fleet loop` prints it.
pub(super) fn summary_lines(v: &View, rep: Option<&Replay>) -> Vec<String> {
    let named = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
    let Some(o) = v.observed.as_ref() else {
        let who = named(&v.seat).or(named(&v.session)).unwrap_or_else(|| "loop".into());
        return vec![format!("{who}: {}", v.why)];
    };
    let s = &o.series.s;
    let span = (s[s.len() - 1][0] - s[0][0]) as f64 / 86400.0;
    let mut lines = vec![format!(
        "{} session {}: {} requests, {} compactions over {:.1} days; context now {} tokens; median floor {}; window {}",
        named(&v.seat).unwrap_or_else(|| "-".into()),
        named(&v.session).unwrap_or_else(|| "-".into()),
        s.len(),
        o.series.c.len(),
        span,
        s[s.len() - 1][1],
        o.floor_median.map_or("UNKNOWN".into(), |m| m.to_string()),
        match o.window {
            Some(w) if w != 0 => format!("{w} (ESTIMATE from its compactions)"),
            _ => "UNKNOWN".into(),
        }
    )];
    if let Some(f) = o.floor.as_ref() {
        lines.push(format!(
            "floor: {} tokens MEASURED after {}; cached prefix {} MEASURED; everything else {} ESTIMATE",
            f.first.ctx,
            if f.boundary.is_some() { "compaction" } else { "session start" },
            f.first.cr,
            f.remainder
        ));
        let mut parts: Vec<&FloorPart> = f.parts.iter().collect();
        parts.sort_by_key(|p| -p.estimate);
        for p in parts {
            let exact = p.exact.map_or(String::new(), |e| format!(" (exact {e})"));
            lines.push(format!("  {:<9} {:>7}  {}{exact}", p.kind, p.estimate, p.name));
        }
    }
    if let Some(rep) = rep {
        let k = rep.k;
        let rows: [(String, String, f64, i64); 3] = [
            ("ran".into(), rep.actual.raw.to_string(), rep.actual.pr, rep.actual.n as i64),
            ("at 1M".into(), trunc(rep.at_1m.raw).to_string(), rep.at_1m.pr, rep.at_1m.n),
            (format!("at W={} F={} G={}", k[0], k[1], k[2]), trunc(rep.at_knobs.raw).to_string(), rep.at_knobs.pr, rep.at_knobs.n),
        ];
        for (label, raw, pr, n) in rows {
            lines.push(format!(
                "replay {label}: {raw} tokens re-sent, {pr:.0} priced units, {:.1} compactions/day",
                n as f64 / rep.span
            ));
        }
        lines.push(format!(
            "best window under {} compactions/day: {}",
            k[3],
            rep.best.as_ref().map_or("none under 1M".into(), |(w, _)| w.to_string())
        ));
        let (d, c) = (&rep.distill, &rep.at_knobs);
        if let (Some(dp), Some(cp)) = (d.per_output.filter(|x| *x != 0.0), c.per_output.filter(|x| *x != 0.0)) {
            lines.push(format!(
                "replay distill at the same trigger, pack D={}% of each window's growth: {dp:.0} input tokens per output \
                 token against {cp:.0} compacting ({:+.1}%), {} resets could not distill",
                k[4],
                100.0 * (dp / cp - 1.0),
                d.overflow
            ));
        }
    }
    for &(key, limit, what, unit) in &v.budgets {
        let set = key.map_or(String::new(), |k| format!(" (setting {k})"));
        lines.push(format!("budget {what}: {limit} {unit}{set}"));
    }
    lines
}