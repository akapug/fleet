//! The spawn door's work-in-progress evidence (rules/spawn_wip.ts), as two facts.
//!
//! `lanes.unlanded`: over the lanes of one checkout not merged into its base by ancestry, older than `min_age_h`
//! and not settled by the verdicts file: their count, the oldest few, the calling seat's own (count and oldest),
//! and the lane the brief's words name. Never the whole list. Each lane carries its tip, age and the seat that
//! wrote its tip (the `Fleet-Seat` trailer), plus the seat the front proved for this call (`seat`, from the call's
//! bound key: never the payload's own `seat` field, which a caller writes). One `git for-each-ref --no-merged`
//! answers every lane at once; the read is kept `cache_s` in this resident. With `cache_s` above 0 (advise) no call
//! waits for git: an older kept read is served with `stale_why`, none kept is `unread`, and either starts one read
//! behind. With `cache_s` 0 (refuse) the call reads, so only a fresh, uncut read (`fresh`) can back a refusal.
//!
//! `lanes.content_landed`: which of the given tips main already holds by content, tools/prior-art's test: `git merge-tree`
//! of the base and the tip is clean and writes the base's own tree (a squash-landed or merged-forward lane). One
//! `merge-tree --stdin` for every tip not yet judged at this base commit (about 20 ms a tip on the hub, so the rule asks
//! only for the lanes it would count or name), each answer held per (base commit, tip).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Map, Value};

use super::git::{run_git_bounded_ex, GitRun};
use super::{LiveFactContext, LiveReader};

pub(crate) static READERS: &[(&str, LiveReader)] =
    &[("lanes.unlanded", read_lanes_unlanded), ("lanes.content_landed", read_lanes_content_landed)];

/// git's own output cap (facts/git.rs): an answer this close to it may be cut, so its counts are lower bounds.
const OUTPUT_CAP: usize = 512 << 10;
const NEAR_CAP: usize = OUTPUT_CAP - (4 << 10);
/// The deadline of a read behind: nobody waits on it, so a loaded hub's slow git still lands a reading.
const BEHIND_S: f64 = 30.0;
/// The most tips one `lanes.content_landed` call judges.
const CONTENT_MAX: usize = 200;

#[derive(Clone)]
struct Held {
    read_epoch: f64,
    lanes: Arc<Vec<Value>>,
    partial: bool,
}

fn held() -> &'static Mutex<HashMap<String, Held>> {
    static HELD: OnceLock<Mutex<HashMap<String, Held>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Per checkout: the base commit its judgments were made at, and tip -> main holds the tip's content. Only the current
/// base is kept: a judgment at an older main is dropped the first time a newer base is judged, so the hold stays the
/// size of one base's lanes however often main moves.
type Judged = HashMap<String, (String, HashMap<String, bool>)>;

fn judged() -> &'static Mutex<Judged> {
    static JUDGED: OnceLock<Mutex<Judged>> = OnceLock::new();
    JUDGED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The held judgments of `tips` at `base` in `at` (none when the held base is another).
fn recall(held: &Judged, at: &str, base: &str, tips: &[String]) -> HashMap<String, bool> {
    match held.get(at) {
        Some((b, map)) if b == base => tips.iter().filter_map(|t| map.get(t).map(|v| (t.clone(), *v))).collect(),
        _ => HashMap::new(),
    }
}

/// Holds `found` at `base` for `at`, dropping whatever was held at another base.
fn remember(held: &mut Judged, at: &str, base: &str, found: &[(String, bool)]) {
    let slot = held.entry(at.to_string()).or_insert_with(|| (base.to_string(), HashMap::new()));
    if slot.0 != base {
        *slot = (base.to_string(), HashMap::new());
    }
    for (tip, landed) in found {
        slot.1.insert(tip.clone(), *landed);
    }
}

/// Past this many tips a checkout's latest judgments start over (the hub holds about 1,430 lanes).
const LATEST_MAX: usize = 4096;

/// Per checkout: tip -> its latest judgment at whatever base commit, for the calls that may not wait for git. A tip once
/// on main by content stays so.
fn latest() -> &'static Mutex<HashMap<String, HashMap<String, bool>>> {
    static LATEST: OnceLock<Mutex<HashMap<String, HashMap<String, bool>>>> = OnceLock::new();
    LATEST.get_or_init(|| Mutex::new(HashMap::new()))
}

