//! What the fold says, and the replay of the history at another knob: the model the answer carries.
//!

use super::*;

/// `series`: (t0, S, C); S rows `[t, ctx, cache_read, cache_write, input, output]`, C rows `[t, pre, post, trigger, k]`.
pub(super) struct Series {
    pub t0: Option<i64>,
    pub s: Vec<[i64; 6]>,
    pub c: Vec<(i64, i64, i64, String, usize)>,
}

pub(super) fn trunc(x: f64) -> i64 {
    x.trunc() as i64
}

pub(super) fn series(f: &Fold) -> Series {
    let keep: Vec<usize> = (0..f.reqs.len()).filter(|&i| f.reqs[i].ctx > 0 && f.reqs[i].at.is_some()).collect();
    let Some(&first) = keep.first() else { return Series { t0: None, s: Vec::new(), c: Vec::new() } };
    let t0 = trunc(f.reqs[first].at.unwrap_or_default());
    let mut s = Vec::with_capacity(keep.len());
    for &i in &keep {
        let r = f.reqs[i];
        s.push([trunc(r.at.unwrap_or_default()) - t0, r.ctx, r.cr, r.cw, r.inp, r.out]);
    }
    let mut c = Vec::new();
    for comp in &f.comp {
        if let Some(at) = comp.at {
            c.push((trunc(at) - t0, comp.pre, comp.post, comp.trig.clone(), keep.partition_point(|&i| i < comp.k)));
        }
    }
    Series { t0: Some(t0), s, c }
}

/// A part as `floor` reports it, for the JSON and the text.
pub(super) struct FloorPart {
    pub kind: &'static str,
    pub name: String,
    pub chars: i64,
    pub cjk: i64,
    pub estimate: i64,
    pub exact: Option<i64>,
}

pub(super) struct Floor {
    pub first: First,
    pub parts: Vec<FloorPart>,
    pub estimated: i64,
    pub remainder: i64,
    pub boundary: Option<usize>,
}

pub(super) fn floor(f: &Fold, exact: &Exact) -> Option<Floor> {
    let first = f.after.first?;
    let (mut parts, mut est_sum) = (Vec::new(), 0i64);
    for p in &f.after.parts {
        let est = round_int(p.chars as f64 / CHARS_PER_TOKEN);
        est_sum += est;
        let exact = part_key(p).and_then(|k| {
            let counted = exact.counted.get(&k)?;
            (int_of(Some(counted)) == p.chars).then(|| exact.counts.get(&k).copied()).flatten()
        });
        parts.push(FloorPart { kind: p.kind, name: p.name.clone(), chars: p.chars, cjk: p.cjk, estimate: est, exact });
    }
    let remainder = 0i64.max(first.ctx - first.cr - est_sum);
    Some(Floor { first, parts, estimated: est_sum, remainder, boundary: f.after.boundary })
}

/// `floors`: the measured floor after every compaction.
pub(super) fn floors(f: &Fold) -> Vec<i64> {
    let mut out = Vec::new();
    for (i, comp) in f.comp.iter().enumerate() {
        if comp.at.is_none() {
            continue;
        }
        let end = f.comp.get(i + 1).map_or(f.reqs.len(), |c| c.k);
        if let Some(r) = f.reqs.get(comp.k..end.max(comp.k)).and_then(|rs| rs.iter().find(|r| r.at.is_some() && r.ctx > 0)) {
            out.push(r.ctx);
        }
    }
    out
}

/// `summary_size`: (tokens, the dict).
pub(super) fn summary_size(f: &Fold, exact: &Exact) -> (i64, PyJson) {
    if f.summaries.is_empty() {
        return (
            SUMMARY_TOKENS,
            PyJson::obj([
                ("tokens", PyJson::int(SUMMARY_TOKENS)),
                ("how", PyJson::str("fallback")),
                ("n", PyJson::int(0)),
                ("source", PyJson::str("the floor census's measured summary (no compaction summary in this transcript yet)")),
            ]),
        );
    }
    let med = median(&f.summaries).unwrap_or_default();
    let tokens = round_int(med as f64 / CHARS_PER_TOKEN);
    let mut out = PyJson::obj([
        ("tokens", PyJson::int(tokens)),
        ("how", PyJson::str("estimate")),
        ("n", PyJson::int(f.summaries.len() as i64)),
        ("chars_median", PyJson::int(med)),
        (
            "source",
            PyJson::str(&format!(
                "median of this seat's {} compaction summaries at {} characters per token",
                f.summaries.len(),
                pyjson::float_repr(CHARS_PER_TOKEN)
            )),
        ),
    ]);
    if let Some(&tokens) = exact.counts.get("compact_summary").filter(|t| **t != 0) {
        let counted = exact.counted.get("compact_summary");
        if f.summaries.iter().any(|&c| int_of(counted) == c) {
            out.set(
                "exact_one",
                PyJson::obj([("tokens", PyJson::int(tokens)), ("chars", match counted { Some(v) => PyJson::from(v), None => PyJson::Null })]),
            );
        }
    }
    (tokens, out)
}

