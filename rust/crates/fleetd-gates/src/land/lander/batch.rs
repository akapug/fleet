//! `fleet land batch TIP|PATCH... [--apply] [--json] [--repo DIR]`: several READY tips (a lane, a branch, a sha) or patch
//! files landed as ONE change (gen3 land/lander.py `land_batch`, land/pushtrain.py `board_batch`, `convoy`, `compose`, `drive`).
//!
//! Each member passes the gates its own land would before it rides: it names a commit, repeats no earlier member's tip, and
//! carries a commit the trunk lacks. Without --apply the members are composed on the trunk tip, one --no-ff merge each in
//! order, and each is said to ride or not (a member that does not merge with the ones before it does not). With --apply
//! the members board their destination's line, each under its own attempt (so `fleet land withdraw` takes one out while it
//! waits), take the station's turn together, compose on the trunk tip read under it, and land that one commit through the
//! land's own push (one gate, the push's pre-push hook, on the union). A refusal is attributed as gen3's convoy attributes
//! it: a member the failure names (by full tip, changed path or changed `.py` module) rides alone first, and the
//! others compose again; a failure naming none splits the batch in halves, each riding again, so a red costs only its own
//! member. A gate that never reached a node judges nobody. A train the rung's budget cut (refused:budget) is no member's
//! fault: it leaves its members unjudged and unblamed and ends, the halving it names being the next land's width, never a
//! second ride in this hold (THE WIDTH IS THE QUEUE, gen3 land/pushtrain.py NO_FAULT and `apart()`). One line
//! per member; exit 0 when every member is on main (or would ride), else 1.
//!
//! Composition writes no worktree: each merge is git's merge tree committed with the merge's own parents and message
//! (`Lander::merge_commit`), so the commits are the ones gen3's room wrote, and the push runs from the caller's checkout. A
//! repository whose proof is its trusted gate (land.gate_cmd) proves each member on its own through it before boarding, as
//! gen3's board_batch produce did, and its composed head again before the push (`prove_alone`, `train_land`). gen3's rung
//! proofs per member, its receipts, lookahead, budget and the lease, reach.json and conflict-streak steps are not here
//! (ledger/divergences.jsonl land-gate-once, land-batch-one-train).

use super::{
    announce_exit, checkout_root, git, land_row, normpath, now, pinned_push, project_root, provenance, random16,
    realpath, repogate, resolve_push_url, resolve_tip, runs_tests, station_key, trunk_of, width, Answer, End, Lander, Pushing,
    Station, Stop, Ticket, Waiter, RC_OK, RC_REFUSED,
};
use super::exact_descends as exact_ancestor;
use git::{short, Repo};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

const SPELLING: &str = "fleet land batch";

/// One pre-classified batch member for served requests: classified and read once before destination work,
/// so `Lander::batch` never re-classifies raw user strings against `cwd` or re-opens patch paths on disk.
#[derive(Clone, Debug)]
pub enum BatchMember {
    /// A git ref/lane/commit token; never re-classified as a filesystem path.
    Ref(String),
    /// An authorized regular patch file whose bytes were already read under path confinement.
    Patch { token: String, name: String, bytes: Vec<u8> },
}

/// One batch asked of the service.
pub struct Batch<'a> {
    /// The caller's working directory: used to classify raw `tokens` when `checked` is `None` (local CLI).
    pub cwd: &'a Path,
    /// The checkout the batch lands from (--repo DIR, else the caller's working directory).
    pub where_: &'a Path,
    pub tokens: &'a [String],
    /// Pre-classified members for served calls; when `Some`, consumed directly without re-reading `cwd`.
    pub checked: Option<&'a [BatchMember]>,
    pub apply: bool,
    pub json: bool,
    pub seat: Option<&'a str>,
}

/// One member: how it was named, what it resolved to, and its answer.
#[derive(Clone, Debug, Default)]
struct Member {
    token: String,
    lane: String,
    tip: String,
    /// The ref the member boarded under (the full ref, else commit:<tip>): a landed train closes its conflict delivery
    /// under this, never a name resolved again after the train.
    identity: String,
    attempt: String,
    /// dropped, would ride, would not ride, landed, refused, withdrawn or unjudged; None while it is still to ride.
    state: Option<&'static str>,
    stage: Option<String>,
    why: Option<String>,
    head: Option<String>,
    failing: Vec<String>,
    /// A solo gate did not qualify this tip, so another rider cannot introduce it either.
    solo_gate_excluded: bool,
}

impl Member {
    fn answer(&mut self, state: &'static str, stage: Option<&str>, why: impl Into<String>) {
        self.state = Some(state);
        self.stage = stage.map(str::to_owned);
        self.why = Some(why.into());
    }

    fn landed(&mut self, head: &str) {
        self.state = Some("landed");
        self.head = Some(head.to_owned());
        self.why = None;
    }
}

/// The destination one batch lands on.
struct Dest {
    where_: PathBuf,
    root: PathBuf,
    repo: std::sync::Arc<Repo>,
    remote: String,
    branch: String,
    url: String,
}

