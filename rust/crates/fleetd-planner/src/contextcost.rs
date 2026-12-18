//! ONE LINE PER FAMILY over a window (`--hours H`, default contextcost.window_h, capped at contextcost.retain_h): requests,
//! mean context, the share of input served from cache, the uncached share, the compactions (how many, how many routed to
//! another model, their mean input and own cache hit, the share of the family's uncached input they and the re-prime after
//! them took), the effort the client asked for, and the BREAK-EVEN ceiling X* = S + sqrt(2 g (R + O p + w S) / w): the
//! context size at which one compaction plus its re-prime costs less than re-reading the window (g the session's growth a
//! request, S the post-compaction base, R the re-prime's uncached input, O the summary's output, w the cached weight
//! contextcost.cached_weight, p the output weight contextcost.output_weight). w = 0 (Morph) has no break-even. The harness
//! word is X* + WINDOW_OVERHEAD (Claude Code's summary reserve and buffer).
//!
//! A COMPACTION, per (family, session id) in request-clock order: a request of at least contextcost.compaction_min_input
//! input that writes at least contextcost.compaction_min_output, whose session's next request on the session's own model
//! within SESSION_GAP_S reads under DROP_SHARE of its input (the re-prime), and whose next request on the thread after that
//! stays under DROP_SHARE of it too, or the session ends. A request on another model as large as the context is a ROUTED
//! candidate, counted at its re-prime with no confirmation. A row with no session id counts in the totals only.
//!
//! INCREMENTAL: one cursor (device, inode, offset) held by the planner; the first read bisects to the row where
//! contextcost.retain_h begins (the base tail's seek), every later read takes only whole appended lines; a replaced or
//! shrunk ledger reseeks; a read inside contextcost.refresh_s of the last touches no file.

use crate::settings::Settings;
use crate::tokencost::{self, Contracts};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::open_no_follow;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use fleetd_infra::json::truthy_opt as truthy;

pub const HOUR: f64 = 3600.0;
/// A session's next request this long after its last is not compared with it (a compaction's re-prime comes in seconds).
pub const SESSION_GAP_S: f64 = 900.0;
/// The next request reads under this share of a compaction candidate's input: the context was replaced.
pub const DROP_SHARE: f64 = 0.5;
pub const WINDOW_OVERHEAD: f64 = 20_000.0 + 13_000.0;
const SEEK_GRAIN: u64 = 65_536;
const SEEK_PROBE: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sums {
    pub req: u64, pub inp: f64, pub unc: f64, pub cr: f64, pub out: f64,
    pub cmp: u64, pub cmp_routed: u64, pub cmp_in: f64, pub cmp_unc: f64, pub cmp_cr: f64, pub cmp_out: f64,
    pub reprime: u64, pub reprime_unc: f64, pub base_in: f64, pub grow_n: u64, pub grow_sum: f64,
    pub fail_n: u64, pub fail_in: f64, pub unread: u64, pub unread_tokens: u64,
}

impl Sums {
    fn add(&mut self, o: &Sums) {
        self.req = self.req.saturating_add(o.req); self.inp += o.inp; self.unc += o.unc; self.cr += o.cr; self.out += o.out;
        self.cmp = self.cmp.saturating_add(o.cmp); self.cmp_routed = self.cmp_routed.saturating_add(o.cmp_routed); self.cmp_in += o.cmp_in; self.cmp_unc += o.cmp_unc;
        self.cmp_cr += o.cmp_cr; self.cmp_out += o.cmp_out; self.reprime = self.reprime.saturating_add(o.reprime); self.reprime_unc += o.reprime_unc;
        self.base_in += o.base_in; self.grow_n = self.grow_n.saturating_add(o.grow_n); self.grow_sum += o.grow_sum;
        self.fail_n = self.fail_n.saturating_add(o.fail_n); self.fail_in += o.fail_in; self.unread = self.unread.saturating_add(o.unread); self.unread_tokens = self.unread_tokens.saturating_add(o.unread_tokens);
    }
}

/// One request as the session walk reads it.
#[derive(Clone, Debug)]
struct Req { at: f64, model: String, inp: f64, unc: f64, cr: f64, out: f64 }