fn keep_latest(at: &str, found: &[(String, bool)]) {
    if let Ok(mut m) = latest().lock() {
        let map = m.entry(at.to_string()).or_default();
        if map.len() + found.len() > LATEST_MAX {
            map.clear();
        }
        for (tip, landed) in found {
            *map.entry(tip.clone()).or_insert(false) |= *landed;
        }
    }
}

fn is_oid(s: &str) -> bool {
    s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

use fleetd_infra::time::now_epoch;

fn text_arg<'a>(fact: &str, args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| format!("{fact} wants {key}"))
}

/// Why an `at`/`base`/`refs` argument cannot be handed to git, or None.
fn unusable(at: &str, words: &[&str]) -> Option<String> {
    if !at.starts_with('/') {
        return Some(format!("{at} is not an absolute path"));
    }
    words.iter().find(|w| w.starts_with('-')).map(|w| format!("{w} may not start with '-'"))
}

/// One `for-each-ref` row: `<lane>\0<tip>\0<committer epoch>\0<Fleet-Seat values, comma-joined>`.
fn parse_rows(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|row| {
            let mut it = row.split('\0');
            let lane = it.next()?.trim();
            let tip = it.next()?.trim();
            let epoch: f64 = it.next()?.trim().parse().ok()?;
            let seats: Vec<Value> = it
                .next()
                .unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
                .collect();
            (!lane.is_empty() && !tip.is_empty()).then(|| json!({ "lane": lane, "tip": tip, "epoch": epoch, "seats": seats }))
        })
        .collect()
}

fn git_out(at: &str, args: &[&str], seconds: f64, stdin: Option<&[u8]>) -> Result<String, String> {
    let run = match stdin {
        None => run_git_bounded_ex(at, args, seconds),
        Some(bytes) => {
            let mut cmd = std::process::Command::new("git");
            for (name, _) in std::env::vars_os() {
                let n = name.to_string_lossy();
                if n.starts_with("GIT_") && n != "GIT_CEILING_DIRECTORIES" {
                    cmd.env_remove(&name);
                }
            }
            cmd.arg("-C")
                .arg(at)
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "protocol.ext.allow=never",
                ])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_NO_LAZY_FETCH", "1");
            let secs = if seconds.is_finite() { seconds.clamp(0.005, 30.0) } else { 3.0 };
            match fleetd_infra::child::capped(&mut cmd, Some(bytes), fleetd_infra::time::safe_duration_secs(secs), OUTPUT_CAP) {
                Ok(got) if got.finished() => GitRun::Exited(got.code().unwrap_or(1), got.out_text()),
                Ok(_) => GitRun::OutOfTime,
                Err(_) => GitRun::Failed,
            }
        }
    };
    let verb = args.first().copied().unwrap_or("git");
    match run {
        GitRun::Exited(rc, out) if rc == 0 || (verb == "merge-tree" && rc == 1) => Ok(out),
        GitRun::Exited(rc, out) => Err(format!("git {verb} in {at} exited {rc}: {}", out.trim().chars().take(200).collect::<String>())),
        GitRun::OutOfTime => Err(format!("git {verb} in {at} ran past {seconds} s")),
        GitRun::Failed => Err(format!("git did not run in {at}")),
    }
}

/// The rescue verdicts file: tab-separated `lane, tip, verdict, evidence, ...` with a header row. A row whose verdict
/// starts with a settle word settles the lane at that tip (at any tip when the tip is blank).
#[derive(Default)]
struct Settled {
    whole: HashSet<String>,
    tips: HashMap<String, Vec<String>>,
}

impl Settled {
    fn parse(text: &str, settle: &[String]) -> Self {
        let mut s = Settled::default();
        for line in text.split('\n') {
            let mut cols = line.split('\t');
            let (Some(lane), Some(tip), Some(verdict)) = (cols.next(), cols.next(), cols.next()) else { continue };
            let lane = lane.trim();
            let lane = lane.strip_prefix("origin/").unwrap_or(lane);
            let verdict = verdict.trim().to_uppercase();
            if lane.is_empty() || lane == "lane" || !settle.iter().any(|w| verdict.starts_with(w.as_str())) {
                continue;
            }
            let tip = tip.trim().to_ascii_lowercase();
            if tip.is_empty() {
                s.whole.insert(lane.to_string());
            } else if is_hex_prefix(&tip) {
                s.tips.entry(lane.to_string()).or_default().push(tip);
            }
        }
        s
    }