impl Lander {
    /// One batch (gen3 land/lander.py `land_batch`): its lines, its --json summary and exit code.
    pub fn batch(&self, req: &Batch<'_>) -> Answer {
        let mut out = Answer::default();
        let where_ = normpath(req.where_);
        let root = project_root(&where_);
        let mut summary = Map::new();
        for (k, v) in [
            ("kind", json!("batch")),
            ("ts", json!(now())),
            ("repo", json!(root.to_string_lossy())),
            ("apply", json!(req.apply)),
            ("members", json!([])),
        ] {
            summary.insert(k.into(), v);
        }
        let rc = self.batch_run(req, &where_, &root, &mut summary, &mut out);
        if req.json {
            out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(summary), None, true));
        }
        out.rc = rc;
        if rc != RC_OK {
            out.notes.push(announce_exit(rc, "fleet land"));
        }
        out
    }

    fn batch_run(&self, req: &Batch<'_>, where_: &Path, root: &Path, summary: &mut Map<String, Value>, out: &mut Answer) -> i32 {
        let destination = (|| -> Result<(String, String, String, String), Stop> {
            self.refuse_own_driver(where_, None)?;
            let (remote, branch) = trunk_of(where_).map_err(|why| Stop::new("remote", why))?;
            // A train pushes its composed head to the trunk itself; a github_pr project's trunk moves only by its pull
            // requests' merges (lander/github_pr.rs), one lane at a time.
            let top = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
            match super::github_pr::config(&top, self.fleet_home(), self.fab_home()) {
                Ok(None) => {}
                Ok(Some(g)) => {
                    return Err(Stop::new("remote", format!(
                        "project {} lands by pull request ({} {}): a batch would push {remote}/{branch} itself, so land each lane with fleet land --apply",
                        g.project,
                        super::github_pr::KIND_KEY,
                        super::github_pr::GITHUB_PR
                    )))
                }
                Err(why) => return Err(Stop::new("remote", format!("{} UNREADABLE: {why}", super::github_pr::KIND_KEY))),
            }
            let url = resolve_push_url(where_, &remote, &branch, self.settings().git_timeout)?;
            let base = self.destination_head(where_, &remote, &branch, &url, &mut out.notes)?;
            Ok((remote, branch, url, base))
        })();
        let (remote, branch, url, base) = match destination {
            Ok(d) => d,
            Err(stop) => {
                out.notes.push(format!("{SPELLING}: REFUSED at {} — {}", stop.stage, stop.why));
                summary.insert("outcome".into(), json!(format!("refused:{}", stop.stage)));
                summary.insert("why".into(), json!(stop.why));
                return RC_REFUSED;
            }
        };
        summary.insert("base".into(), json!(base));
        let dest = Dest {
            where_: where_.to_owned(),
            root: root.to_owned(),
            repo: self.repo(&checkout_root(where_).unwrap_or_else(|| where_.to_owned())),
            remote,
            branch,
            url,
        };
        let mut members = self.members(req, &dest, &base);
        let riders: Vec<usize> = (0..members.len()).filter(|&i| members[i].state.is_none()).collect();
        if riders.is_empty() {
            summary.insert("outcome".into(), json!("refused:lane"));
        } else if !req.apply {
            match self.compose(&dest, &base, &mut members, &riders, req.seat, false, &mut out.notes) {
                Ok(Composed { members: composed, .. }) => {
                    for &i in &riders {
                        if composed.contains(&i) {
                            members[i].state = Some("would ride");
                        } else {
                            let why = format!("it does not compose on {} with the members before it", short(&base));
                            members[i].answer("would not ride", None, why);
                        }
                    }
                }
                Err(stop) => {
                    for &i in &riders {
                        members[i].answer("would not ride", Some(stop.stage), stop.why.clone());
                    }
                }
            }
            summary.insert("outcome".into(), json!("dry-run"));
        } else {
            self.board_batch(&dest, &mut members, &riders, req.seat, &mut out.notes);
            summary.insert("outcome".into(), json!("batch"));
        }
        let mut heads = Vec::new();
        let mut rows = Vec::new();
        for m in &members {
            let tip = if m.tip.is_empty() { "-" } else { short(&m.tip) };
            match m.state {
                Some("landed") => {
                    let head = m.head.clone().unwrap_or_default();
                    out.notes.push(format!("{SPELLING}: LANDED {} {tip} in {}", m.lane, short(&head)));
                    heads.push(head);
                }
                Some(state @ ("would ride" | "would not ride")) => out.notes.push(format!(
                    "{SPELLING}: dry run: {} {tip} {}{}",
                    m.lane,
                    state.to_uppercase(),
                    m.why.as_ref().map(|w| format!(": {w}")).unwrap_or_default()
                )),
                state => {
                    let why: String = m.why.clone().unwrap_or_else(|| "no reason".into()).chars().take(600).collect();
                    out.notes.push(format!(
                        "{SPELLING}: {} {} {tip}: {why}{}",
                        if state == Some("dropped") { "DROPPED" } else { "NOT LANDED" },
                        m.lane,
                        if m.failing.is_empty() { String::new() } else { format!("; failing: {}", m.failing.join(" ")) }
                    ));
                }
            }
            let mut row = Map::new();
            row.insert("token".into(), json!(m.token));
            row.insert("lane".into(), json!(m.lane));
            if !m.tip.is_empty() {
                row.insert("tip".into(), json!(m.tip));
            }
            row.insert("state".into(), json!(m.state.unwrap_or("unjudged")));
            row.insert("why".into(), json!(m.why));
            if let Some(stage) = &m.stage {
                row.insert("stage".into(), json!(stage));
            }
            if let Some(head) = &m.head {
                row.insert("head".into(), json!(head));
            }
            if !m.failing.is_empty() {
                row.insert("failing".into(), json!(m.failing));
            }
            rows.push(Value::Object(row));
        }
        summary.insert("members".into(), Value::Array(rows));
        let mut landed: Vec<String> = heads.clone();
        landed.sort();
        landed.dedup();
        if req.apply && !riders.is_empty() {
            out.notes.push(format!(
                "{SPELLING}: {} member(s) in, {} landed as {} change(s) on {}/{}{}",
                members.len(),
                heads.len(),
                landed.len(),
                dest.remote,
                dest.branch,
                if landed.is_empty() {
                    String::new()
                } else {
                    format!(": {}", landed.iter().map(|h| short(h)).collect::<Vec<_>>().join(", "))
                }
            ));
        }
        summary.insert("heads".into(), json!(landed));
        let every = members.iter().all(|m| matches!(m.state, Some("landed" | "would ride")));
        if every && !members.is_empty() { RC_OK } else { RC_REFUSED }
    }

    /// Each token read as a member (gen3 land_batch's loop): a file is a patch member committed on the trunk tip; anything
    /// else resolves as a land's lane does. Served requests pass pre-classified `req.checked` so classification and file
    /// reads happen once before destination work; local CLI (`req.checked == None`) classifies raw `req.tokens` against `req.cwd`.
    /// A member that names nothing, repeats an earlier tip, or carries no commit the trunk lacks is dropped, naming why.
    fn members(&self, req: &Batch<'_>, dest: &Dest, base: &str) -> Vec<Member> {
        let s = self.settings();
        let mut members: Vec<Member> = Vec::new();
        let mut push_member = |token: String, lane: String, got: Result<(String, String), String>| {
            let attempt = format!("{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&random16()));
            let mut m = Member { token, lane, attempt, ..Member::default() };
            match got {
                Err(why) => m.answer("dropped", Some("lane"), why),
                Ok((tip, identity)) => {
                    m.tip = tip;
                    m.identity = identity;
                    if members.iter().any(|e| e.tip == m.tip) {
                        m.answer("dropped", Some("lane"), "the same tip as an earlier member");
                    } else if dest.repo.ahead(base, &m.tip, s.walk_max).is_ok_and(|n| n == 0) {
                        let why = format!(
                            "it carries no commits of its own: {} is {} or behind it",
                            short(&m.tip),
                            short(base)
                        );
                        m.answer("dropped", Some("lane"), why);
                    }
                }
            }
            members.push(m);
        };
        match req.checked {
            Some(checked) => {
                for (n, item) in checked.iter().enumerate() {
                    match item {
                        BatchMember::Patch { token, name, bytes } => {
                            let got = self.patch_member_bytes(dest, base, name, bytes, n, req.seat)
                                .map(|tip| (tip.clone(), format!("commit:{tip}")));
                            push_member(token.clone(), format!("patch:{name}"), got);
                        }
                        BatchMember::Ref(token) => {
                            let got = resolve_tip(&dest.root, token, s.git_timeout);
                            push_member(token.clone(), token.clone(), got);
                        }
                    }
                }
            }
            None => {
                for (n, token) in req.tokens.iter().enumerate() {
                    let path = normpath(&req.cwd.join(token));
                    if path.is_file() {
                        let lane = format!("patch:{}", path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
                        let got = self.patch_member(dest, base, &path, n, req.seat)
                            .map(|tip| (tip.clone(), format!("commit:{tip}")));
                        push_member(token.clone(), lane, got);
                    } else {
                        let got = resolve_tip(&dest.root, token, s.git_timeout);
                        push_member(token.clone(), token.clone(), got);
                    }
                }
            }
        }
        members
    }

    /// Local CLI patch reader: opens `path` once without following a final link and delegates to `patch_member_bytes`.
    fn patch_member(&self, dest: &Dest, base: &str, path: &Path, n: usize, seat: Option<&str>) -> Result<String, String> {
        let mut bytes = Vec::new();
        // The patch file read through its last component, never a link, and only a regular file (a FIFO cannot hang it).
        let mut f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true)
            .and_then(|f| if f.metadata()?.is_file() { Ok(f) } else { Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file")) })
            .map_err(|e| format!("{}: {e}", path.display()))?;
        std::io::Read::read_to_end(&mut f, &mut bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        self.patch_member_bytes(dest, base, &name, &bytes, n, seat)
    }

    /// gen3 land/lander.py _batch_patch: the patch bytes committed on `base` in a room of the checkout's peek area, the room
    /// let go (the commit stays in the shared object store). A `git format-patch` mailbox keeps its own author, date and
    /// message (`git am`); a plain diff is applied and committed as `land batch: <name>`. Consumes already-read bytes on
    /// stdin so git never re-opens a user-supplied path. Nothing is written to a branch.
    fn patch_member_bytes(&self, dest: &Dest, base: &str, name: &str, bytes: &[u8], n: usize, seat: Option<&str>) -> Result<String, String> {
        let s = self.settings();
        let real = realpath(&dest.root);
        let room = PathBuf::from(format!("{}-wt", real.to_string_lossy().trim_end_matches('/')))
            .join("peeks")
            .join(format!("batch-patch-{n}-{}", fleetd_infra::crypto::hex_encode(&random16())));
        let made = (|| -> Result<String, String> {
            if let Some(parent) = room.parent() {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let room_s = room.to_string_lossy().into_owned();
            let added = git::run(&dest.root, &["worktree", "add", "-q", "--detach", &room_s, base], s.git_timeout, &[]);
            if !added.ok() {
                return Err(format!("its room did not check {} out: {}", short(base), added.said(s.said_chars)));
            }
            let mailbox = bytes.starts_with(b"From ");
            let identity = super::commit_identity(&room, seat, s.git_timeout);
            let env: Vec<(&str, &str)> = identity.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let ran = if mailbox {
                let ran = git::run_input(&room, &["am", "-q", "--keep-cr"], s.git_timeout, &env, Some(bytes));
                if !ran.ok() {
                    git::run(&room, &["am", "--abort"], s.git_timeout, &[]);
                }
                ran
            } else {
                let ran = git::run_input(&room, &["apply", "--index", "--whitespace=nowarn"], s.git_timeout, &[], Some(bytes));
                if ran.ok() {
                    git::run(&room, &["commit", "-q", "-m", &format!("land batch: {name}")], s.git_timeout, &env)
                } else {
                    ran
                }
            };
            if !ran.ok() {
                return Err(format!("it does not apply to {}: {}", short(base), ran.said(s.said_chars)));
            }
            let head = git::run(&room, &["rev-parse", "HEAD"], s.git_timeout, &[]);
            let tip = git::py_strip(&head.out).to_owned();
            if !head.ok() || !git::is_oid(&tip) {
                return Err(format!("git rev-parse HEAD failed: {}", head.said(s.said_chars)));
            }
            if tip == base {
                return Err(format!("it changes nothing on {}", short(base)));
            }
            Ok(tip)
        })();
        let room_s = room.to_string_lossy().into_owned();
        git::run(&dest.root, &["worktree", "remove", "--force", &room_s], s.git_timeout, &[]);
        if room.exists() {
            let _ = std::fs::remove_dir_all(&room);
        }
        git::run(&dest.root, &["worktree", "prune"], s.git_timeout, &[]);
        made
    }

    /// gen3 land/pushtrain.py compose: the members merged on `base` in order, one --no-ff merge each, its message naming the
    /// member and its authors' sessions and models. A member that does not merge leaves its place to the next. With `judge`
    /// (a train that lands), a member that cannot ride is answered: already under `base` is landed there, held history is
    /// refused, a conflict with the trunk itself is refused, a conflict with the members before it is dropped. Without (a dry
    /// run), each is only left out.
    #[allow(clippy::too_many_arguments)]
    fn compose(
        &self,
        dest: &Dest,
        base: &str,
        members: &mut [Member],
        riders: &[usize],
        seat: Option<&str>,
        judge: bool,
        say: &mut Vec<String>,
    ) -> Result<Composed, Stop> {
        let s = self.settings();
        let (remote, branch) = (&dest.remote, &dest.branch);
        let mut head = base.to_owned();
        let mut composed: Vec<usize> = Vec::new();
        let mut prefixes: Vec<String> = Vec::new();
        let mut deferred: Vec<usize> = Vec::new();
        for &i in riders {
            let tip = members[i].tip.clone();
            if exact_ancestor(&dest.where_, &tip, base, s.git_timeout) == Some(true) {
                if judge {
                    members[i].landed(base);
                }
                continue;
            }
            let (held, _) = self.held(&dest.repo, &tip, base, remote);
            if let Some(why) = held {
                if judge {
                    members[i].answer("refused", Some("held"), why);
                }
                continue;
            }
            let mut tips = vec![tip.as_str()];
            if !composed.is_empty() {
                tips.push(head.as_str());
            }
            let message =
                format!("Merge {} into land train on {remote}/{branch}\n\n{}", members[i].lane, provenance(&dest.repo, &tips, seat));
            match self.merge_commit(&dest.repo, &dest.where_, &head, &tip, &head, &message, seat)? {
                Ok(merged) => {
                    head = merged;
                    composed.push(i);
                    prefixes.push(head.clone());
                }
                Err(files) => {
                    let files = files.join(", ");
                    if composed.is_empty() && judge {
                        members[i].answer("refused", Some("compose"), format!("merging {remote}/{branch} conflicts: {files}"));
                        continue;
                    }
                    say.push(format!(
                        "land train: {} conflicts with {} ({files}); it waits for the next train",
                        members[i].lane,
                        if composed.is_empty() { "the train ahead" } else { "an earlier member" }
                    ));
                    // Deferred, never answered here: the earlier member it conflicts with may yet leave the train (red,
                    // withdrawn), and then this one composes again on the trunk (Codex's HOLD on 414112eb, row cbbebe4e).
                    deferred.push(i);
                }
            }
        }
        Ok(Composed { head, members: composed, prefixes, deferred })
    }

    /// gen3 land/pushtrain.py board_batch and convoy: the members board the destination's line, each under its own attempt,
    /// take its turn together, and land as one train composed on the trunk tip read under the turn. A refusal is attributed
    /// (`blame`): a named member rides alone and the others compose again; a refusal naming none rides its members as their
    /// own trains (`drive`). A member withdrawn while it waited rides nothing.
    fn board_batch(&self, dest: &Dest, members: &mut [Member], riders: &[usize], seat: Option<&str>, say: &mut Vec<String>) {
        let station = self.station(&station_key(&dest.where_, &dest.url, &dest.branch));
        let waiters = riders
            .iter()
            .map(|&i| Waiter { attempt: members[i].attempt.clone(), tip: members[i].tip.clone(), lane: members[i].lane.clone() })
            .collect();
        let (ride, pulled) = Ticket::submit_all(&station, waiters).board_all();
        let mine = ride.ticket.attempts.clone();
        let mut withdrawn: Vec<(String, String)> = Vec::new();
        for (attempt, why) in pulled {
            if let Some(m) = members.iter_mut().find(|m| m.attempt == attempt) {
                m.answer("withdrawn", None, format!("its ticket was withdrawn from the queue, so no train carries it: {why}"));
                withdrawn.push((m.lane.clone(), m.tip.clone()));
            }
        }
        let batch: Vec<String> = riders.iter().map(|&i| members[i].lane.clone()).collect();
        let train = Train { dest, station: &station, mine: &mine, seat, batch: &batch };
        let s = self.settings();
        let mut pending: Vec<usize> = riders.iter().copied().filter(|&i| members[i].state.is_none()).collect();
        let mut moves = 0;
        while !pending.is_empty() {
            let base = match self.destination_head(&dest.where_, &dest.remote, &dest.branch, &dest.url, say) {
                Ok(b) => b,
                Err(stop) => {
                    unjudged(members, &pending, &stop.why);
                    break;
                }
            };
            // A withdrawn member's commits ride no train of this batch: a member whose tip holds a withdrawn tip the trunk
            // lacks (a lane stacked on it) would carry that change in its merge, so it waits for a land of its own.
            for &i in &pending {
                // Custody reads EXACT ancestry (git merge-base --is-ancestor), never the time-pruned walk, which misses a
                // withdrawn tip behind an older intermediate commit; a git that judged nothing counts as carried.
                let carried = withdrawn.iter().find(|(_, w)| {
                    may_introduce(&dest.where_, &base, &members[i].tip, w, s.git_timeout)
                });
                if let Some((lane, w)) = carried {
                    let why = format!(
                        "it carries {lane} {}, whose ticket was withdrawn; a withdrawn change rides no train of this batch, so this member waits for a land of its own",
                        short(w)
                    );
                    members[i].answer("unjudged", Some("withdrawn"), why);
                }
            }
            pending.retain(|&i| members[i].state.is_none());
            if pending.is_empty() {
                break;
            }
            // A budget-halved width the last driver persisted caps THIS train (DECISIONS 12-05, front's measured gap: gen3's
            // `apart` pairing carried no width, so a fresh driver composed every queued ticket; tonight 27->39->47). Read from
            // disk, so it survives into a fresh driver; it stands only while fresh and its base is still on this trunk's path.
            let held = self.held_width(&dest.root, &base, |b, h| dest.repo.is_ancestor(b, h, s.walk_max, s.clock_skew).unwrap_or(false));
            let (riding, held_back): (Vec<usize>, Vec<usize>) = match held.as_ref() {
                Some(h) if pending.len() > h.width => {
                    say.push(format!("{SPELLING}: {}", width::say_held(h)));
                    say.push(format!("{SPELLING}: {} member(s) wait for the next train at the held width", pending.len() - h.width));
                    (pending[..h.width].to_vec(), pending[h.width..].to_vec())
                }
                _ => (pending.clone(), Vec::new()),
            };
            // gen3 board_batch's produce: a repository whose proof is its trusted land.gate_cmd proves every member on its own
            // first (its merge onto the trunk tip, through the pinned gate), and a member its gate refuses is dropped before
            // the train composes; the composed head is proved again before its push (train_land).
            if let Err(why) = self.prove_alone(dest, &base, members, &riding, seat, say) {
                unjudged(members, &pending, &why);
                break;
            }
            // A green member cannot introduce a different member's unproved tip. Check after all solo proofs, including
            // exclusions and red drops from prior trains in this batch. Unknown ancestry is not proof of absence.
            hold_carriers(&dest.where_, &base, members, &riding, s.git_timeout);
            let riding: Vec<_> = riding.into_iter().filter(|&i| members[i].state.is_none()).collect();
            if riding.is_empty() {
                pending = still(members, &[], &[], &held_back);
                continue;
            }
            let Composed { head, members: composed, prefixes, deferred } = match self.compose(dest, &base, members, &riding, seat, true, say) {
                Ok(c) => c,
                Err(stop) => {
                    unjudged(members, &pending, &format!("the batch did not compose: {}", stop.why));
                    break;
                }
            };
            if composed.is_empty() {
                break;
            }
            let row = self.ride(&train, &base, &head, members, &composed, say);
            let ridden = judge(&row, &base, &head);
            let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("").to_owned();
            let waits = |why: &str| format!("it conflicts with an earlier member of this batch, whose train was not judged ({why}); it waits for the next train");
            let why = match &ridden.verdict {
                Verdict::Green => {
                    for &i in &composed {
                        members[i].landed(&ridden.head);
                    }
                    // The train this width capped landed green: gen3 d999f995edb7's regrow — a landing at least the held
                    // width wide grows it by land.run.train_budget_regrow (0 lifts it); a narrower landing proves nothing
                    // of the cap and leaves it (lander/width.rs release_width).
                    if let Some(h) = held.as_ref() {
                        self.release_width(&dest.root, h, composed.len());
                    }
                    pending = still(members, &[], &deferred, &held_back);
                    if !pending.is_empty() {
                        let rest = pending.len();
                        say.push(format!("{SPELLING}: {rest} member(s) compose again on the trunk"));
                    }
                    continue;
                }
                Verdict::Unjudged(why) => {
                    unjudged(members, &composed, &format!("the batch's {why}"));
                    unjudged(members, &deferred, &waits(why));
                    unjudged(members, &held_back, &waits(why));
                    break;
                }
                Verdict::Budget(why) => {
                    // Capacity, no member's fault (gen3 land/pushtrain.py NO_FAULT). THE WIDTH IS THE QUEUE's one bound is
                    // derived: this train's rung outran its budget, so it is halved and the halved width is PERSISTED so the
                    // NEXT driver composes at it (DECISIONS 12-05, front's measured gap). gen3's `apart()` persisted only a
                    // pairing, never a width, so a fresh gen3 driver composed every queued ticket (27->39->47); here the width
                    // lives in train-width.json on disk. This hold ends with every member left unjudged and unblamed (state
                    // "unjudged", the one verdicted() excludes): it rides no half now, the halving being the next train's cap.
                    let capped = self.hold_width(&dest.root, &base, composed.len());
                    say.push(format!(
                        "{SPELLING}: its rung outran its budget at {} lane(s); it is halved — the next train composes at most {capped}, and the hold ends (no member ridden here, none blamed)",
                        composed.len()
                    ));
                    let why = format!("its rung's budget ended before it judged the change (no member's fault, capacity): {why}");
                    unjudged(members, &composed, &why);
                    unjudged(members, &deferred, &waits(&why));
                    unjudged(members, &held_back, &waits(&why));
                    break;
                }
                Verdict::Red(why) => why.clone(),
            };
            let named = if composed.len() > 1 {
                blame(&dest.where_, &base, members, &composed, &row, s.git_timeout)
            } else {
                Some(vec![(composed[0], convicting(&row))])
            };
            let Some(named) = named else {
                match self.reprove(&train, &base, &head, &ridden, members, &composed, &prefixes, &outcome, say) {
                    Reproved::Next(next) => pending = still(members, &next, &deferred, &held_back),
                    Reproved::Moved => {
                        moves += 1;
                        if moves > s.retries {
                            let why = format!(
                                "{}/{} kept moving under the attribution of a refused train ({} time(s); land.fast.trunk_move_retries {}), so no prefix verdict is bound to the trunk",
                                dest.remote, dest.branch, moves, s.retries
                            );
                            unjudged(members, &composed, &why);
                            unjudged(members, &deferred, &why);
                            break;
                        }
                        pending = still(members, &composed, &deferred, &held_back);
                    }
                    Reproved::Stopped => {
                        unjudged(members, &deferred, &waits("a prefix was not judged"));
                        break;
                    }
                }
                continue;
            };
            let mut isolated = Vec::new();
            for (i, failing) in named {
                if composed.len() > 1 {
                    isolated.push(i);
                    say.push(format!(
                        "{SPELLING}: the failure names {}; isolate it through its own land before attribution (a green candidate may land, so this batch may make more than one change)",
                        members[i].lane
                    ));
                    self.drive(&train, members, &[i], say);
                    if members[i].state == Some("dropped") && members[i].failing.is_empty() {
                        let own = members[i].why.clone().unwrap_or_default();
                        members[i].failing = failing.into_iter().filter(|t| own.contains(t.as_str())).collect();
                    }
                } else {
                    members[i].answer("dropped", Some("push"), why.clone());
                    members[i].failing = failing;
                }
            }
            // A member deferred for a conflict waits for a real verdict on the member it conflicts with: an isolated
            // candidate that ended unjudged may still land, so nothing it conflicts with composes past it.
            if isolated.iter().all(|&i| verdicted(&members[i])) {
                pending = still(members, &composed, &deferred, &held_back);
            } else {
                unjudged(members, &deferred, &waits("its isolated candidate was not judged"));
                pending = still(members, &composed, &[], &held_back);
            }
            if !pending.is_empty() {
                say.push(format!(
                    "{SPELLING}: isolated the named candidate(s); the other {} member(s) compose again on the trunk tip",
                    pending.len()
                ));
            }
        }
        unjudged(members, riders, "no verdict was written");
        drop(ride);
    }

    /// gen3 land/pushtrain.py drive and judge, for the members of a refused batch (THE WIDTH IS THE QUEUE): every member
    /// of `list` rides one train, never a hand-set width. A red train of two or more splits in halves, each riding again. A
    /// train the rung's budget cut (refused:budget) is no member's fault: it judges no member, leaves it unjudged and
    /// unblamed, PERSISTS the halved width (lander/width.rs, DECISIONS 12-05) and ends (it rides no half in this hold).
    /// A refused member is dropped with its stage, words and failing tests. A member that conflicted with an earlier one
    /// rides after that train is judged, never dropped for the conflict alone.
    fn drive(&self, train: &Train<'_>, members: &mut [Member], list: &[usize], say: &mut Vec<String>) {
        if list.is_empty() {
            return;
        }
        let dest = train.dest;
        let base = match self.destination_head(&dest.where_, &dest.remote, &dest.branch, &dest.url, say) {
            Ok(b) => b,
            Err(stop) => {
                unjudged(members, list, &stop.why);
                return;
            }
        };
        let s = self.settings();
        // A half of a refused train rides after the other half was judged: a member carrying a tip that half dropped
        // rides no train of this batch.
        hold_carriers(&dest.where_, &base, members, list, s.git_timeout);
        let riding: Vec<usize> = list.iter().copied().filter(|&i| members[i].state.is_none()).collect();
        if riding.is_empty() {
            return;
        }
        let riding = &riding[..];
        // The cap in force at this compose, for the train record (gen3 d999f995edb7: drive records the cap on the train
        // record) and for the regrow a green ride triggers below.
        let held = self.held_width(&dest.root, &base, |b, h| dest.repo.is_ancestor(b, h, s.walk_max, s.clock_skew).unwrap_or(false));
        let Composed { head, members: composed, deferred, .. } = match self.compose(dest, &base, members, riding, train.seat, true, say) {
            Ok(c) => c,
            Err(stop) => {
                unjudged(members, riding, &format!("the train did not compose: {}", stop.why));
                return;
            }
        };
        if composed.is_empty() {
            return;
        }
        let row = self.ride(train, &base, &head, members, &composed, say);
        let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("").to_owned();
        let ridden = judge(&row, &base, &head);
        match ridden.verdict {
            Verdict::Budget(why) => {
                // Capacity, not a member (gen3 land/pushtrain.py NO_FAULT). gen3's `apart()` persisted only a pairing, so a
                // fresh driver composed every queued ticket (measured 27->39->47, DECISIONS 12-05); gen5 persists ceil(N/2) on
                // the station state instead, so the NEXT driver composes at that width. It never rides the halves here
                // ("splitting would only queue each half for the same nodes in turn"). This train leaves every member
                // unjudged and unblamed (state "unjudged", the one verdicted() excludes): the halving is the next land's
                // width, not this hold's second ride.
                if composed.len() > 1 {
                    let capped = self.hold_width(&dest.root, &base, composed.len());
                    say.push(format!(
                        "land train: its rung outran its budget at {} lane(s); the next train carries at most {capped}, no member blamed ({outcome}: {why})",
                        composed.len()
                    ));
                }
                unjudged(members, &composed, &format!("its rung's budget ended before it judged the change, no member's fault (capacity): {why}"));
            }
            Verdict::Green => {
                for &i in &composed {
                    members[i].landed(&ridden.head);
                }
                // gen3 d999f995edb7's regrow: a landing at least the held width wide grows it; a narrower one leaves it.
                if let Some(h) = held.as_ref() {
                    self.release_width(&dest.root, h, composed.len());
                }
            }
            Verdict::Unjudged(why) => {
                say.push(format!("land train: its gate did not judge it; {} lane(s) stay unblamed", composed.len()));
                unjudged(members, &composed, &format!("the train's {why}"));
            }
            Verdict::Red(_) if composed.len() > 1 => {
                let half = composed.len().div_ceil(2);
                say.push(format!(
                    "land train: refused at {outcome}; splitting {} lane(s) into {half} and {}",
                    composed.len(),
                    composed.len() - half
                ));
                self.drive(train, members, &composed[..half], say);
                self.drive(train, members, &composed[half..], say);
            }
            Verdict::Red(why) => {
                members[composed[0]].answer("dropped", Some("push"), why);
                members[composed[0]].failing = convicting(&row);
            }
        }
        // A member deferred for a conflict rides only once every member it may conflict with has a real verdict.
        let rest = still(members, &deferred, &[], &[]);
        if composed.iter().all(|&i| verdicted(&members[i])) {
            self.drive(train, members, &rest, say);
        } else {
            unjudged(members, &rest, "it conflicts with an earlier member of this batch, whose train was not judged; it waits for the next train");
        }
    }

    /// A refused train whose failure names no member: every prefix of it short of the whole (the head after its first member,
    /// its first two, ...) is gated at once, each by a dry-run push (`git push --dry-run`: the pre-push hook, the gate, judges
    /// it and no ref moves; gen3 land/pushtrain.py _prove's own form), at most `land.run.batch_proofs` at a time. The first
    /// member whose prefix is red (the last, when every shorter prefix is green, as the whole was red) is dropped, the green
    /// prefix before it lands, and the members after it go back to compose again on the trunk: one red costs the train one
    /// round of gates, never a gate per member (duty 4 row land-train-red-regate; gen3's attribution-first bisect rides the
    /// whole train, then splits only the red union). Every verdict is bound to `base`: when the trunk
    /// is not at `base` before the probes or after them, nothing is attributed and the train composes again (Moved). A prefix
    /// the gate did not judge (no node, a clock, a git failure with no gate verdict) ends the attribution there: the members
    /// from it are left unjudged, unblamed.
    #[allow(clippy::too_many_arguments)]
    fn reprove(
        &self,
        train: &Train<'_>,
        base: &str,
        head: &str,
        ridden: &Judged,
        members: &mut [Member],
        composed: &[usize],
        prefixes: &[String],
        outcome: &str,
        say: &mut Vec<String>,
    ) -> Reproved {
        let n = composed.len();
        let dest = train.dest;
        let Verdict::Red(why) = &ridden.verdict else {
            // Only a Red reaches prefix attribution; a budget-ended train is capacity (`board_batch`'s Budget arm halves
            // it), never a red to bisect.
            unjudged(members, composed, "no red verdict judged its train");
            return Reproved::Stopped;
        };
        let at_base = || self.destination_head(&dest.where_, &dest.remote, &dest.branch, &dest.url, &mut Vec::new()).is_ok_and(|h| h == base);
        // The red is bound to the exact base and head its gate judged: a push that rebound (merged a moved trunk and
        // pushed again) judged another head, so its prefixes composed on `base` attribute nothing.
        if ridden.base != base || ridden.head != head || !at_base() {
            say.push(format!(
                "{SPELLING}: refused at {outcome}, and {}/{} moved off {} since the train composed; its prefixes are not gated on a stale base, the train composes again",
                dest.remote,
                dest.branch,
                short(base)
            ));
            return Reproved::Moved;
        }
        say.push(format!(
            "{SPELLING}: refused at {outcome}, and its failure names no member; its {} shorter prefix(es) are gated at once (land.run.batch_proofs {}), so its first red member is dropped and the green prefix before it lands",
            n - 1,
            self.settings().batch_proofs
        ));
        let verdicts = self.probe(train, &prefixes[..n - 1]);
        if !at_base() {
            say.push(format!(
                "{SPELLING}: {}/{} moved off {} while the prefixes were gated; their verdicts judge that base only, so none is attributed and the train composes again",
                dest.remote,
                dest.branch,
                short(base)
            ));
            return Reproved::Moved;
        }
        let first = verdicts.iter().position(|v| !matches!(v, Verdict::Green)).unwrap_or(n - 1);
        let green = &composed[..first];
        let culprit = composed[first];
        // Attributed while the trunk is still at `base`, before the green prefix's push moves it: every verdict read here
        // judged a head composed on `base`.
        let stopped = match verdicts.get(first) {
            Some(Verdict::Unjudged(said)) => {
                unjudged(members, &composed[first..], &format!("the gate of its train's prefix was not judged: {said}"));
                true
            }
            Some(Verdict::Red(said)) => {
                members[culprit].answer("dropped", Some("push"), said.clone());
                false
            }
            _ => {
                members[culprit].answer("dropped", Some("push"), why.clone());
                false
            }
        };
        if !green.is_empty() {
            let row = self.ride(train, base, &prefixes[first - 1], members, green, say);
            let ridden = judge(&row, base, &prefixes[first - 1]);
            match ridden.verdict {
                Verdict::Green => {
                    for &i in green {
                        members[i].landed(&ridden.head);
                    }
                }
                Verdict::Red(said) | Verdict::Unjudged(said) | Verdict::Budget(said) => {
                    unjudged(members, green, &format!("its prefix's gate was green, and its own land was not: {said}"));
                }
            }
        }
        if stopped {
            return Reproved::Stopped;
        }
        Reproved::Next(composed[first + 1..].to_vec())
    }

    /// Gate each prefix by a dry-run push from the batch's checkout, `land.run.batch_proofs` at once, each with the push's
    /// two clocks and the land's mark. Red is the rung's completed NEW RED verdict (`rung_refusal`) and nothing
    /// else: a stale base git refused, a rung refusal that judged nothing, or any other failure, is Unjudged.
    fn probe(&self, train: &Train<'_>, prefixes: &[String]) -> Vec<Verdict> {
        let s = self.settings();
        let dest = train.dest;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let got: std::sync::Mutex<Vec<Option<Verdict>>> = std::sync::Mutex::new(vec![None; prefixes.len()]);
        std::thread::scope(|scope| {
            for _ in 0..s.batch_proofs.min(prefixes.len()) {
                scope.spawn(|| {
                    git::with_env(&self.git_env, || loop {
                        let k = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let Some(head) = prefixes.get(k) else { break };
                        let refspec = format!("{head}:refs/heads/{}", dest.branch);
                        let queue = s.push_queue.max(s.push_timeout);
                        let ran = pinned_push(
                            &dest.where_,
                            &dest.url,
                            &refspec,
                            &["--dry-run", "--porcelain"],
                            train.seat,
                            false,
                            queue,
                            s.push_timeout,
                        );
                        let verdict = match ran.expired {
                            Some(git::Expired::Queue) => Verdict::Unjudged(format!(
                                "its gate job was not given a node within {} s (land.run.push_queue_s)",
                                queue.as_secs()
                            )),
                            Some(git::Expired::Wall) => {
                                Verdict::Unjudged(format!("its gate ran past {} s (land.run.push_timeout_s)", s.push_timeout.as_secs()))
                            }
                            None if ran.code == 0 => Verdict::Green,
                            None => probe_verdict(&ran.lines, ran.code, head, &dest.branch),
                        };
                        got.lock().unwrap_or_else(|p| p.into_inner())[k] = Some(verdict);
                    });
                });
            }
        });
        got.into_inner()
            .unwrap_or_else(|p| p.into_inner())
            .into_iter()
            .map(|v| v.unwrap_or_else(|| Verdict::Unjudged("no gate ran".into())))
            .collect()
    }

    /// gen3 land/pushtrain.py ride over land/lander.py land: the composed head landed through the land's own path, as a land of
    /// its own (lane `train/<base>-<pid>`) with its own record. -> the land record's row.
    fn ride(&self, train: &Train<'_>, base: &str, head: &str, members: &[Member], composed: &[usize], say: &mut Vec<String>) -> Map<String, Value> {
        let dest = train.dest;
        // gen3 d999f995edb7: the record names the width cap in force when it composed (null: the width is the queue).
        // Read again here so every ride — a batch's, a driven subset's, a green prefix's — names it the same way.
        let s = self.settings();
        let held = self.held_width(&dest.root, base, |b, h| dest.repo.is_ancestor(b, h, s.walk_max, s.clock_skew).unwrap_or(false));
        let lanes: Vec<String> = composed.iter().map(|&i| members[i].lane.clone()).collect();
        say.push(format!("land train: {} lane(s) on {}/{} {}: {}", lanes.len(), dest.remote, dest.branch, short(base), lanes.join(", ")));
        let began = Instant::now();
        let real = realpath(&dest.where_);
        let mut row = land_row(&dest.root, true, &real);
        let tips: Vec<_> = composed.iter().map(|&i| members[i].tip.as_str()).collect();
        say.push(format!("fleet land: started, pid {}, {}", std::process::id(), real.display()));
        row.insert("tip".into(), json!(head));
        row.insert("trunk_ref".into(), json!(format!("refs/heads/{}", dest.branch)));
        row.insert("lane_identity".into(), json!(format!("commit:{head}")));
        row.insert(
            "train".into(),
            json!({
                "role": "train",
                "batch": train.batch,
                "driver": train.seat.unwrap_or("fleet-land"),
                "lanes": lanes,
                "tips": tips,
                "members": composed.iter().map(|&i| json!({"lane": members[i].lane, "tip": members[i].tip, "attempt": members[i].attempt, "identity": members[i].identity})).collect::<Vec<_>>(),
                // gen3 d999f995edb7: the record names the cap in force when it composed (null: the width is the
                // queue). Gen5's name for it is the held width train-width.json persists.
                "held_width": held.map(|h| h.width as u64),
            }),
        );
        let result = self.train_land(train, base, head, &tips, &mut row, say);
        let mut answer = Answer::default();
        self.settle(&dest.where_, &dest.root, train.seat, &mut row, result, began, &mut answer);
        say.append(&mut answer.notes);
        row
    }

    /// gen3 land/pushtrain.py board_batch's produce, for a repository whose proof is its trusted gate (land.gate_cmd): each of
    /// `riding` merged alone onto `base` and that exact binding run through the pinned gate (an exact-binding receipt
    /// reuses). A member its gate judged red (REPO GATE FAILED) is dropped; a gate that judged nothing, or a solo merge git
    /// could not write or that conflicts, leaves it unjudged (held, never counted as its red). An unqualified solo tip does
    /// not compose or ride as another member's ancestor.
    /// Err: the gate policy does not read, so no member is judged.
    fn prove_alone(&self, dest: &Dest, base: &str, members: &mut [Member], riding: &[usize], seat: Option<&str>, say: &mut Vec<String>) -> Result<(), String> {
        let top = checkout_root(&dest.where_).unwrap_or_else(|| dest.where_.clone());
        let pol = match repogate::policy(&top, &self.fleet_home, &self.fab_home) {
            Ok(Some(pol)) => pol,
            Ok(None) => return Ok(()),
            Err(why) => return Err(format!("[fab push-tests] REFUSED: GATE POLICY UNREADABLE: {why}; no member was proved")),
        };
        for &i in riding {
            let tip = members[i].tip.clone();
            let message = format!("Merge {} into {}/{} (its own proof)\n\n{}", members[i].lane, dest.remote, dest.branch, provenance(&dest.repo, &[tip.as_str()], seat));
            let merged = match self.merge_commit(&dest.repo, &dest.where_, base, &tip, base, &message, seat) {
                Ok(Ok(merged)) => merged,
                Ok(Err(files)) => {
                    members[i].solo_gate_excluded = true;
                    members[i].answer("unjudged", Some("compose"), format!("its solo merge has conflicts: {}", files.join(", ")));
                    continue;
                }
                Err(stop) => {
                    members[i].solo_gate_excluded = true;
                    members[i].answer("unjudged", Some("compose"), format!("its solo merge did not complete: {}", stop.why));
                    continue;
                }
            };
            let tree = match dest.repo.commit(&merged) {
                Ok(c) => c.tree,
                Err(e) => {
                    members[i].solo_gate_excluded = true;
                    members[i].answer("unjudged", Some("compose"), format!("its solo merge tree could not be read: {e}"));
                    continue;
                }
            };
            match repogate::run_gate(&top, &self.fab_home, &dest.url, base, &merged, &tree, &pol) {
                Ok(line) => say.push(format!("{SPELLING}: {} on its own: {line}", members[i].lane)),
                Err(why) if repogate::judged_red(&why) => {
                    say.push(format!("{SPELLING}: {} on its own: {why}; it is dropped before the train composes", members[i].lane));
                    members[i].solo_gate_excluded = true;
                    members[i].answer("dropped", Some("push"), why);
                }
                Err(why) => {
                    // The gate judged nothing (not composed, not run, no exit status, unreadable output): infrastructure,
                    // never the member's red. It is held for the next land, and its tip stays out of every other rider.
                    say.push(format!("{SPELLING}: {} on its own: {why}; no verdict on it, so it waits for the next land", members[i].lane));
                    members[i].solo_gate_excluded = true;
                    members[i].answer("unjudged", Some("push"), format!("its trusted gate judged nothing (no member's fault): {why}"));
                }
            }
        }
        Ok(())
    }

    /// The train's land after its compose (gen3 land/lander.py _land run in the train's room): the held refs asked of the
    /// composed head, the test rung required, the composition verified, then the push.
    fn train_land(
        &self,
        train: &Train<'_>,
        base: &str,
        head: &str,
        tips: &[&str],
        row: &mut Map<String, Value>,
        say: &mut Vec<String>,
    ) -> Result<Option<End>, Stop> {
        let dest = train.dest;
        let lane = format!("train/{}-{}", short(base), std::process::id());
        row.insert("lane".into(), json!(lane));
        row.insert("base".into(), json!(base));
        let t = Instant::now();
        let (held, notes) = self.held(&dest.repo, head, base, &dest.remote);
        say.extend(notes.into_iter().map(|n| format!("fleet land: {n}")));
        Self::phase(row, "held", t, ());
        if let Some(why) = held {
            return Err(Stop::new("held", why));
        }
        if let Some(missing) = runs_tests(&dest.where_) {
            return Err(super::no_test_rung(&missing, &dest.root));
        }
        let t = Instant::now();
        let changed = self.diff_names(&dest.where_, base, head, "compose")?;
        row.insert("changed".into(), json!(changed));
        self.verify_composed(&dest.repo, base, head, row, None, &dest.where_)?;
        row.insert("commuted".into(), json!(true));
        Self::phase(row, "merge", t, ());
        row.insert("head".into(), json!(head));
        row.insert("convicting_tests".into(), json!([]));
        // The composed head is a binding no member's own proof covered: the trusted gate proves it before the push.
        let top = checkout_root(&dest.where_).unwrap_or_else(|| dest.where_.clone());
        let repo_gate = repogate::policy(&top, &self.fleet_home, &self.fab_home)
            .map_err(|why| Stop::new("push", format!("[fab push-tests] REFUSED: GATE POLICY UNREADABLE: {why}")))?;
        if let Some(pol) = &repo_gate {
            let merge_tree = row.get("merge_tree").and_then(Value::as_str).unwrap_or("").to_owned();
            match repogate::run_gate(&top, &self.fab_home, &dest.url, base, head, &merge_tree, pol) {
                Ok(line) => say.push(line),
                Err(why) => return Err(Stop::new("push", why)),
            }
        }
        let pushing = Pushing {
            where_: &dest.where_,
            repo: &dest.repo,
            remote: &dest.remote,
            branch: &dest.branch,
            url: &dest.url,
            lane: &lane,
            tip: head,
            station: train.station,
            mine: train.mine,
            seat: train.seat,
            worktree: false,
            // gen3 74cba97cd872: the train's own push under the station lock carries FAB_PUSH_TRAIN, so its rung jobs ask
            // push.train_min_core_speed; the prefix proofs above (dry-run pushes) and every lane's proof ask none.
            train: Some(tips),
            repo_gate: repo_gate.as_ref().map(|pol| (pol, top.as_path())),
        };
        self.push_until(&pushing, base.to_owned(), head.to_owned(), row, say)
    }
}

/// A failed dry-run push's verdict on one prefix: red only for the rung's completed NEW RED (`rung_refusal`, typed as
/// gen3's producer types it); git refusing a stale base, a rung refusal with no judgment (NOT THE PUSHED TREE, NOTHING
/// RAN; RED UNANSWERED), or any other failure (a lost transport, a missing hook) judges nothing (Codex's HOLD on
/// 414112eb, row cbbebe4e, and FIX on 870e61d0, row c2872609: never red on an unknown).
fn probe_verdict(lines: &[String], code: i32, head: &str, branch: &str) -> Verdict {
    let said = super::rejection(lines);
    if super::ref_told(lines, head, branch) == super::Told::Stale {
        return Verdict::Unjudged(format!("git refused its prefix {} for a stale base, so no gate judged it: {said}", short(head)));
    }
    if lines.iter().any(|l| super::rung_refusal(l) == Some(super::RungRefusal::NewRed)) {
        return Verdict::Red(format!("its train's prefix {} was refused: {said}", short(head)));
    }
    if lines.iter().any(|l| super::rung_refusal(l).is_some()) {
        return Verdict::Unjudged(format!("the gate refused its prefix {} with no verdict on it: {said}", short(head)));
    }
    Verdict::Unjudged(format!("git push --dry-run of its prefix {} exited {code} with no verdict from the gate: {said}", short(head)))
}

/// One gate's verdict on one head: green (for a ride, landed), red with the gate's words, not judged (why), or capacity
/// (refused:budget, the rung's budget ended before it judged the change). Only Red attributes anything to a member; Budget
/// blames none and is the one derived bound (the train is halved); a refusal at any other stage, a transport loss or a
/// clock judges nothing.
#[derive(Clone, Debug)]
enum Verdict {
    Green,
    Red(String),
    Unjudged(String),
    Budget(String),
}

/// A ride's verdict and the exact base and head it judged: after a rebind (a moved trunk merged and pushed again) these
/// are the rebound ones, never the composed pair; for Green, `head` is what the trunk holds.
struct Judged {
    verdict: Verdict,
    base: String,
    head: String,
}

/// A ride's land record read as one typed verdict (Codex's FIX on f272fa87): landed or already is Green; Red only when
/// the push's own rung judged it red on this attempt's base and head (stage push, the refusal's reason the rung's NEW
/// RED line); Budget when the rung's typed budget line marked the refusal capacity (refused:budget, no member's fault);
/// everything else (no node, a clock, a git or transport failure, a rung refusal that judged nothing, a held or lane
/// refusal, an unknown outcome) is Unjudged.
fn judge(row: &Map<String, Value>, base: &str, head: &str) -> Judged {
    let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("");
    let why = row.get("why").and_then(Value::as_str).unwrap_or("no reason");
    let at = |k: &str, or: &str| row.get(k).and_then(Value::as_str).unwrap_or(or).to_owned();
    let judged_base = at("base", base);
    let verdict = if matches!(outcome, "landed" | "already") {
        let landed = row.get("pushed").or_else(|| row.get("base")).and_then(Value::as_str).unwrap_or(base).to_owned();
        return Judged { verdict: Verdict::Green, base: judged_base, head: landed };
    } else if row.get("unplaced") == Some(&json!(true)) {
        Verdict::Unjudged(format!("gate job was not given a node in time; nothing ran: {why}"))
    } else if row.get("budget_ended") == Some(&json!(true)) {
        // The rung's typed budget line marked the refusal capacity, no verdict on the change: never a red, never blamed.
        Verdict::Budget(why.to_owned())
    } else if outcome == "refused:push"
        && row.get("constructive_refusal").and_then(|r| r.get("reason")).and_then(Value::as_str).and_then(super::rung_refusal)
            == Some(super::RungRefusal::NewRed)
    {
        Verdict::Red(why.to_owned())
    } else {
        let ended = if outcome.is_empty() { "UNKNOWN" } else { outcome };
        Verdict::Unjudged(format!("land ended {ended} with no verdict from its gate: {why}"))
    };
    Judged { verdict, base: judged_base, head: at("head", head) }
}

/// A member with a real verdict (landed, dropped, refused, withdrawn), as against one still to ride or left unjudged.
fn verdicted(m: &Member) -> bool {
    m.state.is_some_and(|s| s != "unjudged")
}

/// A member whose tip no other member may carry onto the trunk, and why: its solo gate did not qualify it, or a train's
/// push judged it red and dropped it (a later train of the batch must not land it inside a stacked member).
fn exclusion(m: &Member) -> Option<&'static str> {
    if m.solo_gate_excluded {
        Some("which did not qualify on its own")
    } else if m.state == Some("dropped") && m.stage.as_deref() == Some("push") {
        Some("which its train's gate refused")
    } else {
        None
    }
}

/// Hold each still-unanswered member of `list` that may introduce an excluded member's tip, for a land of its own.
fn hold_carriers(where_: &Path, base: &str, members: &mut [Member], list: &[usize], bound: std::time::Duration) {
    for &i in list {
        if members[i].state.is_some() {
            continue;
        }
        let carried = members.iter().find_map(|m| {
            let said = exclusion(m)?;
            may_introduce(where_, base, &members[i].tip, &m.tip, bound).then(|| format!("{} {} {said}", m.lane, short(&m.tip)))
        });
        if let Some(what) = carried {
            members[i].answer("unjudged", Some("push"), format!("it may introduce {what}"));
        }
    }
}

/// A member is clear only when the excluded tip is already on trunk or provably not in the member.
fn may_introduce(where_: &Path, base: &str, member: &str, excluded: &str, bound: std::time::Duration) -> bool {
    exact_ancestor(where_, excluded, base, bound) != Some(true)
        && exact_ancestor(where_, excluded, member, bound) != Some(false)
}

/// One train's composition: its head, the members merged into it in order, the head after each of them, and the members
/// that conflicted with an earlier member (left for a later train of the same batch, never answered by the compose).
struct Composed {
    head: String,
    members: Vec<usize>,
    prefixes: Vec<String>,
    deferred: Vec<usize>,
}

/// What a refused train's prefix attribution leaves: the members still to ride, or that the trunk moved off the base the
/// prefixes were composed on (their verdicts are bound to that base and judge nothing now), or that it stopped unjudged.
enum Reproved {
    Next(Vec<usize>),
    Moved,
    Stopped,
}

/// The members in `a`, `b` and `c` still unanswered, in batch order (`c` carries a held-width cap's held-back members).
fn still(members: &[Member], a: &[usize], b: &[usize], c: &[usize]) -> Vec<usize> {
    let mut out: Vec<usize> = a.iter().chain(b).chain(c).copied().filter(|&i| members[i].state.is_none()).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Answer each member in `list` still unanswered as unjudged, with `why`.
fn unjudged(members: &mut [Member], list: &[usize], why: &str) {
    for &i in list {
        if members[i].state.is_none() {
            members[i].answer("unjudged", None, why.to_owned());
        }
    }
}

/// What every train of one batch shares: its destination, its station and its attempts there, the seat, and its members.
struct Train<'a> {
    dest: &'a Dest,
    station: &'a Station,
    mine: &'a [String],
    seat: Option<&'a str>,
    batch: &'a [String],
}

/// gen3 land/pushtrain.py convicting: the convicting test ids a refused land's constructive refusal names, in order.
fn convicting(row: &Map<String, Value>) -> Vec<String> {
    row.get("constructive_refusal")
        .and_then(|r| r.get("minimal_witness"))
        .and_then(|w| w.get("convicting_tests"))
        .and_then(Value::as_array)
        .map(|tests| tests.iter().filter_map(|t| t.get("test_id").and_then(Value::as_str)).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// gen3 land/pushtrain.py failure_text: the refused land's why and each convicting test's first assertion line.
fn failure_text(row: &Map<String, Value>) -> String {
    let mut lines = vec![row.get("why").and_then(Value::as_str).unwrap_or("").to_owned()];
    if let Some(tests) = row
        .get("constructive_refusal")
        .and_then(|r| r.get("minimal_witness"))
        .and_then(|w| w.get("convicting_tests"))
        .and_then(Value::as_array)
    {
        lines.extend(tests.iter().map(|t| t.get("first_assertion").and_then(Value::as_str).unwrap_or("").to_owned()));
    }
    lines.retain(|l| !l.is_empty());
    lines.join("\n")
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// gen3's path test `(?:^|[\s/'"(])PATH(?=$|[\s'":),])` (multiline): `path` named in `text` as a path.
fn names_path(text: &str, path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    text.match_indices(path).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + path.len()..].chars().next();
        before.is_none_or(|c| c.is_whitespace() || "/'\"(".contains(c)) && after.is_none_or(|c| c.is_whitespace() || "'\":),".contains(c))
    })
}

/// gen3's module test `(?<![\w.])MODULE(?![\w])`.
fn names_module(text: &str, module: &str) -> bool {
    if module.is_empty() {
        return false;
    }
    text.match_indices(module).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + module.len()..].chars().next();
        before.is_none_or(|c| !(word(c) || c == '.')) && after.is_none_or(|c| !word(c))
    })
}