/// One request row: the request, its family, effort word, session id and failed flag.
struct Row { req: Req, family: String, effort: String, sid: Option<String>, failed: bool }

struct Session { at: f64, family: String, main: String, hwm: f64, pending: Option<Req>, tent: Option<(Req, Req)> }

/// Per hour, each family's sums in the order the fold first met it.
type Buckets = BTreeMap<i64, Vec<(String, Sums)>>;
/// Per hour, each family's effort words and their counts.
type Efforts = BTreeMap<i64, BTreeMap<String, BTreeMap<String, u64>>>;
/// A window: each family's sums (first-met order) and its effort counts.
pub type Window = (Vec<(String, Sums)>, BTreeMap<String, BTreeMap<String, u64>>);

fn hour_of(at: f64) -> i64 {
    ((at / HOUR).floor() as i64).saturating_mul(HOUR as i64)
}

fn bucket<'a>(buckets: &'a mut Buckets, at: f64, family: &str) -> &'a mut Sums {
    let fams = buckets.entry(hour_of(at)).or_default();
    let i = match fams.iter().position(|(f, _)| f == family) {
        Some(i) => i,
        None => {
            fams.push((family.to_owned(), Sums::default()));
            fams.len() - 1
        }
    };
    &mut fams[i].1
}

fn commit(buckets: &mut Buckets, s: &mut Session, pending: &Req, reprime: &Req) {
    let b = bucket(buckets, reprime.at, &s.family);
    b.cmp += 1;
    b.cmp_routed += u64::from(pending.model != s.main);
    b.cmp_in += pending.inp;
    b.cmp_unc += pending.unc;
    b.cmp_cr += pending.cr;
    b.cmp_out += pending.out;
    b.reprime += 1;
    b.reprime_unc += reprime.unc;
    b.base_in += reprime.inp;
    s.hwm = reprime.inp;
}

/// A session that ends on a drop nothing contradicted: the drop was its compaction.
fn settle(buckets: &mut Buckets, s: &mut Session) {
    if let Some((pending, reprime)) = s.tent.take() {
        commit(buckets, s, &pending, &reprime);
    }
}

fn number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

/// A word a row names, Python's `str(v or dflt)`.
fn word(v: Option<&Value>, dflt: &str) -> String {
    match v {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(other) if truthy(Some(other)) => other.to_string(),
        _ => dflt.to_owned(),
    }
}

pub struct Fold {
    path: PathBuf,
    retain_s: f64,
    min_input: f64,
    min_output: f64,
    contracts: Option<Contracts>,
    /// (optional UTC day segment, st_dev, st_ino, offset of the first byte not yet read).
    cursor: Option<(Option<i64>, u64, u64, u64)>,
    buckets: Buckets,
    effort: Efforts,
    sessions: HashMap<(String, String), Session>,
    bytes_read: u64,
}

impl Fold {
    pub fn new(path: &Path, retain_s: f64, min_input: f64, min_output: f64, contracts: Option<Contracts>) -> Fold {
        Fold {
            path: path.to_path_buf(),
            retain_s,
            min_input,
            min_output,
            contracts,
            cursor: None,
            buckets: Buckets::new(),
            effort: Efforts::new(),
            sessions: HashMap::new(),
            bytes_read: 0,
        }
    }

    /// The byte the next read starts at (0 before a read found the ledger).
    pub fn cursor(&self) -> u64 {
        self.cursor.map_or(0, |c| c.3)
    }