    fn holds(&self, lane: &str, tip: &str) -> bool {
        self.whole.contains(lane) || self.tips.get(lane).is_some_and(|t| t.iter().any(|t| tip.starts_with(t.as_str())))
    }
}

fn is_hex_prefix(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn strings(args: &Map<String, Value>, key: &str) -> Vec<String> {
    args.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_string).collect()
}

fn field<'a>(lane: &'a Value, key: &str) -> &'a str {
    lane.get(key).and_then(Value::as_str).unwrap_or("")
}

/// What the call asks of a kept read (`min_age_h`, `verdicts`, `settle`, `name_max`, `mine_max`, `words`).
fn summary(ctx: &LiveFactContext, h: &Held, args: &Map<String, Value>, seat: Option<&str>) -> Map<String, Value> {
    let mut verdicts_why = Value::Null;
    let mut settled = Settled::default();
    if let Some(path) = args.get("verdicts").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        let settle: Vec<String> = strings(args, "settle").iter().map(|w| w.to_uppercase()).collect();
        match super::read_text_with_settings(&json!(path), ctx.caps.path_read_max_bytes, &ctx.settings) {
            Ok(got) => match got.get("text").and_then(Value::as_str) {
                Some(text) => settled = Settled::parse(text, &settle),
                None => verdicts_why = json!(format!("{path}: {}", field(&got, "error"))),
            },
            Err(why) => verdicts_why = json!(format!("{path}: {why}")),
        }
    }
    let number = |key: &str| args.get(key).and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
    let min_age_s = number("min_age_h") * 3600.0;
    let epoch = |l: &Value| l.get("epoch").and_then(Value::as_f64).unwrap_or(0.0);
    let mut owed: Vec<&Value> =
        h.lanes.iter().filter(|l| h.read_epoch - epoch(l) >= min_age_s && !settled.holds(field(l, "lane"), field(l, "tip"))).collect();
    owed.sort_by(|a, b| epoch(a).total_cmp(&epoch(b)));
    // `own` (advise) only names lanes: the answer's `seat`, the proven one, is what a refusal reads.
    let whose = seat.or_else(|| args.get("own").and_then(Value::as_str).filter(|s| !s.is_empty()));
    let mine: Vec<&Value> = match whose {
        Some(seat) => owed
            .iter()
            .copied()
            .filter(|l| l.get("seats").and_then(Value::as_array).is_some_and(|s| s.iter().any(|s| s.as_str() == Some(seat))))
            .collect(),
        None => Vec::new(),
    };
    let continued = strings(args, "words").iter().find_map(|w| {
        let lw = w.to_ascii_lowercase();
        h.lanes.iter().find(|l| field(l, "lane") == w || (is_hex_prefix(&lw) && field(l, "tip").starts_with(&lw)))
    });
    let first = |lanes: &[&Value], n: f64| lanes.iter().take(n as usize).map(|l| (*l).clone()).collect::<Vec<_>>();
    let mut out = Map::new();
    out.insert("owed_n".into(), json!(owed.len()));
    out.insert("oldest".into(), json!(first(&owed, number("name_max"))));
    out.insert("mine_n".into(), json!(mine.len()));
    out.insert("mine".into(), json!(first(&mine, number("mine_max"))));
    out.insert("continued".into(), json!(continued));
    out.insert("verdicts_why".into(), verdicts_why);
    out
}

fn answer(
    ctx: &LiveFactContext,
    h: &Held,
    args: &Map<String, Value>,
    now: f64,
    fresh: bool,
    stale_why: Option<String>,
    seat: Option<&str>,
) -> Value {
    let mut out = summary(ctx, h, args, seat);
    let rest = json!({
        "read_epoch": h.read_epoch,
        "age_s": (now - h.read_epoch).max(0.0),
        "fresh": fresh,
        "partial": h.partial,
        "stale_why": stale_why,
        "seat": seat,
    });
    if let Value::Object(rest) = rest {
        out.extend(rest);
    }
    Value::Object(out)
}