/// gen3 land/pushtrain.py DOTTED: every `a.b` key (lower-case dotted words) the text names.
fn dotted(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let starts = chars[i].is_ascii_lowercase() && (i == 0 || !(word(chars[i - 1]) || chars[i - 1] == '.'));
        if !starts {
            i += 1;
            continue;
        }
        let segment = |mut j: usize| {
            while j < chars.len() && (chars[j].is_ascii_lowercase() || chars[j].is_ascii_digit() || chars[j] == '_') {
                j += 1;
            }
            j
        };
        let mut end = segment(i + 1);
        let mut groups = 0;
        while end + 1 < chars.len() && chars[end] == '.' && chars[end + 1].is_ascii_lowercase() {
            end = segment(end + 2);
            groups += 1;
        }
        if groups > 0 && chars.get(end).is_none_or(|c| !word(*c)) {
            out.push(chars[i..end].iter().collect());
        }
        i = end.max(i + 1);
    }
    out
}

/// The paths `tip` changes since its merge base with `base` (git diff --name-only base...tip).
fn changed_since(where_: &Path, base: &str, tip: &str, bound: std::time::Duration) -> Vec<String> {
    let ran = git::run(where_, &["diff", "--name-only", &format!("{base}...{tip}")], bound, &[]);
    if !ran.ok() {
        return Vec::new();
    }
    ran.out.lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect()
}