    /// The bytes folded since this fold started.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    fn read_file_lines(&mut self, mut file: std::fs::File, size: u64, offset: u64, batch: &mut Vec<Row>) -> std::io::Result<u64> {
        file.seek(SeekFrom::Start(offset))?;
        let (mut reader, mut raw, mut got) = (BufReader::new(file), Vec::new(), 0u64);
        while offset + got < size {
            raw.clear();
            if reader.read_until(b'\n', &mut raw)? == 0 || !raw.ends_with(b"\n") {
                break; // a line still being written: the next read takes it whole
            }
            got += raw.len() as u64;
            if !raw.windows(9).any(|w| w == b"\"request\"") {
                continue;
            }
            if let Ok(ev) = fleetd_infra::json::decode::<Value>(&raw) {
                if let Some(row) = self.extract(&ev) {
                    batch.push(row);
                }
            }
        }
        Ok(got)
    }

    /// Fold the whole lines appended since the last read across legacy and daily segments, in request-clock order;
    /// -> bytes read. A missing ledger reads nothing; a ledger that will not open is the caller's error.
    pub fn read(&mut self, now: f64) -> std::io::Result<u64> {
        let segs = fleetd_infra::ledger_resume::segments(&self.path)?;
        if segs.is_empty() {
            return Ok(0);
        }
        let mut total_got = 0u64;
        let mut batch = Vec::new();
        let mut resumed = false;

        if let Some((c_day, c_dev, c_ino, c_off)) = self.cursor {
            if let Some(idx) = segs.iter().position(|s| s.day == c_day) {
                let file = open_no_follow(&segs[idx].path, OpenOptions::new().read(true), true)?;
                let meta = file.metadata()?;
                let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
                if (dev, ino) == (c_dev, c_ino) && size >= c_off {
                    let got = self.read_file_lines(file, size, c_off, &mut batch)?;
                    total_got += got;
                    self.cursor = Some((segs[idx].day, dev, ino, c_off + got));
                    for seg in &segs[idx + 1..] {
                        let next_file = open_no_follow(&seg.path, OpenOptions::new().read(true), true)?;
                        let next_meta = next_file.metadata()?;
                        let (ndev, nino, nsize) = (next_meta.dev(), next_meta.ino(), next_meta.len());
                        let ngot = self.read_file_lines(next_file, nsize, 0, &mut batch)?;
                        total_got += ngot;
                        self.cursor = Some((seg.day, ndev, nino, ngot));
                    }
                    resumed = true;
                }
            }
        }

        if !resumed {
            self.buckets.clear();
            self.effort.clear();
            self.sessions.clear();
            let floor = now - self.retain_s;
            let floor_day = fleetd_infra::ledger_resume::utc_day(floor);
            let mut candidates: Vec<_> = segs.iter().filter(|s| s.day.is_none_or(|d| d >= floor_day)).collect();
            if candidates.is_empty() {
                if let Some(last) = segs.last() {
                    candidates.push(last);
                }
            }
            for (i, seg) in candidates.iter().enumerate() {
                let mut file = open_no_follow(&seg.path, OpenOptions::new().read(true), true)?;
                let meta = file.metadata()?;
                let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
                let start = if i == 0 || seg.day.is_none() || seg.day == Some(floor_day) {
                    fleetd_infra::tail::seek_since(&mut file, size, floor, SEEK_GRAIN, SEEK_PROBE, ts_of).unwrap_or(0)
                } else {
                    0
                };
                let got = self.read_file_lines(file, size, start, &mut batch)?;
                total_got += got;
                self.cursor = Some((seg.day, dev, ino, start + got));
            }
        }

        // A pop writes a session's concurrent requests out of their own order: each read folds its batch in clock order.
        batch.sort_by(|a, b| a.req.at.total_cmp(&b.req.at));
        for row in batch {
            self.add(row);
        }
        self.bytes_read += total_got;
        self.prune(now);
        Ok(total_got)
    }

    fn prune(&mut self, now: f64) {
        let floor = now - self.retain_s;
        self.buckets.retain(|h, _| *h as f64 + HOUR > floor);
        self.effort.retain(|h, _| *h as f64 + HOUR > floor);
        let idle: Vec<_> = self.sessions.iter().filter(|(_, s)| s.at < now - SESSION_GAP_S).map(|(k, _)| k.clone()).collect();
        for key in idle {
            if let Some(mut s) = self.sessions.remove(&key) {
                settle(&mut self.buckets, &mut s);
            }
        }
    }

    fn unread(&mut self, at: f64, family: &str, tokens: u64, failed: bool) {
        let b = bucket(&mut self.buckets, at, family);
        b.unread = b.unread.saturating_add(1u64);
        b.unread_tokens = b.unread_tokens.saturating_add(tokens);
        if failed { b.fail_n = b.fail_n.saturating_add(1u64); }
    }

    /// One request row, or None.
    fn extract(&mut self, ev: &Value) -> Option<Row> {
        if ev.get("kind").and_then(Value::as_str) != Some("request") { return None; }
        match ev.get("v") {
            Some(Value::Number(n)) if n.as_f64() == Some(tokencost::V as f64) => {}
            Some(Value::Bool(true)) if tokencost::V == 1 => {}
            _ => return None,
        }
        let at = number(ev.get("at")).or_else(|| number(ev.get("ts"))).filter(|at| *at > 0.0)?;
        let family = word(ev.get("family"), "?");
        let failed = truthy(ev.get("failed"));
        let tb = ev.get("token_breakdown").and_then(Value::as_object);
        if tb.and_then(|m| m.get("quality")).and_then(Value::as_str) != Some(tokencost::QUALITY_COMPLETE) {
            let unclass = tb.and_then(|m| number(m.get("unclassified_tokens"))).unwrap_or(0.0).max(0.0) as u64;
            self.unread(at, &family, unclass, failed);
            return None;
        }
        let contract = self.contracts.as_mut().and_then(|of| of(ev));
        let (unc, cr, inp) = tokencost::restate_row(ev, contract.as_deref());
        let out = tb.and_then(|m| m.get("output")).and_then(|o| o.get("total_tokens"));
        let sid = ev.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        Some(Row {
            req: Req { at, model: word(ev.get("model"), "?"), inp, unc, cr, out: number(out).unwrap_or(0.0) },
            family, effort: word(ev.get("reasoning_effort"), "-"), sid, failed,
        })
    }

    fn candidate(&self, r: &Req) -> Option<Req> {
        (r.inp >= self.min_input && r.out >= self.min_output).then(|| r.clone())
    }

    fn add(&mut self, row: Row) {
        let Row { req: r, family, effort, sid, failed } = row;
        let b = bucket(&mut self.buckets, r.at, &family);
        b.req += 1; b.inp += r.inp; b.unc += r.unc; b.cr += r.cr; b.out += r.out;
        if failed {
            b.fail_n += 1;
            b.fail_in += r.inp;
            return;
        }
        *self.effort.entry(hour_of(r.at)).or_default().entry(family.clone()).or_default().entry(effort).or_default() += 1;
        let Some(sid) = sid else { return };
        let key = (family.clone(), sid);
        let mut s = match self.sessions.remove(&key) {
            Some(s) if r.at - s.at <= SESSION_GAP_S => s,
            old => {
                if let Some(mut old) = old {
                    settle(&mut self.buckets, &mut old);
                }
                let pending = self.candidate(&r);
                self.sessions.insert(key, Session { at: r.at, family, main: r.model.clone(), hwm: r.inp, pending, tent: None });
                return;
            }
        };
        self.step(&mut s, r);
        self.sessions.insert(key, s);
    }

    fn step(&mut self, s: &mut Session, r: Req) {
        s.at = r.at;
        if r.model != s.main {
            // Another model inside the session: a routed compaction if the session's model next reads a replaced context,
            // else a subagent tier. Neither is the session's own growth.
            if self.candidate(&r).is_some() && r.inp >= DROP_SHARE * s.hwm {
                s.pending = Some(r);
            }
            return;
        }
        if let Some((pending, reprime)) = s.tent.take() {
            if r.inp < DROP_SHARE * reprime.inp {
                s.tent = Some((pending, reprime));
                return; // a smaller subagent request on the same model: it neither confirms nor refutes
            }
            if r.inp < DROP_SHARE * pending.inp {
                commit(&mut self.buckets, s, &pending, &reprime);
            }
            // else the main thread came back near the candidate's size: the drop was a subagent sharing the session id
        }
        if let Some(p) = s.pending.clone() {
            if 0.0 < r.inp && r.inp < DROP_SHARE * p.inp && r.at - p.at <= SESSION_GAP_S {
                s.pending = None;
                if p.model != s.main {
                    // Routed: the model switch is the signal, so it counts now.
                    commit(&mut self.buckets, s, &p, &r);
                } else {
                    s.tent = Some((p, r));
                }
                return;
            }
        }
        if r.inp >= DROP_SHARE * s.hwm {
            // A request on the session's own thread: the context's climb since the last one is its growth.
            let b = bucket(&mut self.buckets, r.at, &s.family);
            b.grow_n += 1;
            b.grow_sum += (r.inp - s.hwm).max(0.0);
            s.hwm = s.hwm.max(r.inp);
            if s.pending.as_ref().is_none_or(|p| p.model == s.main) {
                // A routed candidate waits for its re-prime: a builder subagent's large request between them is no answer.
                s.pending = self.candidate(&r);
            }
        }
    }

    /// Each family's sums and effort counts over the hour buckets overlapping (t0, t1].
    pub fn window(&self, t0: f64, t1: f64) -> Window {
        let (mut sums, mut levels): Window = (Vec::new(), BTreeMap::new());
        for (&hour, fams) in &self.buckets {
            let h = hour as f64;
            if h + HOUR <= t0 || h > t1 {
                continue;
            }
            for (family, b) in fams {
                match sums.iter_mut().find(|(f, _)| f == family) {
                    Some((_, acc)) => acc.add(b),
                    None => sums.push((family.clone(), *b)),
                }
            }
            for (family, per) in self.effort.get(&hour).into_iter().flatten() {
                let acc = levels.entry(family.clone()).or_default();
                for (level, n) in per {
                    *acc.entry(level.clone()).or_default() += n;
                }
            }
        }
        (sums, levels)
    }
}