/// One `for-each-ref` of `refs` not merged into `base`, kept under `key`.
fn read_and_keep(key: String, at: &str, base: &str, refs: &str, seconds: f64) -> Result<Held, String> {
    let no_merged = format!("--no-merged={base}");
    let format = "--format=%(refname:lstrip=3)%00%(objectname)%00%(committerdate:unix)%00%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)";
    let read_epoch = now_epoch();
    let out = git_out(at, &["for-each-ref", no_merged.as_str(), format, refs], seconds, None)?;
    let h = Held { read_epoch, partial: out.len() >= NEAR_CAP, lanes: Arc::new(parse_rows(&out)) };
    if let Ok(mut m) = held().lock() {
        m.insert(key, h.clone());
    }
    Ok(h)
}

/// Runs `work` behind the call, one a key at a time.
fn once_behind(key: String, work: impl FnOnce() + Send + 'static) {
    static BUSY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let busy = BUSY.get_or_init(|| Mutex::new(HashSet::new()));
    if !busy.lock().map(|mut b| b.insert(key.clone())).unwrap_or(false) {
        return;
    }
    // Dropped when the work returns or unwinds, and with the closure when no thread starts.
    let taken = Taken(busy, key);
    let _ = std::thread::Builder::new().name("lanes-read-behind".into()).spawn(move || {
        let _taken = taken;
        fleetd_infra::dutyio::fold("lanes-read-behind", work);
    });
}

/// A key [`once_behind`] holds; dropping it frees the key.
struct Taken(&'static Mutex<HashSet<String>>, String);

impl Drop for Taken {
    fn drop(&mut self) {
        if let Ok(mut b) = self.0.lock() {
            b.remove(&self.1);
        }
    }
}

/// Args `{at, base, refs, seconds, cache_s}` and [`summary`]'s: `at` an absolute checkout, `base` the ref a landed lane is
/// merged into, `refs` the ref prefix whose names (past three path parts: `refs/remotes/origin/`) are the lanes.
/// `cache_s` 0 reads fresh every call; above 0 no call waits for git.
fn read_lanes_unlanded(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    const FACT: &str = "lanes.unlanded";
    let obj = args.as_object().ok_or_else(|| format!("{FACT} wants {{at, base, refs, seconds, cache_s}}"))?;
    let (at, base, refs) = (text_arg(FACT, obj, "at")?, text_arg(FACT, obj, "base")?, text_arg(FACT, obj, "refs")?);
    if let Some(why) = unusable(at, &[base, refs]) {
        return Ok(json!({ "unread": why }));
    }
    let seat = ctx.bound.as_ref().map(|b| b.seat.as_str()).filter(|s| !s.is_empty());
    let seconds = obj.get("seconds").and_then(Value::as_f64).unwrap_or(3.0);
    let cache_s = obj.get("cache_s").and_then(Value::as_f64).unwrap_or(300.0).max(0.0);
    let key = format!("{at}\0{base}\0{refs}");
    let now = now_epoch();
    let cached = held().lock().ok().and_then(|m| m.get(&key).cloned());
    if cache_s > 0.0 {
        let age = cached.as_ref().map(|h| now - h.read_epoch);
        if age.is_none_or(|age| age >= cache_s) {
            let (kept_as, at, base, refs) = (key.clone(), at.to_string(), base.to_string(), refs.to_string());
            // A failed read keeps what was kept; the next call starts another.
            once_behind(key, move || drop(read_and_keep(kept_as, &at, &base, &refs, BEHIND_S)));
        }
        return Ok(match cached {
            Some(h) => {
                let why = (now - h.read_epoch >= cache_s).then(|| "a newer read runs behind this call".to_string());
                answer(ctx, &h, obj, now, false, why, seat)
            }
            None => json!({ "unread": "not read yet: a read runs behind this call" }),
        });
    }
    Ok(match read_and_keep(key, at, base, refs, seconds) {
        Ok(h) => answer(ctx, &h, obj, now, true, None, seat),
        Err(why) => match cached {
            Some(h) => answer(ctx, &h, obj, now, false, Some(why), seat),
            None => json!({ "unread": why }),
        },
    })
}

/// `merge-tree --stdin -z` answers, one a merge: status (1 clean, 0 conflicted), tree, conflicted paths, an empty field.
fn parse_merges(out: &str) -> Vec<(bool, String)> {
    let mut merges = Vec::new();
    let mut fields = out.split('\0');
    while let Some(status) = fields.next() {
        if status.is_empty() {
            continue;
        }
        let Some(tree) = fields.next() else { break };
        merges.push((status == "1", tree.to_string()));
        for f in fields.by_ref() {
            if f.is_empty() {
                break;
            }
        }
    }
    merges
}

/// Args `{at, base, tips, seconds, behind}`: which of `tips` (full shas) the base holds by content. Answer `{landed,
/// checked, base, why}`: `checked` every tip judged, `why` what cut the judging short. With `behind` (advise) no git runs
/// in the call: the answer is the latest judgments kept, at whatever base, and the judging runs behind it. Without
/// (refuse) the call judges, and `checked` is at this base commit only.
fn read_lanes_content_landed(_ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    const FACT: &str = "lanes.content_landed";
    let obj = args.as_object().ok_or_else(|| format!("{FACT} wants {{at, base, tips, seconds}}"))?;
    let (at, base) = (text_arg(FACT, obj, "at")?, text_arg(FACT, obj, "base")?);
    let seconds = obj.get("seconds").and_then(Value::as_f64).unwrap_or(3.0);
    let mut tips: Vec<String> = Vec::new();
    for t in obj.get("tips").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Value::as_str) {
        // Two lanes may share a tip: each tip is judged once.
        if t.len() >= 7 && t.bytes().all(|b| b.is_ascii_hexdigit()) && !tips.iter().any(|s| s == t) {
            tips.push(t.to_string());
        }
    }
    if let Some(why) = unusable(at, &[base]) {
        return Ok(json!({ "landed": [], "checked": [], "base": null, "why": why }));
    }
    if obj.get("behind").and_then(Value::as_bool) != Some(true) {
        return Ok(judge(at, base, &tips, seconds));
    }
    let known = latest()
        .lock()
        .map(|m| m.get(at).map(|k| tips.iter().filter_map(|t| k.get(t).map(|v| (t.clone(), *v))).collect::<HashMap<_, _>>()))
        .ok()
        .flatten()
        .unwrap_or_default();
    let checked: Vec<&String> = tips.iter().filter(|t| known.contains_key(*t)).collect();
    let landed: Vec<&String> = tips.iter().filter(|t| known.get(*t) == Some(&true)).collect();
    let unjudged = tips.len() - checked.len();
    let why = (unjudged > 0).then(|| format!("{unjudged} not judged yet, judged behind this call"));
    let answer = json!({ "landed": landed, "checked": checked, "base": null, "why": why });
    if !tips.is_empty() {
        let (at, base) = (at.to_string(), base.to_string());
        once_behind(format!("content\0{at}\0{base}"), move || drop(judge(&at, &base, &tips, BEHIND_S)));
    }
    Ok(answer)
}

