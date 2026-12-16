//! `fleet land on-main TIP --commit SHA --files A,B [--because TEXT] [--withdraw]` (gen3 land/conflict_delivery.py on_main):
//! one latch row stating, with evidence, that a delivered conflict's lane content is on main by another path, or withdrawing
//! an earlier statement. It lands nothing and sends nothing: the row is the evidence, read by duty 5's conflict source as a
//! discharge only when it checks out. A statement that names no commit or no file is refused before it is written.
//!
//! THE ROW KEEPS ITS OWN PROOF (gen3 R25): the commit's ancestry is proved here against the trunk the land and the keeper
//! judge against (revert.rs trunk_ref, fetched first), and `proved {commit, ref, tip, at}` goes into the row, the commit
//! as its full object ID. A commit the trunk does not carry is refused before anything is written.

use super::conflict::{append_locked, latch_lock, rows_of};
use super::revert::{fetch, split_ref, trunk_ref};
use super::{git, now, project_root, Answer, Lander, RC_OK, RC_USAGE};
use serde_json::{json, Value};
use std::path::Path;

/// One `fleet land on-main` as the service reads it.
pub struct OnMain<'a> {
    pub where_: &'a Path,
    pub tip: Option<&'a str>,
    pub commit: Option<&'a str>,
    pub files: Option<&'a str>,
    pub because: Option<&'a str>,
    pub withdraw: bool,
    pub json: bool,
    /// The proved caller (gen3 read FLEET_CHAT_NAME): the statement's `by`.
    pub seat: Option<&'a str>,
}

const RC_FAILED: i32 = 1;

fn short(s: &str) -> String { s.chars().take(12).collect() }

impl Lander {
    /// gen3 conflict_delivery.on_main: its lines, its --json row, and 0 when the row was written, 1 when nothing could be,
    /// 2 for an incomplete statement.
    pub fn on_main_statement(&self, req: &OnMain<'_>) -> Answer {
        let mut out = Answer::default();
        let (rc, row) = self.state_on_main(req, &mut out.notes);
        if req.json {
            out.lines.push(fleetd_infra::pyjson::dumps_value(&row, None, true));
        }
        if rc != RC_OK {
            out.notes.push(super::announce_exit(rc, "fleet land"));
        }
        out.rc = rc;
        out
    }