fn ts_of(raw: &[u8]) -> Option<f64> {
    fleetd_infra::json::decode::<Value>(raw).ok()?.get("ts")?.as_f64().filter(|t| t.is_finite())
}

/// The number a `<family>:<number>` word list gives a ledger family: the exact name, else the longest name the family ends
/// with after a dash, else `*`, else `default`. A word with no colon, a number that will not read, a negative or
/// non-finite one, names nothing.
pub fn family_weight(words: &[String], family: &str, default: Option<f64>) -> Option<f64> {
    let (mut exact, mut suffix, mut star, mut best) = (None, None, None, None::<usize>);
    for w in words {
        let Some((name, raw)) = w.rsplit_once(':') else { continue };
        let Ok(value) = raw.trim().parse::<f64>() else { continue };
        if !value.is_finite() || value < 0.0 {
            continue;
        }
        if name == family {
            exact = Some(value);
        } else if name == "*" {
            star = Some(value);
        } else if family.ends_with(&format!("-{name}")) && best.is_none_or(|b| name.len() > b) {
            (suffix, best) = (Some(value), Some(name.len()));
        }
    }
    exact.or(suffix).or(star).or(default)
}

/// X* in true input tokens, or None when it does not exist (w <= 0, no growth, no measured compaction).
pub fn break_even(g: Option<f64>, s: Option<f64>, r: Option<f64>, o: Option<f64>, w: f64, p: f64) -> Option<f64> {
    let (g, s, r, o) = (g.filter(|g| *g > 0.0)?, s?, r?, o?);
    (w > 0.0).then(|| s + (2.0 * g * (r + o * p + w * s) / w).sqrt())
}