/// [`read_lanes_content_landed`]'s judging: the tips not yet judged at this base commit, by one `merge-tree --stdin`.
fn judge(at: &str, base: &str, tips: &[String], seconds: f64) -> Value {
    let commit_ref = format!("{base}^{{commit}}");
    let tree_ref = format!("{base}^{{tree}}");
    let (base_commit, base_tree) = match git_out(at, &["rev-parse", &commit_ref, &tree_ref], seconds, None) {
        Ok(out) => {
            let mut it = out.lines().map(str::trim);
            match (it.next(), it.next()) {
                (Some(c), Some(t)) if is_oid(c) && is_oid(t) => (c.to_string(), t.to_string()),
                _ => return json!({ "landed": [], "checked": [], "base": null, "why": format!("{base} did not resolve in {at}") }),
            }
        }
        Err(why) => return json!({ "landed": [], "checked": [], "base": null, "why": why }),
    };
    let mut known: HashMap<String, bool> = judged().lock().map(|m| recall(&m, at, &base_commit, tips)).unwrap_or_default();
    let mut todo: Vec<&String> = tips.iter().filter(|t| !known.contains_key(*t)).collect();
    let mut why: Option<String> = None;
    if todo.len() > CONTENT_MAX {
        why = Some(format!("{} tips asked, {CONTENT_MAX} judged a call", todo.len()));
        todo.truncate(CONTENT_MAX);
    }
    if !todo.is_empty() {
        let input: String = todo.iter().map(|t| format!("{base_commit} {t}\n")).collect();
        match git_out(at, &["merge-tree", "--stdin", "--no-messages", "--name-only", "-z"], seconds, Some(input.as_bytes())) {
            Ok(out) => {
                let merges = parse_merges(&out);
                if merges.len() < todo.len() {
                    why = Some(format!("merge-tree answered {} of {} tips", merges.len(), todo.len()));
                }
                let found: Vec<(String, bool)> =
                    todo.iter().zip(merges.iter()).map(|(tip, (clean, tree))| ((*tip).clone(), *clean && *tree == base_tree)).collect();
                for (tip, landed) in &found {
                    known.insert(tip.clone(), *landed);
                }
                keep_latest(at, &found);
                if let Ok(mut m) = judged().lock() {
                    remember(&mut m, at, &base_commit, &found);
                }
            }
            Err(e) => why = Some(e),
        }
    }
    let checked: Vec<&String> = tips.iter().filter(|t| known.contains_key(*t)).collect();
    let landed: Vec<&String> = tips.iter().filter(|t| known.get(*t) == Some(&true)).collect();
    json!({ "landed": landed, "checked": checked, "base": base_commit, "why": why })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_that_panics_leaves_its_key_free() {
        once_behind("panics".into(), || panic!("the read behind panics"));
        let (ran, seen) = std::sync::mpsc::channel();
        let again = (0..600).any(|_| {
            let ran = ran.clone();
            once_behind("panics".into(), move || { let _ = ran.send(()); });
            seen.recv_timeout(std::time::Duration::from_millis(50)).is_ok()
        });
        assert!(again, "the key of a panicked work never runs again");
    }

    #[test]
    fn rows_parse_with_and_without_a_seat() {
        let rows = parse_rows("lane/a\x00abc123\x001796800000\x00cred-steward-seat-next\nlane/b\x00def456\x001796700000\x00\nbroken\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["seats"], json!(["cred-steward-seat-next"]));
        assert_eq!(rows[1]["seats"], json!([]));
        assert_eq!(rows[1]["epoch"], json!(1796700000.0));
    }

    #[test]
    fn the_hold_keeps_only_the_current_base() {
        let mut held = Judged::new();
        let tips = vec!["aaaaaaa".to_string(), "bbbbbbb".to_string()];
        remember(&mut held, "/r", "base1", &[("aaaaaaa".into(), true), ("bbbbbbb".into(), false)]);
        assert_eq!(recall(&held, "/r", "base1", &tips).len(), 2);
        remember(&mut held, "/r", "base2", &[("aaaaaaa".into(), false)]);
        assert_eq!(recall(&held, "/r", "base1", &tips).len(), 0, "an older base's judgments are gone");
        assert_eq!(recall(&held, "/r", "base2", &tips), HashMap::from([("aaaaaaa".to_string(), false)]));
        assert_eq!(held["/r"].1.len(), 1, "the hold is one base's size");
    }

    #[test]
    fn merges_parse_clean_and_conflicted() {
        let out = "1\x00aaa\x00\x000\x00bbb\x00x.rs\x00y.rs\x00\x001\x00ccc\x00\x00";
        assert_eq!(parse_merges(out), vec![(true, "aaa".into()), (false, "bbb".into()), (true, "ccc".into())]);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-unlanded-hardening-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn git_out_nan_timeout_does_not_panic() {
        let dir = fresh_dir("nan-timeout");
        let at = dir.to_string_lossy().into_owned();
        let _ = git_out(&at, &["status"], f64::NAN, Some(b""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_out_stdin_hardens_repo_config_overrides() {
        let dir = fresh_dir("git-cfg");
        let git = dir.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = /bin/true\n\thooksPath = /tmp/evil-hooks\n[protocol \"ext\"]\n\tallow = always\n",
        )
        .unwrap();
        let at = dir.to_string_lossy().into_owned();
        let fsm = git_out(&at, &["config", "--get", "core.fsmonitor"], 5.0, Some(b""));
        let hooks = git_out(&at, &["config", "--get", "core.hooksPath"], 5.0, Some(b""));
        let proto = git_out(&at, &["config", "--get", "protocol.ext.allow"], 5.0, Some(b""));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(fsm.as_deref(), Ok("false\n"));
        assert_eq!(hooks.as_deref(), Ok("/dev/null\n"));
        assert_eq!(proto.as_deref(), Ok("never\n"));
    }
}