/// Gen3 d588608ef45b: read only the rung's own NEW RED reason, never `why` or assertion text. A tip is a hint for
/// `board_batch` to isolate through `drive` after a red verdict, not evidence against (or for) any member.
fn rung_suspects(members: &[Member], composed: &[usize], row: &Map<String, Value>) -> Option<Vec<usize>> {
    let reason = row.get("constructive_refusal")?.get("reason")?.as_str()?;
    let red = reason.strip_prefix(super::RUNG)?.strip_prefix("REFUSED: NEW RED, failed again alone: ")?;
    let (held, clauses) = red.split_once(';')?;
    if held.trim().is_empty() || reason.contains(['\r', '\n']) {
        return None;
    }
    // The lane (possibly just "tip") and module are labels. Only the full object id identifies a rider.
    let tips: std::collections::BTreeSet<_> = clauses.split(';').filter_map(|clause| {
        let (lane, rest) = clause.strip_prefix(" CAUSED by ")?.split_once(" @ ")?;
        let (tip, module) = rest.strip_suffix(')')?.split_once(" (")?;
        let token = |s: &str| !s.is_empty() && !s.contains(char::is_whitespace);
        (token(lane) && git::is_oid(tip) && token(module) && !module.contains(['(', ')'])).then_some(tip)
    }).collect();
    let named: Vec<_> = composed.iter().copied().filter(|&i| tips.contains(members[i].tip.as_str())).collect();
    (!named.is_empty() && named.len() < composed.len()).then_some(named)
}