/// The break-even inputs of one family's window sums: (g, S, R, O), None where the window measured none.
pub fn measures(b: &Sums) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let per = |sum: f64, n: u64| (n > 0).then(|| sum / n as f64);
    (per(b.grow_sum, b.grow_n), per(b.base_in, b.reprime), per(b.reprime_unc, b.reprime), per(b.cmp_out, b.cmp))
}

fn k(n: f64) -> String {
    if n < 1e6 {
        format!("{:.1}k", n / 1000.0)
    } else {
        format!("{:.2}M", n / 1e6)
    }
}

fn pct(part: f64, whole: f64) -> String {
    if whole == 0.0 {
        "n/a".into()
    } else {
        format!("{:.1}%", 100.0 * part / whole)
    }
}

/// Python's `%g`: six significant digits, trailing zeros dropped, exponent form below 1e-4 and from 1e6.
pub fn py_g(x: f64) -> String {
    if !x.is_finite() {
        return if x.is_nan() { "nan".into() } else if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let sci = format!("{x:.5e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_owned() } else { s.to_owned() };
    if !(-4..6).contains(&exp) {
        format!("{}e{}{:02}", trim(mant), if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        trim(&format!("{:.*}", (5 - exp) as usize, x))
    }
}

pub fn unread_note(b: &Sums) -> Option<String> {
    if b.unread == 0 { return None; }
    let seen = b.req.saturating_add(b.unread);
    let tok = if b.unread_tokens > 0 { format!(", {} unclassified tokens", k(b.unread_tokens as f64)) } else { String::new() };
    Some(format!("{} of rows: tokens unclassified, not folded ({} of {} request rows{tok})", pct(b.unread as f64, seen as f64), b.unread, seen))
}

/// One family's reading, as text.
pub fn family_line(family: &str, b: &Sums, levels: &BTreeMap<String, u64>, w: Option<f64>, p: f64) -> String {
    let mean = if b.req > 0 { k(b.inp / b.req as f64) } else { "n/a".into() };
    let mut head = format!("{family}: {} req, mean ctx {mean}, cache hit {}, uncached {} of input ({})", b.req, pct(b.cr, b.inp), pct(b.unc, b.inp), k(b.unc));
    if b.fail_n > 0 {
        head += &format!("; failed {} req carrying {} of input ({})", b.fail_n, k(b.fail_in), pct(b.fail_in, b.inp));
    }
    if b.cmp > 0 {
        head += &format!("; compactions {} ({} routed to another model), mean {} in at {} hit, {} of uncached, re-prime {}",
            b.cmp, b.cmp_routed, k(b.cmp_in / b.cmp as f64), pct(b.cmp_cr, b.cmp_in), pct(b.cmp_unc, b.unc), pct(b.reprime_unc, b.unc));
    } else {
        head += "; compactions 0";
    }
    let total: u64 = levels.values().sum();
    if total > 0 {
        let mut by: Vec<_> = levels.iter().collect();
        by.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let words: Vec<String> = by.iter().map(|(level, n)| format!("{level} {}", pct(**n as f64, total as f64))).collect();
        head += &format!("; effort {}", words.join(" "));
    }
    if let Some(note) = unread_note(b) { head += &format!("; {note}"); }
    let (g, s, r, o) = measures(b);
    let tail = match w {
        None => "break-even UNKNOWN: contextcost.cached_weight names no weight for it".to_owned(),
        Some(w) if w <= 0.0 => "break-even none: cached input weighs 0, so a compaction never pays for itself in tokens".to_owned(),
        Some(w) => match break_even(g, s, r, o, w, p) {
            None => format!("break-even UNKNOWN: the window measured {}", if g.is_none_or(|g| g == 0.0) { "no growth" } else { "no compaction" }),
            Some(x) => {
                let at = |w: f64| break_even(g, s, r, o, w, p).map_or_else(|| "n/a".into(), k);
                let unit = |v: Option<f64>| v.map_or_else(|| "n/a".into(), k);
                format!("break-even {} true at w={} (w={}: {}, w={}: {}), CLAUDE_CODE_AUTO_COMPACT_WINDOW={}; from g {}/req, base {}, re-prime {}, summary {} out at p={}",
                    k(x), py_g(w), py_g(w / 2.0), at(w / 2.0), py_g(w * 2.0), at(w * 2.0),
                    (((x + WINDOW_OVERHEAD) / 1000.0).round_ties_even() as i64).saturating_mul(1000i64), unit(g), unit(s), unit(r), unit(o), py_g(p))
            }
        },
    };
    format!("{head}; {tail}")
}

pub struct Reading {
    root: PathBuf,
    fold: Option<Fold>,
    read_at: Option<f64>,
}

impl Reading {
    pub fn new(root: &Path) -> Reading {
        Reading { root: root.to_path_buf(), fold: None, read_at: None }
    }

    /// The fold, read past its cursor unless the last read is inside contextcost.refresh_s.
    fn refresh(&mut self, s: &Settings, now: f64) -> std::io::Result<&Fold> {
        let n = |key: &str, default: f64| s.number(key).unwrap_or(default);
        let fold = self.fold.get_or_insert_with(|| {
            Fold::new(
                &tokencost::ledger_path(&self.root),
                n("contextcost.retain_h", 48.0) * HOUR,
                n("contextcost.compaction_min_input", 50_000.0).trunc(),
                n("contextcost.compaction_min_output", 1_500.0).trunc(),
                None,
            )
        });
        if self.read_at.is_none_or(|at| now - at >= n("contextcost.refresh_s", 60.0)) {
            fold.read(now)?;
            self.read_at = Some(now);
        }
        Ok(fold)
    }

    /// `fleet q context-cost [--hours H] [--family F]`: one header line, then one line per family by input, largest first.
    pub fn lines(&mut self, args: &[String], now: f64) -> CliAnswer {
        let s = Settings::load(&self.root).unwrap_or_else(|_| Settings::empty());
        let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1));
        let mut hours = s.number("contextcost.window_h").unwrap_or(24.0);
        if let Some(raw) = after("--hours") {
            match raw.trim().parse::<f64>() {
                Ok(h) => hours = h,
                Err(_) => return CliAnswer::out(0, vec!["context-cost: --hours takes a number".into()]),
            }
        }
        let only = after("--family").cloned();
        let fold = match self.refresh(&s, now) {
            Ok(fold) => fold,
            Err(e) => return CliAnswer::out(1, vec![format!("fleet q context-cost: OSError: {e}")]),
        };
        hours = hours.min(fold.retain_s / HOUR);
        let (mut sums, levels) = fold.window(now - hours * HOUR, now);
        let (cached, output) = (s.words("contextcost.cached_weight"), s.words("contextcost.output_weight"));
        let mut out = vec![format!(
            "context-cost over {}h (cursor at byte {} of {}; {} bytes folded since the resident started)",
            py_g(hours),
            fold.cursor(),
            tokencost::LEDGER,
            fold.bytes_read()
        )];
        sums.sort_by(|a, b| b.1.inp.total_cmp(&a.1.inp));
        let empty = BTreeMap::new();
        let (mut unread_rows, mut unread_toks) = (0u64, 0u64);
        for (family, b) in &sums {
            unread_rows += b.unread;
            unread_toks += b.unread_tokens;
            if only.as_ref().is_some_and(|o| family != o && !family.ends_with(&format!("-{o}"))) || b.req == 0 {
                continue;
            }
            let w = family_weight(&cached, family, None);
            let p = family_weight(&output, family, Some(1.0)).unwrap_or(1.0);
            out.push(format!("  {}", family_line(family, b, levels.get(family).unwrap_or(&empty), w, p)));
        }
        if unread_rows > 0 {
            out.push(format!("  window unread: {unread_rows} request row{} not folded ({} unclassified tokens)", if unread_rows == 1 { "" } else { "s" }, k(unread_toks as f64)));
        }
        if out.len() == 1 {
            out.push(format!("  no request rows in the window{}", only.map_or(String::new(), |o| format!(" for {o}"))));
        }
        CliAnswer::out(0, out)
    }
}

impl Reading {
    /// The context-cost fold of the proxy-usage ledger: its sessions (values by size alone) kept `retain_s`.
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        let r = fleetd_infra::heap::Reading::new("planner.contextcost.fold", "contextcost.rs:Reading::fold", "contextcost retain_s");
        match &self.fold {
            Some(f) => r.entries(f.sessions.len()).bytes(fleetd_infra::heap::shallow_hash(&f.sessions) as u64),
            None => r,
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn hour_of_and_family_line_saturate_instead_of_overflow_panicking() {
        let _ = hour_of(1e20);
        let _ = hour_of(-1e20);

        let b = Sums {
            req: u64::MAX,
            unread: 1,
            unread_tokens: u64::MAX,
            grow_n: 1,
            grow_sum: 1e15,
            reprime: 1,
            base_in: 1e15,
            reprime_unc: 1e15,
            cmp: 1,
            cmp_out: 1e15,
            ..Sums::default()
        };
        let mut acc = b;
        acc.add(&b);
        assert_eq!(acc.req, u64::MAX);
        assert_eq!(acc.unread_tokens, u64::MAX);
        assert!(unread_note(&b).is_some());
        let rendered = family_line("claude", &b, &BTreeMap::new(), Some(1e-30), 1.0);
        assert!(rendered.contains("CLAUDE_CODE_AUTO_COMPACT_WINDOW="), "{rendered}");
    }
}