/// `window_estimate`: the seat's automatic compactions' median size over FIRE_PCT, to the nearest 10k.
pub(super) fn window_estimate(f: &Fold) -> Option<i64> {
    let pre: Vec<i64> = f.comp.iter().filter(|c| c.trig == "auto" && c.pre > 0).map(|c| c.pre).collect();
    let med = median(&pre)?;
    let scaled = med.checked_mul(100)?;
    Some(round_int(scaled as f64 / FIRE_PCT as f64 / 10000.0) * 10000)
}

/// `prep(view)`.
pub(super) struct Prep<'a> {
    s: &'a [[i64; 6]],
    n: usize,
    delta: Vec<f64>,
    span: f64,
    summary: i64,
    output: i64,
}

pub(super) fn prep<'a>(s: &'a [[i64; 6]], c: &[(i64, i64, i64, String, usize)], summary: i64) -> Prep<'a> {
    let n = s.len();
    let (mut delta, mut ci) = (vec![0.0f64; n], 0usize);
    for i in 1..n {
        while ci < c.len() && c[ci].4 < i {
            ci += 1;
        }
        delta[i] = if ci < c.len() && c[ci].4 == i { 0.0 } else { (s[i][1] - s[i - 1][1]) as f64 };
    }
    let span = if n > 0 { py_max((s[n - 1][0] - s[0][0]) as f64 / 86400.0, 1.0 / 1440.0) } else { 1.0 };
    Prep { s, n, delta, span, summary, output: s.iter().map(|x| x[5]).sum() }
}

fn w_min(r: i64, f: i64) -> i64 {
    (((f * 100) as f64 / r as f64 / 10000.0).trunc() as i64 + 1) * 10000
}

/// `simulate`'s answer.
pub(super) struct Sim {
    pub raw: f64,
    pub pr: f64,
    pub n: i64,
    pub fire: f64,
    pub w: i64,
    pub clamped: bool,
    pub share: Option<f64>,
    pub mean: f64,
    pub per_output: Option<f64>,
    pub overflow: i64,
    pub pack_median: Option<i64>,
}

/// `simulate(p, w, r, f, g, distill=ratio)`: the history replayed at window `w`.
pub(super) fn simulate(p: &Prep, w: i64, r: i64, f: i64, g: i64, distill: Option<f64>) -> Sim {
    let asked = w;
    let w = w.max(w_min(r, f));
    let fire = (w * r) as f64 / 100.0;
    let summ = p.summary;
    let (mut ctx, mut raw, mut pr, mut n, mut share) = (f as f64, 0.0f64, 0.0f64, 0i64, 0.0f64);
    let (mut base, mut overflow, mut packs) = (f as f64, 0i64, Vec::new());
    for &d in &p.delta {
        ctx = py_max(ctx + d, f as f64 * 0.6);
        let mut write = py_max(d, 0.0);
        if ctx >= fire {
            n += 1;
            let mut next = None;
            let mut carry = 0.0;
            if let Some(ratio) = distill {
                carry = ratio * py_max(ctx - base, 0.0);
                let nxt = py_max((f - summ) as f64, 0.0) + carry;
                if nxt >= fire {
                    overflow += 1;
                } else {
                    next = Some(nxt);
                }
            }
            match next {
                None => {
                    raw += ctx + summ as f64;
                    pr += ctx * PRICE_CACHE_READ + (summ * PRICE_OUTPUT) as f64;
                    ctx = f as f64;
                }
                Some(nxt) => {
                    packs.push(carry);
                    ctx = nxt;
                }
            }
            base = ctx;
            write = ctx;
            raw += g as f64 * ctx;
            pr += g as f64 * ctx * PRICE_CACHE_READ;
        }
        raw += ctx;
        pr += (ctx - write) * PRICE_CACHE_READ + write * PRICE_CACHE_WRITE;
        share += summ as f64 / ctx;
    }
    let packs: Vec<i64> = packs.iter().map(|x| x.trunc() as i64).collect();
    let nn = p.n as f64;
    Sim {
        raw,
        pr,
        n,
        fire,
        w,
        clamped: w != asked,
        share: if p.n > 0 { Some(share / nn) } else { None },
        mean: raw / nn,
        per_output: if p.output != 0 { Some(raw / p.output as f64) } else { None },
        overflow,
        pack_median: median(&packs),
    }
}

/// `actual(p)`: what ran.
pub(super) struct Actual {
    pub raw: i64,
    pub pr: f64,
    pub n: usize,
}

