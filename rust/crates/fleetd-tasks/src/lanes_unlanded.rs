//! `lanes_off_main` answers every `refs/heads/lane/*` a trunk does not reach by ancestry in ONE `git for-each-ref`:
//! each lane's name, its tip, its committer's epoch and the seats that wrote its tip (the `Fleet-Seat` trailer).
//! `content_landed` then answers which of those tips the trunk already holds by CONTENT — a squash-landed or
//! merged-forward lane — in `git merge-tree --stdin` calls of at most [`CONTENT_MAX`] tips one after another inside
//! the caller's seconds together, `--allow-unrelated-histories` so one lane cut from nowhere cannot stop the rest:
//! the merge of the trunk and the tip is clean and writes the trunk's own tree. About 20 ms a tip on the hub, so a
//! caller asks only for the lanes it would name or count.
//!
//! Every git here runs hardened (`fleetd_infra::git::hardened`): the caller's `GIT_*` selection and the global config
//! aside, the repository's hooks, file monitor and `ext::` transport off, no optional lock taken. A read that could not
//! run answers `Err`, never an empty list: a caller that cannot read git says nothing and asks next time.

use serde_json::Value;

/// git's own output cap: an answer this close to it may be cut, so its counts are lower bounds.
pub const OUTPUT_CAP: usize = 512 << 10;
/// Within this many bytes of [`OUTPUT_CAP`] an answer reads as cut.
pub const NEAR_CAP: usize = OUTPUT_CAP - (4 << 10);
/// The most tips one [`content_landed`] call judges.
pub const CONTENT_MAX: usize = 200;

/// One lane a trunk does not reach: its name, its tip, when its tip was made, and the seats that wrote it.
#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    /// The lane's name past `refs/heads/` (`lane/<name>`).
    pub lane: String,
    /// Its tip, a full oid.
    pub tip: String,
    /// Its committer's epoch seconds.
    pub epoch: f64,
    /// The seats that wrote its tip, from the `Fleet-Seat` trailers, in order.
    pub seats: Vec<String>,
}

impl Lane {
    /// As a JSON object, for a caller that answers a rule or records a row.
    pub fn to_value(self) -> Value {
        serde_json::json!({ "lane": self.lane, "tip": self.tip, "epoch": self.epoch, "seats": self.seats })
    }
}

