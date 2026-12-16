//! The spawn door's work-in-progress evidence (rules/spawn_wip.ts), as two facts.
//!
//! `lanes.unlanded`: the lanes of one checkout not merged into its base by ancestry, each with its tip, its age and the
//! seat that wrote its tip (the `Fleet-Seat` trailer), plus the seat the front proved for this call (`seat`, from the
//! call's bound key: never the payload's own `seat` field, which a caller writes). One `git for-each-ref --no-merged`
//! answers every lane at once (about 0.12 s over 1,160 refs on the hub, 12-09); the answer is held `cache_s` in this
//! resident and says whether it was read by this call (`fresh`), so only a fresh, uncut read can back a refusal. A failed
//! refresh serves the last read with its age and `stale_why`; with no read at all the fact says `unread`.
//!
//! `lanes.content_landed`: which of the given tips main already holds by content, tools/prior-art's test: `git merge-tree`
//! of the base and the tip is clean and writes the base's own tree (a squash-landed or merged-forward lane). One
//! `merge-tree --stdin` for every tip not yet judged at this base commit (about 20 ms a tip on the hub, so the rule asks
//! only for the lanes it would count or name), each answer held per (base commit, tip).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::git::{run_git_bounded_ex, GitRun};
use super::{LiveFactContext, LiveReader};

pub(crate) static READERS: &[(&str, LiveReader)] =
    &[("lanes.unlanded", read_lanes_unlanded), ("lanes.content_landed", read_lanes_content_landed)];

/// git's own output cap (facts/git.rs): an answer this close to it may be cut, so its counts are lower bounds.
const OUTPUT_CAP: usize = 512 << 10;
const NEAR_CAP: usize = OUTPUT_CAP - (4 << 10);
/// The most tips one `lanes.content_landed` call judges.
const CONTENT_MAX: usize = 200;

#[derive(Clone)]
struct Held {
    read_epoch: f64,
    lanes: Vec<Value>,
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

fn is_oid(s: &str) -> bool {
    s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn now_epoch() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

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

fn answer(h: &Held, now: f64, fresh: bool, stale_why: Option<String>, seat: Option<&str>) -> Value {
    json!({
        "lanes": h.lanes,
        "read_epoch": h.read_epoch,
        "age_s": (now - h.read_epoch).max(0.0),
        "fresh": fresh,
        "partial": h.partial,
        "stale_why": stale_why,
        "seat": seat,
    })
}

/// Args `{at, base, refs, seconds, cache_s}`: `at` an absolute checkout, `base` the ref a landed lane is merged into,
/// `refs` the ref prefix whose names (past three path parts: `refs/remotes/origin/`) are the lanes. `cache_s` 0 reads
/// fresh every call.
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
    if let Some(h) = cached.as_ref().filter(|h| cache_s > 0.0 && now - h.read_epoch < cache_s) {
        return Ok(answer(h, now, false, None, seat));
    }
    let no_merged = format!("--no-merged={base}");
    let format = "--format=%(refname:lstrip=3)%00%(objectname)%00%(committerdate:unix)%00%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)";
    match git_out(at, &["for-each-ref", no_merged.as_str(), format, refs], seconds, None) {
        Ok(out) => {
            let h = Held { read_epoch: now, partial: out.len() >= NEAR_CAP, lanes: parse_rows(&out) };
            if let Ok(mut m) = held().lock() {
                m.insert(key, h.clone());
            }
            Ok(answer(&h, now, true, None, seat))
        }
        Err(why) => Ok(match cached {
            Some(h) => answer(&h, now, false, Some(why), seat),
            None => json!({ "unread": why }),
        }),
    }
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

/// Args `{at, base, tips, seconds}`: which of `tips` (full shas) the base holds by content. Answer `{landed, checked,
/// base, why}`: `checked` every tip judged (now or before, at this base commit), `why` what cut the judging short.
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
    let commit_ref = format!("{base}^{{commit}}");
    let tree_ref = format!("{base}^{{tree}}");
    let (base_commit, base_tree) = match git_out(at, &["rev-parse", &commit_ref, &tree_ref], seconds, None) {
        Ok(out) => {
            let mut it = out.lines().map(str::trim);
            match (it.next(), it.next()) {
                (Some(c), Some(t)) if is_oid(c) && is_oid(t) => (c.to_string(), t.to_string()),
                _ => return Ok(json!({ "landed": [], "checked": [], "base": null, "why": format!("{base} did not resolve in {at}") })),
            }
        }
        Err(why) => return Ok(json!({ "landed": [], "checked": [], "base": null, "why": why })),
    };
    let mut known: HashMap<String, bool> = judged().lock().map(|m| recall(&m, at, &base_commit, &tips)).unwrap_or_default();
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
                if let Ok(mut m) = judged().lock() {
                    remember(&mut m, at, &base_commit, &found);
                }
            }
            Err(e) => why = Some(e),
        }
    }
    let checked: Vec<&String> = tips.iter().filter(|t| known.contains_key(*t)).collect();
    let landed: Vec<&String> = tips.iter().filter(|t| known.get(*t) == Some(&true)).collect();
    Ok(json!({ "landed": landed, "checked": checked, "base": base_commit, "why": why }))
}

#[cfg(test)]
mod tests {
    use super::*;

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