fn actual(p: &Prep, comps: usize) -> Actual {
    Actual {
        raw: p.s.iter().map(|s| s[1]).sum(),
        pr: py_fsum(p.s.iter().map(|s| s[2] as f64 * PRICE_CACHE_READ + s[3] as f64 * PRICE_CACHE_WRITE + s[4] as f64)),
        n: comps,
    }
}

/// `knobs(view, asked)`: each asked value clamped to its range and step, else the seat's own window and median floor.
pub(super) fn knobs(window: Option<i64>, floor_median: Option<i64>, asked: &HashMap<String, String>) -> [i64; 5] {
    let mut out = DEFAULTS;
    if let Some(w) = window.filter(|w| *w != 0) {
        out[0] = w;
    }
    if let Some(fm) = floor_median.filter(|f| *f != 0) {
        out[1] = round_int(fm as f64 / 1000.0) * 1000;
    }
    for (at, &(key, lo, hi, step)) in KNOBS.iter().enumerate() {
        let value = asked.get(key).and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(out[at] as f64);
        let r = (value / step as f64).round_ties_even();
        out[at] = if !r.is_finite() || r >= 1e15 {
            hi
        } else if r <= -1e15 {
            lo
        } else {
            (r as i64).saturating_mul(step).clamp(lo, hi)
        };
    }
    out
}

pub(super) struct Replay {
    pub k: [i64; 5],
    pub span: f64,
    pub actual: Actual,
    pub at_1m: Sim,
    pub at_knobs: Sim,
    pub best: Option<(i64, Sim)>,
    pub distill: Sim,
    pub output: i64,
    pub n: usize,
}

pub(super) fn replay(se: &Series, summary: i64, window: Option<i64>, floor_median: Option<i64>, asked: &HashMap<String, String>) -> Replay {
    let k = knobs(window, floor_median, asked);
    let p = prep(&se.s, &se.c, summary);
    let cur = simulate(&p, k[0], FIRE_PCT, k[1], k[2], None);
    let mut best: Option<(i64, Sim)> = None;
    for w in (160000..=1000000).step_by(10000) {
        let s = simulate(&p, w, FIRE_PCT, k[1], k[2], None);
        if !s.clamped && s.n as f64 / p.span <= k[3] as f64 && best.as_ref().is_none_or(|(_, b)| s.pr < b.pr) {
            best = Some((w, s));
        }
    }
    Replay {
        k,
        span: p.span,
        actual: actual(&p, se.c.len()),
        at_1m: simulate(&p, 1000000, 76, k[1], k[2], None),
        at_knobs: cur,
        best,
        distill: simulate(&p, k[0], FIRE_PCT, k[1], k[2], Some(k[4] as f64 / 100.0)),
        output: p.output,
        n: p.n,
    }
}

fn sim_json(s: &Sim) -> PyJson {
    PyJson::obj([
        ("out", PyJson::Null),
        ("raw", PyJson::Float(s.raw)),
        ("pr", PyJson::Float(s.pr)),
        ("n", PyJson::int(s.n)),
        ("fire", PyJson::Float(s.fire)),
        ("W", PyJson::int(s.w)),
        ("clamped", PyJson::Bool(s.clamped)),
        ("share", s.share.map_or(PyJson::int(0), PyJson::Float)),
        ("mean", PyJson::Float(s.mean)),
        ("per_output", s.per_output.map_or(PyJson::Null, PyJson::Float)),
        ("overflow", PyJson::int(s.overflow)),
        ("pack_median", s.pack_median.map_or(PyJson::Null, PyJson::int)),
    ])
}

pub(super) fn replay_json(r: &Replay) -> PyJson {
    let a = &r.actual;
    let nn = r.n as f64;
    PyJson::obj([
        // One object over the zipped pairs, as the port before the folder held it (Py::Dict): a reader of
        // `replay.knobs.W` gets the value, not nothing from a list of one-key objects.
        (
            "knobs",
            PyJson::Object(KNOBS.iter().zip(r.k).map(|((key, ..), v)| ((*key).to_string(), PyJson::int(v))).collect()),
        ),
        ("span_days", PyJson::Float(r.span)),
        (
            "actual",
            PyJson::obj([
                ("raw", PyJson::int(a.raw)),
                ("pr", PyJson::Float(a.pr)),
                ("n", PyJson::int(a.n as i64)),
                ("mean", PyJson::Float(a.raw as f64 / nn)),
                ("fire", PyJson::Null),
                ("share", PyJson::Null),
                ("per_output", if r.output != 0 { PyJson::Float(a.raw as f64 / r.output as f64) } else { PyJson::Null }),
            ]),
        ),
        ("at_1m", sim_json(&r.at_1m)),
        ("at_knobs", sim_json(&r.at_knobs)),
        ("best", r.best.as_ref().map_or(PyJson::Null, |(w, s)| PyJson::obj([("W", PyJson::int(*w)), ("sim", sim_json(s))]))),
        ("distill", sim_json(&r.distill)),
    ])
}