/// Whether `s` is a full or abbreviated oid of hex digits (at least 40 bytes and all hex is a full oid).
pub fn is_oid(s: &str) -> bool {
    s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Why `at` or a word cannot be handed to git, or None.
pub fn unusable(at: &str, words: &[&str]) -> Option<String> {
    if !at.starts_with('/') {
        return Some(format!("{at} is not an absolute path"));
    }
    words.iter().find(|w| w.starts_with('-')).map(|w| format!("{w} may not start with '-'"))
}

/// One `for-each-ref` row: `<lane>\0<tip>\0<committer epoch>\0<Fleet-Seat values, comma-joined>`.
pub fn parse_rows(out: &str) -> Vec<Lane> {
    out.lines()
        .filter_map(|row| {
            let mut it = row.split('\0');
            let lane = it.next()?.trim();
            let tip = it.next()?.trim();
            let epoch: f64 = it.next()?.trim().parse().ok()?;
            let seats: Vec<String> = it
                .next()
                .unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            (!lane.is_empty() && !tip.is_empty()).then(|| Lane { lane: lane.to_string(), tip: tip.to_string(), epoch, seats })
        })
        .collect()
}

/// `merge-tree --stdin -z` answers, one a merge: status (1 clean, 0 conflicted), tree, conflicted paths, an empty field.
pub fn parse_merges(out: &str) -> Vec<(bool, String)> {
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

/// One hardened git call in `at`, `seconds` for it and (with `stdin`) its bytes on stdin. git's exit 1 is an answer for
/// `merge-tree` (it names a conflicted merge), and with `--quiet` an answer everywhere (git was asked to say nothing
/// rather than fail: an empty answer means "not there", and a git that would not run still answers `Err`).
pub fn git_out(at: &str, args: &[&str], seconds: f64, stdin: Option<&[u8]>) -> Result<String, String> {
    let secs = if seconds.is_finite() && seconds > 0.0 { seconds.clamp(0.005, 60.0) } else { 3.0 };
    let run = fleetd_infra::child::capped(fleetd_infra::git::hardened("git", at).args(args), stdin, fleetd_infra::time::safe_duration_secs(secs), OUTPUT_CAP);
    let verb = args.first().copied().unwrap_or("git");
    match run {
        Ok(got) if got.finished() => match got.code() {
            Some(0) | Some(1) if verb == "merge-tree" || args.contains(&"--quiet") => Ok(got.out_text()),
            Some(0) => Ok(got.out_text()),
            Some(rc) => Err(format!("git {verb} in {at} exited {rc}: {}", got.out_text().trim().chars().take(200).collect::<String>())),
            None => Err(format!("git {verb} in {at} was ended by a signal")),
        },
        Ok(_) => Err(format!("git {verb} in {at} ran past {secs} s")),
        Err(e) => Err(format!("git did not run in {at}: {e}")),
    }
}

/// Every lane under `refs` that `base` does not reach by ancestry, with its tip, its committer's epoch and the seats that
/// wrote its tip. One `git for-each-ref`. The second answer is true when the output came near git's own cap, so the list
/// may be cut and its counts are lower bounds.
pub fn lanes_off_main(at: &str, base: &str, refs: &str, seconds: f64) -> Result<(Vec<Lane>, bool), String> {
    if let Some(why) = unusable(at, &[base, refs]) {
        return Err(why);
    }
    let no_merged = format!("--no-merged={base}");
    let format =
        "--format=%(refname:lstrip=2)%00%(objectname)%00%(committerdate:unix)%00%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)";
    let out = git_out(at, &["for-each-ref", no_merged.as_str(), format, refs], seconds, None)?;
    Ok((parse_rows(&out), out.len() >= NEAR_CAP))
}

/// The trunk's commit and tree, resolved once for a caller that judges many tips at it.
pub fn trunk_ids(at: &str, base: &str, seconds: f64) -> Result<(String, String), String> {
    if let Some(why) = unusable(at, &[base]) {
        return Err(why);
    }
    let (commit, tree) = (format!("{base}^{{commit}}"), format!("{base}^{{tree}}"));
    let out = git_out(at, &["rev-parse", commit.as_str(), tree.as_str()], seconds, None)?;
    let mut it = out.lines().map(str::trim);
    match (it.next(), it.next()) {
        (Some(c), Some(t)) if is_oid(c) && is_oid(t) => Ok((c.to_string(), t.to_string())),
        _ => Err(format!("{base} did not resolve in {at}")),
    }
}

/// Which of `tips` (full shas, judged once a tip however many lanes carry it) the trunk at `base_commit`/`base_tree`
/// already holds by content. `merge-tree --stdin` calls of at most [`CONTENT_MAX`] tips one after another, all inside
/// `seconds` together and with `--allow-unrelated-histories`, so one lane cut from nowhere cannot stop the rest. What
/// was judged when the budget ran out is answered; the second answer names how many tips were not and why.
pub fn content_landed(at: &str, base_commit: &str, base_tree: &str, tips: &[String], seconds: f64) -> Result<(Vec<(String, bool)>, Option<String>), String> {
    let mut todo: Vec<String> = Vec::new();
    for t in tips {
        if t.len() >= 7 && t.bytes().all(|b| b.is_ascii_hexdigit()) && !todo.iter().any(|s| s == t) {
            todo.push(t.to_string());
        }
    }
    let budget = if seconds.is_finite() && seconds > 0.0 { seconds } else { 3.0 };
    let began = std::time::Instant::now();
    let mut judged: Vec<(String, bool)> = Vec::new();
    let mut cut: Option<String> = None;
    for (n, slice) in todo.chunks(CONTENT_MAX).enumerate() {
        let left = budget - began.elapsed().as_secs_f64();
        if left <= 0.0 {
            cut = Some(format!("the {budget}s budget ran out"));
            break;
        }
        let input: String = slice.iter().map(|t| format!("{base_commit} {t}\n")).collect();
        match git_out(at, &["merge-tree", "--stdin", "--allow-unrelated-histories", "--no-messages", "--name-only", "-z"], left, Some(input.as_bytes())) {
            Ok(out) => {
                let merges = parse_merges(&out);
                // A clean merge that writes the trunk's own tree is a lane main already holds by content.
                for (i, (clean, tree)) in merges.iter().enumerate() {
                    if let Some(tip) = slice.get(i) {
                        judged.push((tip.clone(), *clean && tree == base_tree));
                    }
                }
                if merges.len() < slice.len() {
                    cut = Some(format!("merge-tree answered {} of {} tips", merges.len(), slice.len()));
                    break;
                }
            }
            // Nothing judged yet: the read could not run, so the caller says nothing and asks next time.
            Err(why) if n == 0 => return Err(why),
            Err(why) => {
                cut = Some(why);
                break;
            }
        }
    }
    let why = (judged.len() < todo.len()).then(|| {
        let cause = cut.map(|c| format!(": {c}")).unwrap_or_default();
        format!("{} of {} tips judged, {} not judged{cause}", judged.len(), todo.len(), todo.len() - judged.len())
    });
    Ok((judged, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_parse_with_their_seats() {
        let out = "lane/a\u{0}aaaa\u{0}1700000000\u{0}seat-one,seat-two\nlane/b\u{0}bbbb\u{0}1700000001\n";
        let lanes = parse_rows(out);
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0].seats, vec!["seat-one".to_string(), "seat-two".to_string()]);
        assert_eq!(lanes[1].seats, Vec::<String>::new());
        assert_eq!(lanes[1].epoch, 1700000001.0);
    }

    #[test]
    fn merges_read_clean_against_the_trunks_own_tree() {
        let out = "1\u{0}aaa\u{0}\u{0}0\u{0}bbb\u{0}x.rs\u{0}y.rs\u{0}\u{0}1\u{0}ccc\u{0}\u{0}";
        let merges = parse_merges(out);
        assert_eq!(merges, vec![(true, "aaa".into()), (false, "bbb".into()), (true, "ccc".into())]);
    }

    #[test]
    fn a_word_that_starts_with_a_dash_is_not_handed_to_git() {
        assert_eq!(unusable("/repo", &["--merged=main"]), Some("--merged=main may not start with '-'".to_string()));
        assert_eq!(unusable("relative", &["main"]), Some("relative is not an absolute path".to_string()));
        assert_eq!(unusable("/repo", &["main"]), None);
    }
}