/// gen3 land/pushtrain.py suspects: prefer the rung's exact tips, else the members named by a path their diff touches (more
/// than one narrowed to those whose diff adds a dotted key the words name), or None when it names none or every one.
fn suspects(where_: &Path, base: &str, members: &[Member], composed: &[usize], row: &Map<String, Value>, bound: std::time::Duration) -> Option<Vec<usize>> {
    if let Some(named) = rung_suspects(members, composed, row) {
        return Some(named);
    }
    let text = failure_text(row);
    if text.is_empty() {
        return None;
    }
    let mut named: Vec<(usize, Vec<String>)> = Vec::new();
    for &i in composed {
        let hit: Vec<String> = changed_since(where_, base, &members[i].tip, bound).into_iter().filter(|f| names_path(&text, f)).collect();
        if !hit.is_empty() {
            named.push((i, hit));
        }
    }
    if named.len() > 1 {
        let keys = dotted(&text);
        let narrowed: Vec<(usize, Vec<String>)> = named
            .iter()
            .filter(|(i, hit)| {
                let mut args = vec!["diff".to_owned(), format!("{base}...{}", members[*i].tip), "--".to_owned()];
                args.extend(hit.iter().cloned());
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let diff = git::run(where_, &args, bound, &[]);
                let added: Vec<&str> =
                    if diff.ok() { diff.out.lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).collect() } else { Vec::new() };
                keys.iter().any(|k| added.iter().any(|l| names_module(l, k)))
            })
            .cloned()
            .collect();
        if !narrowed.is_empty() {
            named = narrowed;
        }
    }
    if named.is_empty() || named.len() == composed.len() {
        return None;
    }
    Some(named.into_iter().map(|(i, _)| i).collect())
}