    fn state_on_main(&self, req: &OnMain<'_>, say: &mut Vec<String>) -> (i32, Value) {
        let mut out = json!({"tip": req.tip, "commit": req.commit, "files": [], "withdrawn": req.withdraw});
        let fail = |mut out: Value, rc: i32, why: String| { out["why"] = json!(why); (rc, out) };
        let fail_unwritten = |out: Value, say: &mut Vec<String>, why: String| {
            say.push(format!("on-main: {why}; nothing was written"));
            fail(out, RC_FAILED, why)
        };
        let Some(tip) = req.tip.filter(|t| !t.is_empty()) else {
            say.push("on-main: name the delivered conflict's tip (the sha the land's DM named)".into());
            return fail(out, RC_USAGE, "no tip named".into());
        };
        let files: Vec<String> = req.files.unwrap_or("").split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned).collect();
        out["files"] = json!(files);
        let (because, commit) = (req.because.map_or("", str::trim), req.commit.map_or("", str::trim));
        let usage_err = if req.withdraw && because.is_empty() {
            Some(("on-main --withdraw: say why the evidence was wrong (--because TEXT)", "no reason given for the withdrawal"))
        } else if !req.withdraw && commit.is_empty() {
            Some(("on-main: name the commit on main that carries the lane's content (--commit SHA)", "no commit named"))
        } else if !req.withdraw && files.is_empty() {
            Some(("on-main: name the files the commit carries (--files A,B)", "no file named"))
        } else {
            None
        };
        if let Some((note, why)) = usage_err {
            say.push(note.into());
            return fail(out, RC_USAGE, why.into());
        }
        let root = project_root(req.where_);
        let latch = self.latch(&root);
        out["by"] = json!(req.seat);
        // One lock over the read of the delivery and the statement's row, as every latch writer takes it.
        let _guard = match latch_lock(&latch, self.settings().git_timeout) {
            Ok(g) => g,
            Err(why) => return fail_unwritten(out, say, format!("the delivery latch does not read ({why})")),
        };
        let (identity, lane) = match delivery_custody(&latch, tip) {
            Ok(found) => found,
            Err(why) => return fail_unwritten(out, say, why),
        };
        let mut row = json!({"identity": identity, "lane": lane, "spelled": lane, "tip": tip, "by": req.seat, "ts": now()});
        if req.withdraw {
            row["on_main_withdrawn"] = json!(because);
        } else {
            // The proof is made only once the duty is known to exist: a tip with no delivery row is refused above.
            let proved = match self.prove_on_trunk(&root, commit) {
                Ok(p) => p,
                Err(why) => return fail_unwritten(out, say, why),
            };
            // The row and its receipt name ONE commit: the full object ID the proof was made for.
            let full = proved["commit"].clone();
            out["commit"] = full.clone();
            out["proved"] = proved.clone();
            row["on_main"] = json!({"commit": full, "files": files, "by": req.seat, "proved": proved});
        }
        if let Err(e) = append_locked(&latch, &row) {
            say.push(format!("on-main: the latch did not write ({e}); nothing was recorded"));
            return fail(out, RC_FAILED, format!("the latch did not write: {e}"));
        }
        out["lane"] = json!(lane);
        say.push(format!(
            "on-main: {} {} for {lane} ({})",
            if req.withdraw { "withdrew the statement" } else { "stated the content is on main" },
            short(tip),
            if files.is_empty() { "no file".to_owned() } else { files.join(", ") }
        ));
        (RC_OK, out)
    }

    /// gen3 _prove_on_trunk: `{commit, ref, tip, at}` for the trunk that carries `commit` (its full object ID), the trunk
    /// ref fetched first, or why the checkout cannot prove it.
    fn prove_on_trunk(&self, root: &Path, commit: &str) -> Result<Value, String> {
        let s = self.settings();
        let reference = trunk_ref(root, s.git_timeout).map_err(|e| format!("the trunk this checkout lands to does not read ({e})"))?;
        if let (Some(remote), branch) = split_ref(&reference) {
            fetch(root, remote, branch, &reference, s.push_timeout)
                .map_err(|e| format!("the trunk ref {reference} could not be fetched ({e})"))?;
        }
        let read = |spec: String| {
            let ran = git::run(root, &["rev-parse", "--verify", "-q", &spec], s.git_timeout, &[]);
            let got = git::py_strip(&ran.out).to_owned();
            (ran.ok() && !got.is_empty()).then_some(got)
        };
        let full = read(format!("{commit}^{{commit}}"))
            .ok_or_else(|| format!("{} does not resolve to a commit in {}", short(commit), root.display()))?;
        let tip = read(format!("{reference}^{{commit}}"))
            .ok_or_else(|| format!("the trunk ref {reference} does not resolve in {}", root.display()))?;
        match git::run(root, &["merge-base", "--is-ancestor", &full, &tip], s.git_timeout, &[]).code {
            0 => Ok(json!({"commit": full, "ref": reference, "tip": tip, "at": now()})),
            1 => Err(format!("{} is not on {reference} ({}): the statement would discharge nothing, so nothing was written", short(&full), short(&tip))),
            _ => Err(format!("git could not judge whether {} is on {reference} ({})", short(&full), short(&tip))),
        }
    }
}

/// gen3 _delivery_custody: (identity, lane) of the DELIVERY row for `tip`, so the statement is kept under the ref the duty
/// is held under. No delivery row, or rows under two refs, is refused: it would discharge nothing, or the wrong duty.
fn delivery_custody(latch: &Path, tip: &str) -> Result<(String, String), String> {
    let rows = rows_of(latch).map_err(|why| format!("the delivery latch does not read ({why})"))?;
    let mut found = std::collections::BTreeMap::new();
    for row in &rows {
        if row.get("tip").and_then(Value::as_str) != Some(tip)
            || ["closed", "on_main", "on_main_withdrawn"].iter().any(|k| fleetd_infra::json::truthy_opt(row.get(*k)))
        {
            continue;
        }
        let non_empty = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        if let Some(key) = non_empty("identity").or_else(|| non_empty("lane")) {
            found.insert(key.to_owned(), non_empty("lane").unwrap_or(key).to_owned());
        }
    }
    match found.len() {
        0 => Err(format!("no delivery row for tip {} on the latch: there is no duty to state anything about", short(tip))),
        1 => Ok(found.into_iter().next().unwrap()),
        n => Err(format!("tip {} was delivered under {n} refs ({}): name the lane, not the tip", short(tip), found.keys().cloned().collect::<Vec<_>>().join(", "))),
    }
}