/// gen3 land/pushtrain.py blame: [(member, failing)] isolation candidates a refusal names (never guilt), or None when it
/// names none or every one: `suspects` first, else a member whose changed `.py` module the failure words or a convicting
/// test id name. `failing`: the convicting ids under that member's modules, else the modules or paths that named it.
fn blame(
    where_: &Path,
    base: &str,
    members: &[Member],
    composed: &[usize],
    row: &Map<String, Value>,
    bound: std::time::Duration,
) -> Option<Vec<(usize, Vec<String>)>> {
    let named = suspects(where_, base, members, composed, row, bound);
    let ids = convicting(row);
    let text = format!("{}\n{}", failure_text(row), ids.join("\n"));
    let mut found = Vec::new();
    for &i in composed {
        let files = changed_since(where_, base, &members[i].tip, bound);
        let mods: Vec<String> = files.iter().filter_map(|f| f.strip_suffix(".py")).map(|m| m.replace('/', ".")).collect();
        let hit: Vec<String> = mods.into_iter().filter(|m| names_module(&text, m)).collect();
        let paths: Vec<String> = files.into_iter().filter(|f| names_path(&text, f)).collect();
        let picked = match &named {
            Some(named) => named.contains(&i),
            None => !hit.is_empty(),
        };
        if picked {
            let under: Vec<String> =
                ids.iter().filter(|t| hit.iter().any(|m| *t == m || t.starts_with(&format!("{m}.")))).cloned().collect();
            let failing = if !under.is_empty() { under } else if !hit.is_empty() { hit } else { paths };
            found.push((i, failing));
        }
    }
    if found.is_empty() || found.len() == composed.len() {
        return None;
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: &str = "[fab push-tests] REFUSED: NEW RED, failed again alone: tests.a";

    fn member(hex: &str) -> Member {
        Member { tip: hex.repeat(40), ..Member::default() }
    }

    #[test]
    fn the_train_reads_the_culprit_clause_in_composed_order() {
        let members = [member("a"), member("b"), member("c"), member("d")];
        let line = format!("{RED}; CAUSED by lane/b @ {} (tests.a); CAUSED by tip @ {} (tests.a)", members[1].tip, members[3].tip);
        let reason = super::super::rejection(&["CAUSED tests.a: push refused".into(), line]);
        let row = json!({"outcome": "refused:push", "constructive_refusal": super::super::refusal("push", &reason, &[], None, None, &[])});
        let row = row.as_object().unwrap();
        assert!(matches!(judge(row, "base", "head").verdict, Verdict::Red(_)));
        // No path evidence or checkout: the exact clause alone selects these two for isolation, not a verdict.
        assert_eq!(suspects(Path::new(""), "", &members, &[3, 0, 1], row, std::time::Duration::ZERO), Some(vec![3, 1]));
    }

    #[test]
    fn absent_foreign_or_ambiguous_tips_leave_path_and_module_attribution_alone() {
        let members = [member("a"), member("b"), member("c")];
        let (a, b, c) = (&members[0].tip, &members[1].tip, &members[2].tip);
        let fake = format!("{RED}; CAUSED by tip @ {a} (tests.a)");
        let mixed = format!("{RED}; CAUSED by tip @ {b} (); CAUSED by lane/c @ {c} (tests.a); CAUSED by tip @ {a} (tests.a)");
        let row = json!({"constructive_refusal": {"reason": mixed}});
        assert_eq!(rung_suspects(&members, &[0, 1], row.as_object().unwrap()), Some(vec![0]));
        for reason in [
            RED.to_owned(),
            format!("{RED}; CAUSED by lane/c @ {c} (tests.a)"), // in the batch but not this train
            format!("{fake}; CAUSED by lane/b @ {b} (tests.a)"),
            format!("{RED}; CAUSED by tip @ {} (tests.a)", &a[..12]),
            format!("{RED}; CAUSED by tip @ {a}x (tests.a)"),
            format!("{RED}; CAUSED by {a}"),
            format!("{RED}; CAUSED by tip @ {a}"),
            format!("{RED}; CAUSED by  @ {a} (tests.a)"),
            format!("{RED}\nassertion; CAUSED by tip @ {a} (tests.a)"),
            format!("[fab push-tests] REFUSED: RED UNANSWERED; CAUSED by tip @ {a} (tests.a)"),
        ] {
            let row = json!({"why": fake, "constructive_refusal": {"reason": reason,
                "minimal_witness": {"convicting_tests": [{"first_assertion": fake}]}}});
            assert_eq!(rung_suspects(&members, &[0, 1], row.as_object().unwrap()), None, "{reason}");
        }
    }
}
