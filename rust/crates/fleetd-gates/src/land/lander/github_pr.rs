//! The GitHub pull-request land door (`land.remote_kind` github_pr, a project setting): a project whose trunk takes no
//! direct push (GitHub branch protection, a trunk that IS production) lands as one pull request, through the same
//! `fleet land --apply` and the same station as every other land, never a seat's private push queue.
//!
//! LINEAGE (NNUTS). example-project 0fddd820e8 (10-08, task/5594) gave helm a GitHub adapter for the Forge port: mr.open,
//! mr.reviews and mr.merge through `gh`, `--match-head-commit` so only the tip that was read lands, settings
//! forge.github_{cli,remote,merge_method,timeout_s}. gen3 moved it into fabd/github.py (the program boundary: no prompt,
//! the command named in every error, the remote URL grammar) and land/pullrequests.py (open with read-back, merge on the
//! exact head, never --admin), read from a project's forge config; gen3 5399747f99 (11-06) then dropped the host
//! forge.github_* keys as unread, and gen3's forge kinds said "github: land pushes one fast-forward". No generation
//! wired a pull request into `fleet land` itself, and gen5 ported neither file, so the first such project ran its own queue
//! (a seat-private pushq.sh + mog.sh, 12-09..12-12: push the branch, gh pr create or reuse, wait for the gt-gate
//! status on the exact head with one staging.yml dispatch and its "tree already passed" receipt, squash with
//! --match-head-commit). This module ports those pieces into the lander's push step; every literal is a project setting.
//!
//! ONE AT A TIME PER PROJECT. The whole flow runs inside the land's station turn (one destination, one turn), so a second
//! lane of the project boards only after the first has merged or refused, and its compose merges the squashed trunk.
//!
//! WHOSE STATUS DECIDES. GitHub's combined status is the newest row per context from ANY writer, so on its own it admits a
//! success anyone with a token posted. A project that owns a trust rule (whose rows count, when a reused success yields to
//! a negative) names its own reader in `land.github.status_reader`: the combined read then only says when to ask, and the
//! reader's exit decides, once at admission and again right before the merge call. It runs from the TRUNK's copy (a
//! detached checkout of the commit the land composed on), never the lane's, so a lane never judges itself with a reader it
//! changed (the first such project's staging.yml runs main's ship-gate.sh against a branch for the same reason).
//!
//! WHAT LANDED MEANS HERE. The trunk is moved by GitHub's merge, never by our push: LANDED is gh reading the pull request
//! MERGED with a merge commit, and the destination, read back, holding that commit. A merge gh refused, a status that
//! never came on the exact pushed head, or a read-back that does not hold the merge refuses, naming why.

use super::super::git::{self, is_oid, short};
use super::{
    current_branch, git_config_env, pinned_push, project_root, queue_line, random16, refresh_push_tracking, rejection,
    repogate, shared_ff, End, Lander, Pushing, Stop,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// `land.remote_kind`: how a land of this project reaches its trunk (git_push, the default, or github_pr).
pub(crate) const KIND_KEY: &str = "land.remote_kind";
const CLI_KEY: &str = "land.github.cli";
const REPO_KEY: &str = "land.github.repo";
const CONTEXT_KEY: &str = "land.github.status_context";
const TIMEOUT_KEY: &str = "land.github.status_timeout_s";
const POLL_KEY: &str = "land.github.status_poll_s";
const WORKFLOW_KEY: &str = "land.github.dispatch_workflow";
const DISPATCH_REF_KEY: &str = "land.github.dispatch_ref";
const INPUTS_KEY: &str = "land.github.dispatch_inputs";
const RECEIPT_KEY: &str = "land.github.tree_receipt";
const RECEIPT_JOB_KEY: &str = "land.github.receipt_job";
const RECEIPT_STEP_KEY: &str = "land.github.receipt_step";
const MERGE_KEY: &str = "land.github.merge_method";
const GH_TIMEOUT_KEY: &str = "land.github.timeout_s";
const READER_KEY: &str = "land.github.status_reader";
const READER_TIMEOUT_KEY: &str = "land.github.status_reader_timeout_s";
const KEYS: [&str; 16] = [
    KIND_KEY, CLI_KEY, REPO_KEY, CONTEXT_KEY, TIMEOUT_KEY, POLL_KEY, WORKFLOW_KEY, DISPATCH_REF_KEY, INPUTS_KEY, RECEIPT_KEY, RECEIPT_JOB_KEY, RECEIPT_STEP_KEY,
    MERGE_KEY, GH_TIMEOUT_KEY, READER_KEY, READER_TIMEOUT_KEY,
];

pub(crate) const GIT_PUSH: &str = "git_push";
pub(crate) const GITHUB_PR: &str = "github_pr";
const MERGE_METHODS: [&str; 3] = ["squash", "merge", "rebase"];
/// mog.sh's cadence: the tree receipt is looked for on every fifth wait round after the dispatch.
const RECEIPT_EVERY: u64 = 5;
/// How many of the dispatch workflow's newest runs a tree receipt is looked for in (mog.sh read the newest ten).
const RECEIPT_RUNS: &str = "10";
/// The most bytes of the lane's commit log a pull request body carries.
const BODY_MAX_BYTES: usize = 60_000;

/// One project's GitHub door, as its registered projects' settings agree on it.
#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub project: String,
    cli: String,
    repo: String,
    pub status_context: String,
    status_timeout: Duration,
    status_poll: Duration,
    dispatch_workflow: String,
    dispatch_ref: String,
    dispatch_inputs: Vec<String>,
    tree_receipt: String,
    receipt_job: String,
    receipt_step: String,
    merge_method: String,
    gh_timeout: Duration,
    status_reader: Vec<String>,
    reader_timeout: Duration,
}

/// The GitHub door of the repository at `top` when its projects set `land.remote_kind` github_pr; None for git_push, the
/// shipped default (a project that names none of these keys, or no registered project). Projects of one repository that
/// disagree on a key, or a value its law refuses, refuse the land rather than pick one.
pub(crate) fn config(top: &Path, fleet_home: &Path, fab_home: &Path) -> Result<Option<Config>, String> {
    let found = repogate::registered_settings(top, fleet_home, fab_home, &KEYS)?;
    if found.is_empty() {
        return Ok(None);
    }
    let names = found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(",");
    let one = |key: &str, default: Value, law: &dyn Fn(&Value) -> bool| -> Result<Value, String> {
        let mut seen: Vec<Value> = Vec::new();
        for (name, doc) in &found {
            let v = doc.get(key).cloned().unwrap_or_else(|| default.clone());
            if !law(&v) {
                return Err(format!("project {name} sets {key} to {v}, which its law refuses"));
            }
            if !seen.contains(&v) {
                seen.push(v);
            }
        }
        if seen.len() > 1 {
            return Err(format!("projects {names} of this repository disagree on {key}"));
        }
        Ok(seen.pop().unwrap_or(default))
    };
    let text = |key: &str, default: &str| -> Result<String, String> {
        Ok(one(key, json!(default), &Value::is_string)?.as_str().unwrap_or(default).trim().to_owned())
    };
    let secs = |key: &str, default: u64, min: u64, max: u64| -> Result<Duration, String> {
        let v = one(key, json!(default), &|v: &Value| v.as_u64().is_some_and(|n| (min..=max).contains(&n)))?;
        Ok(Duration::from_secs(v.as_u64().unwrap_or(default)))
    };
    let kind = text(KIND_KEY, GIT_PUSH)?;
    match kind.as_str() {
        GIT_PUSH => return Ok(None),
        GITHUB_PR => {}
        other => return Err(format!("project {names} sets {KIND_KEY} to {other:?}, neither {GIT_PUSH} nor {GITHUB_PR}")),
    }
    let cli = text(CLI_KEY, "gh")?;
    if cli.is_empty() {
        return Err(format!("project {names} sets {CLI_KEY} empty: name the GitHub CLI"));
    }
    let repo = text(REPO_KEY, "")?;
    if !repo.is_empty() {
        repo_spec(&repo).map_err(|why| format!("project {names} sets {REPO_KEY}: {why}"))?;
    }
    let merge_method = text(MERGE_KEY, "squash")?;
    if !MERGE_METHODS.contains(&merge_method.as_str()) {
        return Err(format!("project {names} sets {MERGE_KEY} to {merge_method:?}, not one of {}", MERGE_METHODS.join(", ")));
    }
    let status_context = text(CONTEXT_KEY, "")?;
    let dispatch_workflow = text(WORKFLOW_KEY, "")?;
    let tree_receipt = text(RECEIPT_KEY, "")?;
    if !tree_receipt.is_empty() {
        // The receipt stands for the status, so it must name exactly what the status would: the full tree of the head
        // (never a 12-hex prefix another tree can share) and the lane the run qualified, in a run of the dispatch workflow.
        if !tree_receipt.contains("{tree}") || !tree_receipt.contains("{lane}") || tree_receipt.contains("{tree12}") {
            return Err(format!("project {names} sets {RECEIPT_KEY} to {tree_receipt:?}: a receipt names the full {{tree}} and the {{lane}} (never {{tree12}})"));
        }
        if dispatch_workflow.is_empty() || status_context.is_empty() {
            return Err(format!("project {names} sets {RECEIPT_KEY} without {WORKFLOW_KEY} and {CONTEXT_KEY}: a receipt is read only from that workflow's runs, standing for that status"));
        }
    }
    let receipt_job = text(RECEIPT_JOB_KEY, "")?;
    let receipt_step = text(RECEIPT_STEP_KEY, "")?;
    if !tree_receipt.is_empty() && (receipt_job.is_empty() || receipt_step.is_empty() || receipt_job.contains('\t') || receipt_step.contains('\t')) {
        return Err(format!("project {names} sets {RECEIPT_KEY} without {RECEIPT_JOB_KEY} and {RECEIPT_STEP_KEY}: a receipt is trusted only from the one job and step that prints it"));
    }
    let reader = one(READER_KEY, json!([]), &|v: &Value| v.as_array().is_some_and(|a| a.iter().all(|w| w.as_str().is_some_and(|s| !s.trim().is_empty()))))?;
    let status_reader: Vec<String> = reader.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    // The reader runs in the trunk's checkout, so a reader not told the head would judge the trunk instead.
    if !status_reader.is_empty() && !status_reader.iter().any(|w| w.contains("{head}")) {
        return Err(format!("project {names} sets {READER_KEY} to {status_reader:?}: a status reader names the {{head}} it judges"));
    }
    let inputs = one(INPUTS_KEY, json!(["ref={lane}"]), &|v: &Value| {
        v.as_array().is_some_and(|a| a.iter().all(|w| w.as_str().is_some_and(|s| s.split_once('=').is_some_and(|(k, _)| !k.trim().is_empty()))))
    })?;
    Ok(Some(Config {
        project: names.clone(),
        cli,
        repo,
        status_context,
        status_timeout: secs(TIMEOUT_KEY, 14_400, 1, 172_800)?,
        status_poll: secs(POLL_KEY, 60, 1, 3600)?,
        dispatch_workflow,
        dispatch_ref: text(DISPATCH_REF_KEY, "")?,
        dispatch_inputs: inputs.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default(),
        tree_receipt,
        receipt_job,
        receipt_step,
        merge_method,
        gh_timeout: secs(GH_TIMEOUT_KEY, 60, 1, 3600)?,
        status_reader,
        reader_timeout: secs(READER_TIMEOUT_KEY, 900, 1, 7200)?,
    }))
}

/// gen3 fabd/github.py FORGE_NAME: an owner or repository name that is safe in an API path.
fn forge_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.chars().all(|c| c == '.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// (host, owner/name) of a `HOST/OWNER/NAME` spelling.
fn repo_spec(spec: &str) -> Result<(String, String), String> {
    let parts: Vec<&str> = spec.trim_end_matches('/').split('/').collect();
    match parts.as_slice() {
        [host, owner, name] if !host.is_empty() && forge_name(owner) && forge_name(name) && !host.contains(char::is_whitespace) => {
            Ok(((*host).to_owned(), format!("{owner}/{name}")))
        }
        _ => Err(format!("{spec:?} names no HOST/OWNER/NAME repository")),
    }
}

/// gen3 fabd/github.py parse_repository: (host, owner/name) of a git remote URL, scp-like `[user@]host:owner/name.git`
/// or `scheme://[user@]host[:port]/owner/name.git`; a local path names none.
fn url_repo(url: &str) -> Result<(String, String), String> {
    let url = url.trim();
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return Err(format!("the push URL {url:?} names no GitHub repository"));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        (host.split(':').next().unwrap_or("").to_owned(), path.to_owned())
    } else {
        let (authority, path) = url.split_once(':').ok_or_else(|| format!("the push URL {url:?} names no GitHub repository"))?;
        if authority.contains('/') || url.starts_with('-') {
            return Err(format!("the push URL {url:?} names no GitHub repository"));
        }
        (authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_owned(), path.to_owned())
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    repo_spec(&format!("{host}/{path}")).map_err(|_| format!("the push URL {url:?} names no GitHub repository; set {REPO_KEY}"))
}

/// The command as an error names it: the program and its leading words, up to the first flag (gen3 fabd/github.py shown).
fn shown(cli: &str, args: &[String]) -> String {
    let words: Vec<&str> = args.iter().take(3).take_while(|a| !a.starts_with('-')).map(String::as_str).collect();
    std::iter::once(cli).chain(words).collect::<Vec<_>>().join(" ")
}

/// `gh` bound to one repository: every call names it with --repo (or the API path), never one gh infers from a checkout.
/// `host`/`slug` and `branch` are the land's authorized destination; `lane` is the branch the land pushed.
struct Gh<'a> {
    cfg: &'a Config,
    cwd: &'a Path,
    host: String,
    slug: String,
    lane: &'a str,
    branch: &'a str,
}

impl Gh<'_> {
    fn repo(&self) -> String {
        format!("{}/{}", self.host, self.slug)
    }

    /// stdout of one gh call; why not, naming this door and the command, on spawn trouble, the bound or a nonzero exit.
    /// gh never prompts (gen3 fabd/github.py program_env).
    fn run(&self, args: &[String]) -> Result<String, String> {
        let mut cmd = Command::new(&self.cfg.cli);
        cmd.args(args).current_dir(self.cwd).env("GH_PROMPT_DISABLED", "1").env("GIT_TERMINAL_PROMPT", "0").env("GH_NO_UPDATE_NOTIFIER", "1");
        let (code, out, err) = git::bounded(cmd, "gh", self.cfg.gh_timeout, None);
        if code != 0 {
            let out = String::from_utf8_lossy(&out);
            let said = err.lines().chain(out.lines()).map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
            let said: String = said.chars().take(300).collect();
            return Err(format!("forge github: `{}` exited {code}: {said}", shown(&self.cfg.cli, args)));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn json(&self, args: &[String]) -> Result<Value, String> {
        let out = self.run(args)?;
        serde_json::from_str(out.trim()).map_err(|e| format!("forge github: `{}` answered no JSON ({e})", shown(&self.cfg.cli, args)))
    }

    fn pr(&self, verb: &str, rest: &[&str]) -> Vec<String> {
        let mut args = vec!["pr".to_owned(), verb.to_owned()];
        let (first, tail) = rest.split_first().map_or((None, rest), |(f, t)| (Some(f), t));
        if let Some(f) = first.filter(|f| !f.starts_with('-')) {
            args.push((*f).to_owned());
            args.extend(["--repo".to_owned(), self.repo()]);
            args.extend(tail.iter().map(|s| (*s).to_owned()));
        } else {
            args.extend(["--repo".to_owned(), self.repo()]);
            args.extend(rest.iter().map(|s| (*s).to_owned()));
        }
        args
    }

    /// The open pull request of `lane` into `branch`, reused, else one opened with `body`: (number, url, reused).
    fn open_or_reuse(&self, lane: &str, branch: &str, title: &str, body: &Path) -> Result<(u64, String, bool), String> {
        let listed = self.json(&self.pr("list", &["--head", lane, "--base", branch, "--state", "open", "--json", "number,url,headRefOid", "--limit", "10"]))?;
        let rows = listed.as_array().ok_or("forge github: `gh pr list` answered no list")?;
        match rows.as_slice() {
            [one] => {
                let n = one.get("number").and_then(Value::as_u64).filter(|n| *n > 0).ok_or("forge github: `gh pr list` named no pull request number")?;
                Ok((n, one.get("url").and_then(Value::as_str).unwrap_or("").to_owned(), true))
            }
            [] => {
                let body = body.to_string_lossy();
                let out = self.run(&self.pr("create", &["--head", lane, "--base", branch, "--title", title, "--body-file", &body]))?;
                let n = pull_number(&out).ok_or("forge github: `gh pr create` printed no pull request URL")?;
                Ok((n, out.trim().to_owned(), false))
            }
            many => Err(format!("forge github: {} open pull requests carry {lane} into {branch}; close all but one", many.len())),
        }
    }

    /// The pull request as gh reads it now, refused unless it is the lane's pull request into the authorized destination:
    /// its URL names this host and repository, its base is the trunk and its head branch the lane. Every read (each wait
    /// round, the one right before the merge, the read-back after it) checks this, so a pull request retargeted at another
    /// base, or one gh answers from another repository, is never merged or called landed.
    fn view(&self, n: u64) -> Result<Value, String> {
        let doc = self.json(&self.pr("view", &[&n.to_string(), "--json", "number,url,state,headRefOid,headRefName,baseRefName,isDraft,mergeCommit"]))?;
        if doc.get("number").and_then(Value::as_u64) != Some(n) {
            return Err(format!("forge github: `gh pr view {n}` read back another pull request"));
        }
        let url = doc.get("url").and_then(Value::as_str).unwrap_or("");
        let want = format!("https://{}/{}/pull/{n}", self.host, self.slug);
        if !url.eq_ignore_ascii_case(&want) {
            return Err(format!(
                "pull request #{n} reads {}, not {want}: its base repository is not the land's destination {}; nothing is merged",
                if url.is_empty() { "no URL" } else { url },
                self.repo()
            ));
        }
        let base = doc.get("baseRefName").and_then(Value::as_str).unwrap_or("");
        if base != self.branch {
            return Err(format!(
                "pull request #{n}'s base branch is {}, not the land's trunk {}; nothing is merged",
                if base.is_empty() { "unreadable" } else { base },
                self.branch
            ));
        }
        let head = doc.get("headRefName").and_then(Value::as_str).unwrap_or("");
        if head != self.lane {
            return Err(format!("pull request #{n}'s head branch is {}, not the pushed lane {}; nothing is merged", if head.is_empty() { "unreadable" } else { head }, self.lane));
        }
        Ok(doc)
    }

    /// One REST read of this repository: `gh api repos/OWNER/NAME/{path}`, naming the host when it is not github.com.
    fn api(&self, path: &str) -> Result<Value, String> {
        let mut args = vec!["api".to_owned(), format!("repos/{}/{path}", self.slug)];
        if self.host != "github.com" {
            args.extend(["--hostname".to_owned(), self.host.clone()]);
        }
        self.json(&args)
    }

    /// The full tree id of commit `head` as GitHub holds it (`.commit.tree.sha` of `repos/OWNER/NAME/commits/HEAD`).
    fn head_tree(&self, head: &str) -> Result<String, String> {
        let doc = self.api(&format!("commits/{head}"))?;
        if doc.get("sha").and_then(Value::as_str) != Some(head) {
            return Err(format!("forge github: the commit read of {} answered another commit", short(head)));
        }
        let tree = doc.pointer("/commit/tree/sha").and_then(Value::as_str).unwrap_or("");
        if !is_oid(tree) {
            return Err(format!("forge github: the commit read of {} named no full tree id ({tree:?})", short(head)));
        }
        Ok(tree.to_owned())
    }

    /// The named context's (state, target url) on commit `sha` exactly, else None while none is posted there. The
    /// combined status of that one commit is asked, so a status on any other commit never answers.
    fn status(&self, sha: &str, context: &str) -> Result<Option<(String, String)>, String> {
        let doc = self.api(&format!("commits/{sha}/status"))?;
        if let Some(got) = doc.get("sha").and_then(Value::as_str).filter(|g| *g != sha) {
            return Err(format!("forge github: the status read of {} answered commit {}", short(sha), short(got)));
        }
        let rows = doc.get("statuses").and_then(Value::as_array).ok_or("forge github: the status read answered no status list")?;
        Ok(rows.iter().filter(|r| r.get("context").and_then(Value::as_str) == Some(context)).find_map(|r| {
            Some((r.get("state")?.as_str()?.to_owned(), r.get("target_url").and_then(Value::as_str).unwrap_or("").to_owned()))
        }))
    }

    fn dispatch(&self, lane: &str, head: &str, branch: &str) -> Result<String, String> {
        let wf = &self.cfg.dispatch_workflow;
        let on = if self.cfg.dispatch_ref.is_empty() { branch } else { self.cfg.dispatch_ref.as_str() };
        let mut args = vec!["workflow".to_owned(), "run".to_owned(), wf.clone(), "--repo".to_owned(), self.repo(), "--ref".to_owned(), on.to_owned()];
        for input in &self.cfg.dispatch_inputs {
            args.push("-f".to_owned());
            args.push(input.replace("{lane}", lane).replace("{head}", head).replace("{branch}", branch));
        }
        self.run(&args)?;
        Ok(format!("{wf} on {on} ({})", self.cfg.dispatch_inputs.join(" ")))
    }

    fn runs(&self, limit: &str) -> Result<Vec<Value>, String> {
        let doc = self.json(&[
            "run".to_owned(), "list".to_owned(), "--repo".to_owned(), self.repo(), "--workflow".to_owned(),
            self.cfg.dispatch_workflow.clone(), "--limit".to_owned(), limit.to_owned(), "--json".to_owned(), "databaseId,status,conclusion".to_owned(),
        ])?;
        doc.as_array().cloned().ok_or_else(|| "forge github: `gh run list` answered no list".to_owned())
    }

    /// Whether a run of the dispatch workflow is still going (a red status it may yet replace).
    fn runs_active(&self) -> Result<bool, String> {
        Ok(self.runs("15")?.iter().any(|r| r.get("status").and_then(Value::as_str) != Some("completed")))
    }

    /// mog.sh's receipt, bound: a run of the dispatch workflow says `line` (the receipt setting with the head's FULL tree
    /// and the lane put in), so the tree passed under another commit and no status will post on this one. A run counts
    /// only when GitHub's own record of it (`repos/OWNER/NAME/actions/runs/ID`) is a successful, completed run of the
    /// configured workflow in the destination repository, dispatched on the trusted ref, and the configured job and step print
    /// `line` as whole words (another lane or a
    /// longer name never matches). Ok(Ok(id)) names the run; Ok(Err(why)) says why no run counted.
    fn tree_receipt(&self, line: &str) -> Result<Result<u64, String>, String> {
        let mut why = Vec::new();
        for run in self.runs(RECEIPT_RUNS)? {
            let Some(id) = run.get("databaseId").and_then(Value::as_u64) else { continue };
            if run.get("status").and_then(Value::as_str) != Some("completed") || run.get("conclusion").and_then(Value::as_str) != Some("success") {
                continue;
            }
            let doc = self.api(&format!("actions/runs/{id}"))?;
            if let Err(not) = self.bound_run(id, &doc) {
                why.push(not);
                continue;
            }
            let log = self.run(&["run".to_owned(), "view".to_owned(), id.to_string(), "--repo".to_owned(), self.repo(), "--log".to_owned()])?;
            // `gh run view --log` prints JOB<TAB>STEP<TAB>TIME MESSAGE: only the configured job and step may carry the receipt.
            let (job, step) = (self.cfg.receipt_job.as_str(), self.cfg.receipt_step.as_str());
            let said = log.lines().any(|l| {
                let mut cols = l.splitn(3, '\t');
                cols.next() == Some(job) && cols.next() == Some(step) && cols.next().is_some_and(|msg| holds_words(msg, line))
            });
            if said {
                return Ok(Ok(id));
            }
            why.push(format!("run {id}'s job {job:?} step {step:?} does not say {line:?}"));
        }
        Ok(Err(if why.is_empty() { "no successful completed run of it yet".to_owned() } else { why.join("; ") }))
    }

    /// Whether GitHub's record of run `id` is a successful, completed run of the dispatch workflow in this repository.
    fn bound_run(&self, id: u64, doc: &Value) -> Result<(), String> {
        fn field<'v>(doc: &'v Value, at: &str) -> &'v str {
            doc.pointer(at).and_then(Value::as_str).unwrap_or("")
        }
        let text = |at: &str| field(doc, at);
        if doc.get("id").and_then(Value::as_u64) != Some(id) {
            return Err(format!("run {id} read back as another run"));
        }
        let url = format!("https://{}/{}/actions/runs/{id}", self.host, self.slug);
        if !text("/repository/full_name").eq_ignore_ascii_case(&self.slug) || !text("/html_url").eq_ignore_ascii_case(&url) {
            return Err(format!("run {id} is in {}, not the destination {}", text("/repository/full_name"), self.repo()));
        }
        let wf = self.cfg.dispatch_workflow.as_str();
        let path = text("/path");
        let named = path.rsplit('/').next() == Some(wf) || path == wf || text("/name") == wf || doc.get("workflow_id").and_then(Value::as_u64).is_some_and(|w| w.to_string() == wf);
        if !named {
            return Err(format!("run {id} is of workflow {} ({path}), not {wf}", text("/name")));
        }
        // The run executed the workflow file of the trusted ref (the dispatch ref, else the trunk), as dispatched: a run on
        // the lane's own ref runs the lane's copy of the workflow, which proves nothing about the trusted one.
        let trusted = if self.cfg.dispatch_ref.is_empty() { self.branch } else { self.cfg.dispatch_ref.as_str() };
        if text("/event") != "workflow_dispatch" || text("/head_branch") != trusted {
            return Err(format!("run {id} is a {} run on {}, not a workflow_dispatch run on the trusted ref {trusted}", text("/event"), text("/head_branch")));
        }
        if text("/status") != "completed" || text("/conclusion") != "success" {
            return Err(format!("run {id} is {} {}, not a completed success", text("/status"), text("/conclusion")));
        }
        Ok(())
    }

    fn merge(&self, n: u64, head: &str, subject: &str, body: &Path) -> Result<(), String> {
        let method = format!("--{}", self.cfg.merge_method);
        let body = body.to_string_lossy();
        let mut rest = vec![n.to_string(), method, "--match-head-commit".to_owned(), head.to_owned()];
        if self.cfg.merge_method != "rebase" {
            rest.extend(["--subject".to_owned(), subject.to_owned(), "--body-file".to_owned(), body.into_owned()]);
        }
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        self.run(&self.pr("merge", &rest)).map(|_| ())
    }
}

/// The number in a pull request URL gh printed (`.../pull/<n>`).
fn pull_number(out: &str) -> Option<u64> {
    let at = out.rfind("/pull/")?;
    out[at + 6..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok().filter(|n| *n > 0)
}

/// What `url` holds at `refname` now, read through the same one-alias pin the push used.
fn remote_ref(where_: &Path, url: &str, refname: &str, bound: Duration) -> Option<String> {
    let alias = format!("fleet-lander-query/{}", fleetd_infra::crypto::hex_encode(&random16()));
    let owned = git_config_env(&[(&format!("url.{url}.insteadOf"), &alias)]);
    let env: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let ran = git::run(where_, &["ls-remote", "--", &alias, refname], bound, &env);
    ran.ok().then(|| ran.out.lines().find_map(|l| l.split_once('\t').filter(|(_, r)| *r == refname).map(|(s, _)| s.to_owned())))?
}

/// Whether `hay` holds `needle` with no name character (letter, digit, `/`, `.`, `_`, `-`) right before or after it, so
/// a receipt for lane/x never matches a log line about lane/x2 or feature/lane/x.
fn holds_words(hay: &str, needle: &str) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-');
    !needle.is_empty()
        && hay.match_indices(needle).any(|(at, _)| {
            !hay[..at].chars().next_back().is_some_and(name) && !hay[at + needle.len()..].chars().next().is_some_and(name)
        })
}

fn log_text(where_: &Path, args: &[&str], bound: Duration) -> String {
    let ran = git::run(where_, args, bound, &[]);
    if ran.ok() {
        ran.out.trim().to_owned()
    } else {
        String::new()
    }
}

/// `land.github.status_reader` bound to one land: its argv with the land's words put in, run from the trunk's own checkout
/// (a detached worktree of `base`, the trunk commit the land composed on, which the destination holds), made once per
/// land and removed when this drops. The lane's checkout is never its working directory: a reader the lane changed would
/// judge the lane that changed it.
struct Reader {
    repo_dir: PathBuf,
    room: PathBuf,
    argv: Vec<String>,
    repo: String,
    timeout: Duration,
    git_bound: Duration,
}

impl Reader {
    fn open(cfg: &Config, where_: &Path, base: &str, words: &[(&str, &str)], repo: &str, git_bound: Duration, said_chars: usize) -> Result<Self, String> {
        let real = super::realpath(&project_root(where_));
        let room = PathBuf::from(format!("{}-wt", real.to_string_lossy().trim_end_matches('/')))
            .join("peeks")
            .join(format!("status-reader-{}", fleetd_infra::crypto::hex_encode(&random16())));
        if let Some(parent) = room.parent() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| format!("{READER_KEY}: cannot make {}: {e}", parent.display()))?;
        }
        let reader = Reader {
            repo_dir: where_.to_owned(),
            room,
            argv: cfg.status_reader.iter().map(|w| put_in(w, words)).collect(),
            repo: repo.to_owned(),
            timeout: cfg.reader_timeout,
            git_bound,
        };
        let room_s = reader.room.to_string_lossy().into_owned();
        // No hook of the repository runs for this checkout: it is a reader's working directory, not a working tree.
        let added = git::run(where_, &["-c", "core.hooksPath=/dev/null", "worktree", "add", "-q", "--detach", &room_s, base], git_bound, &[]);
        if !added.ok() {
            return Err(format!("{READER_KEY}: the trunk's checkout at {} did not check out: {}", short(base), added.said(said_chars)));
        }
        Ok(reader)
    }

    /// The reader's verdict on the head its argv names: Ok(its last line of output) when it exits 0 within
    /// `land.github.status_reader_timeout_s`; Err(why) on any other exit, a reader that did not run, or the bound.
    fn judge(&self) -> Result<String, String> {
        let shown = self.argv.iter().take(4).cloned().collect::<Vec<_>>().join(" ");
        let mut cmd = Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .current_dir(&self.room)
            .env("GH_REPO", &self.repo)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GH_NO_UPDATE_NOTIFIER", "1");
        for name in git::SELECTION_ENV {
            cmd.env_remove(name);
        }
        let (code, out, err) = git::bounded(cmd, &format!("`{shown}`"), self.timeout, None);
        let out = String::from_utf8_lossy(&out);
        let tail = |text: &str| -> String {
            let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            let said = lines[lines.len().saturating_sub(3)..].join(" | ");
            if said.chars().count() > 600 { format!("{} ...", said.chars().take(600).collect::<String>()) } else { said }
        };
        match code {
            0 => Ok(match tail(&out) {
                s if s.is_empty() => format!("`{shown}` exited 0"),
                s => s,
            }),
            -1 => Err(err),
            _ => {
                let said = [tail(&err), tail(&out)].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| "no output".to_owned());
                Err(format!("`{shown}` exited {code}: {said}"))
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let room_s = self.room.to_string_lossy().into_owned();
        git::run(&self.repo_dir, &["worktree", "remove", "--force", &room_s], self.git_bound, &[]);
        if self.room.exists() {
            let _ = std::fs::remove_dir_all(&self.room);
        }
        git::run(&self.repo_dir, &["worktree", "prune"], self.git_bound, &[]);
    }
}

/// `word` with each `{name}` of `words` put in, in one pass (a value is never read again for a name); any other brace stays.
fn put_in(word: &str, words: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find('{') {
        let tail = &rest[at + 1..];
        match words.iter().find(|(k, _)| tail.starts_with(k) && tail[k.len()..].starts_with('}')) {
            Some((k, v)) => {
                out.push_str(&rest[..at]);
                out.push_str(v);
                rest = &tail[k.len() + 1..];
            }
            None => {
                // Text up to and with the brace, kept as written.
                out.push_str(&rest[..=at]);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The land's admission of `head`: with no status reader, what the wait read stands; with one, its exit decides.
fn admit(reader: Option<&Reader>, n: u64, head: &str, when: &str, say: &mut Vec<String>) -> Result<(), Stop> {
    let Some(reader) = reader else { return Ok(()) };
    match reader.judge() {
        Ok(line) => {
            say.push(format!("fleet land: {READER_KEY} admits {} {when}: {line}", short(head)));
            Ok(())
        }
        Err(why) => Err(Stop::new("push", format!("{READER_KEY} refuses {} {when}: {why}; pull request #{n} is not merged", short(head)))),
    }
}

impl Lander {
    /// The land's push step for a github_pr project: push the lane's branch through the pre-push hook, open or reuse its
    /// pull request, wait for the status context on the exact pushed head, merge it there, and read the merge back.
    pub(super) fn pr_land(
        &self,
        p: &Pushing<'_>,
        cfg: &Config,
        base: String,
        head: String,
        row: &mut Map<String, Value>,
        say: &mut Vec<String>,
    ) -> Result<Option<End>, Stop> {
        let s = self.settings();
        let (where_, remote, branch, lane) = (p.where_, p.remote, p.branch, p.lane);
        row.insert("remote_kind".into(), json!(GITHUB_PR));
        if current_branch(where_).as_deref() != Some(lane) {
            return Err(Stop::new("lane", format!("a pull request lands a branch, and this checkout's HEAD is on none ({lane}); check out the lane's branch and land again")));
        }
        let (host, slug) = if cfg.repo.is_empty() { url_repo(p.url) } else { repo_spec(&cfg.repo) }.map_err(|why| Stop::new("remote", why))?;
        // The authorized destination is the repository the land pushes to: land.github.repo may name it where the push URL
        // is an alias, never another repository the URL plainly names.
        if let (false, Ok((h, s))) = (cfg.repo.is_empty(), url_repo(p.url)) {
            if !h.eq_ignore_ascii_case(&host) || !s.eq_ignore_ascii_case(&slug) {
                return Err(Stop::new("remote", format!("{REPO_KEY} names {host}/{slug}, but {remote} pushes to {h}/{s}; a pull request lands only in the repository the land pushes to")));
            }
        }
        let gh = Gh { cfg, cwd: where_, host, slug, lane, branch };
        if p.worktree {
            self.clean_lane(where_)?;
            let now_head = p.repo.resolve_commit("HEAD").ok().flatten();
            if now_head.as_deref() != Some(head.as_str()) {
                return Err(Stop::new("compose", "the lane HEAD moved after qualification; compose and qualify it again"));
            }
        }

        // 1. The lane's own branch, through the project's pre-push gate.
        say.push(format!(
            "fleet land: pushing {} to {remote}/{lane} for its pull request into {branch} ({KIND_KEY} {GITHUB_PR}, project {}); {}",
            short(&head),
            cfg.project,
            queue_line(p.station, p.mine)
        ));
        let t = Instant::now();
        let queue = s.push_queue.max(s.push_timeout);
        let pushed = pinned_push(where_, p.url, &format!("{head}:refs/heads/{lane}"), &[], p.seat, false, queue, s.push_timeout);
        Self::phase(row, "push", t, ());
        row.insert("push_rc".into(), json!(pushed.code));
        say.extend(pushed.lines.iter().cloned());
        if let Some(clock) = pushed.expired {
            let line = super::super::rung::push_timeout_line(clock, queue.as_secs(), s.push_timeout.as_secs(), &pushed.lines);
            say.push(line.clone());
            return Err(Stop::new("push", line));
        }
        if pushed.code != 0 {
            return Err(Stop::new("push", format!("the push of {lane} was refused: {}", rejection(&pushed.lines))));
        }
        let held = remote_ref(where_, p.url, &format!("refs/heads/{lane}"), s.git_timeout);
        if held.as_deref() != Some(head.as_str()) {
            return Err(Stop::new(
                "push",
                format!("git push exited 0, but {remote}/{lane} reads {}, not the pushed head {}; no pull request is opened on an unproven head", held.as_deref().map_or("nothing", short), short(&head)),
            ));
        }

        // 2. The pull request: the open one for this head, else a new one with the lane's log as its body.
        let title = [log_text(where_, &["log", "-1", "--no-merges", "--format=%s", &format!("{base}..{}", p.tip)], s.git_timeout), log_text(where_, &["log", "-1", "--format=%s", p.tip], s.git_timeout)]
            .into_iter()
            .find(|t| !t.is_empty())
            .unwrap_or_else(|| lane.to_owned());
        let body_path = self.pr_body(where_, &base, p.tip, lane, &head, s.git_timeout).map_err(|why| Stop::new("push", why))?;
        let t = Instant::now();
        let (number, url, reused) = gh.open_or_reuse(lane, branch, &title, &body_path).map_err(|why| Stop::new("push", why))?;
        row.insert("pr".into(), json!(number));
        row.insert("pr_url".into(), json!(url));
        say.push(format!("fleet land: pull request #{number} {} for {lane} ({url})", if reused { "is open, reused" } else { "opened" }));

        // 3. The named status on the exact head, dispatching the project's workflow once when none is posted; with a
        // status reader, the reader decides whether what was posted admits the head.
        let reader = if cfg.status_reader.is_empty() {
            None
        } else {
            let (repo, pr) = (gh.repo(), number.to_string());
            let words = [("head", head.as_str()), ("base", base.as_str()), ("lane", lane), ("branch", branch), ("pr", pr.as_str()), ("repo", repo.as_str())];
            Some(Reader::open(cfg, where_, &base, &words, &repo, s.git_timeout, s.said_chars).map_err(|why| Stop::new("push", why))?)
        };
        let waited = self.pr_wait(&gh, cfg, number, &head, lane, branch, reader.as_ref(), say);
        Self::phase(row, "status", t, ());
        waited?;

        // 4. The merge, bound to the head the status judged, and its read-back.
        let t = Instant::now();
        let mut doc = gh.view(number).map_err(|why| Stop::new("push", why))?;
        if doc.get("state").and_then(Value::as_str) == Some("MERGED") && doc.get("headRefOid").and_then(Value::as_str) != Some(head.as_str()) {
            row.insert("outcome".into(), json!("unknown:push"));
            return Err(Stop::new("push", format!("pull request #{number} was merged at another head, not the pushed {}; no landed outcome of this land is proven", short(&head))));
        }
        if doc.get("state").and_then(Value::as_str) != Some("MERGED") {
            // The reader again, right before the merge call: a negative posted since the admission refuses, nothing merged.
            admit(reader.as_ref(), number, &head, "right before the merge", say)?;
            self.andon(&[p.tip])?;
            if let Err(why) = gh.merge(number, &head, &format!("{title} (#{number})"), &body_path) {
                return Err(Stop::new("push", format!("pull request #{number} did not merge at {}: {why}", short(&head))));
            }
            doc = gh.view(number).map_err(|why| {
                row.insert("outcome".into(), json!("unknown:push"));
                Stop::new("push", format!("gh merged #{number}, then its read-back failed: {why}; remote outcome UNKNOWN"))
            })?;
        }
        Self::phase(row, "merge", t, ());
        let merged = doc.get("mergeCommit").and_then(|m| m.get("oid")).and_then(Value::as_str).filter(|o| is_oid(o)).map(str::to_owned);
        let (Some("MERGED"), Some(merged)) = (doc.get("state").and_then(Value::as_str), merged) else {
            row.insert("outcome".into(), json!("unknown:push"));
            return Err(Stop::new("push", format!("gh pr merge {number} answered, but #{number} reads {} with no merge commit; no landed outcome is proven", doc.get("state").and_then(Value::as_str).unwrap_or("no state"))));
        };
        let current = match self.destination_head(where_, remote, branch, p.url, say) {
            Ok(c) => c,
            Err(stop) => {
                row.insert("outcome".into(), json!("unknown:push"));
                return Err(stop);
            }
        };
        row.insert("remote_head".into(), json!(current));
        let holds = p.repo.is_ancestor(&merged, &current, s.walk_max, s.clock_skew).map_err(|e| Stop::new("compose", e))?;
        if !holds {
            row.insert("outcome".into(), json!("unknown:push"));
            return Err(Stop::new(
                "push",
                format!("gh reads #{number} merged as {}, but {remote}/{branch} at {} does not hold it; no landed outcome is proven", short(&merged), short(&current)),
            ));
        }
        row.insert("pushed".into(), json!(merged));
        row.insert("pr_head".into(), json!(head));
        row.insert("pushed_ts".into(), json!(super::now()));
        row.insert("outcome".into(), json!("landed"));
        say.push(format!(
            "LANDED {} on {remote}/{branch} as pull request #{number}, a {} of {} (base {})",
            short(&merged),
            cfg.merge_method,
            short(&head),
            short(&base)
        ));
        refresh_push_tracking(where_, p.repo, remote, branch, p.url, &current, s.git_timeout);
        let t = Instant::now();
        let (_, said) = shared_ff::fast_forward(&project_root(where_), branch, &merged, shared_ff::follow_detached(&self.fleet_home), s.git_timeout);
        Self::phase(row, "shared_ff", t, ());
        say.push(format!("shared-ff: {said}"));
        Ok(None)
    }

    /// The body file a pull request opens and squashes with: the lane's own commits since the trunk, then where it came from.
    fn pr_body(&self, where_: &Path, base: &str, tip: &str, lane: &str, head: &str, bound: Duration) -> Result<PathBuf, String> {
        let dir = self.state_dir(&project_root(where_)).join("github");
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let name: String = lane.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
        let mut log = log_text(where_, &["log", "--no-merges", "--format=* %s%n%n%b", &format!("{base}..{tip}")], bound);
        if log.len() > BODY_MAX_BYTES {
            let mut cut = BODY_MAX_BYTES;
            while !log.is_char_boundary(cut) {
                cut -= 1;
            }
            log.truncate(cut);
            log.push_str("\n...");
        }
        let body = format!("{log}\n\nLanded through `fleet land` ({KIND_KEY} {GITHUB_PR}) from {lane} at {tip}; the pull request's head is {head}.\n");
        let path = dir.join(format!("pr-{name}.md"));
        std::fs::write(&path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(path)
    }

    /// Wait until the pull request carries `head` and the named context reads success on `head` itself, refusing on a red
    /// status (unless a run of the dispatch workflow may still replace it), a closed or draft pull request, or the bound.
    /// With a status reader, a final status (success, or a red no run may replace) or a tree receipt only says when to ask:
    /// the reader's exit admits or refuses the head.
    #[allow(clippy::too_many_arguments)]
    fn pr_wait(&self, gh: &Gh<'_>, cfg: &Config, n: u64, head: &str, lane: &str, branch: &str, reader: Option<&Reader>, say: &mut Vec<String>) -> Result<(), Stop> {
        let ctx = cfg.status_context.as_str();
        let mut clock = super::github_pr_clock::PrWaitClock::new(cfg.status_timeout);
        let (mut dispatched, mut polls, mut told, mut receipt) = (false, 0u64, false, String::new());
        loop {
            polls += 1;
            let wake_gen = clock.mark_poll();
            let doc = gh.view(n).map_err(|why| Stop::new("push", why))?;
            match doc.get("state").and_then(Value::as_str) {
                Some("OPEN") => {}
                Some("MERGED") => return Ok(()),
                other => return Err(Stop::new("push", format!("pull request #{n} is {}; a land merges only an open one", other.unwrap_or("unreadable")))),
            }
            if doc.get("isDraft").and_then(Value::as_bool) == Some(true) {
                return Err(Stop::new("push", format!("pull request #{n} is a draft; mark it ready and land again")));
            }
            let pr_head = doc.get("headRefOid").and_then(Value::as_str).unwrap_or("");
            if pr_head == head {
                if ctx.is_empty() {
                    return admit(reader, n, head, "at admission", say);
                }
                match gh.status(head, ctx).map_err(|why| Stop::new("push", why))? {
                    Some((state, url)) if state == "success" => {
                        say.push(format!("fleet land: {ctx} is success on {} ({url})", short(head)));
                        return admit(reader, n, head, "at admission", say);
                    }
                    Some((state, url)) if state == "failure" || state == "error" => {
                        let replaceable = !cfg.dispatch_workflow.is_empty() && gh.runs_active().map_err(|why| Stop::new("push", why))?;
                        if !replaceable {
                            let red = format!("{ctx} is {state} on {} ({url})", short(head));
                            if reader.is_none() {
                                return Err(Stop::new("push", format!("{red}; pull request #{n} is not merged")));
                            }
                            // Whose red counts is the project's rule, as whose success counts is.
                            say.push(format!("fleet land: {red}; {READER_KEY} decides whose status counts"));
                            return admit(reader, n, head, "at admission", say);
                        }
                    }
                    Some(_) => {}
                    None if !cfg.dispatch_workflow.is_empty() && !dispatched => {
                        let what = gh.dispatch(lane, head, branch).map_err(|why| Stop::new("push", why))?;
                        dispatched = true;
                        say.push(format!("fleet land: no {ctx} status on {}; dispatched {what} once", short(head)));
                    }
                    None if dispatched && !cfg.tree_receipt.is_empty() && polls % RECEIPT_EVERY == 0 => {
                        // The tree is GitHub's own read of the head, and must be the tree the land composed.
                        let tree = gh.head_tree(head).map_err(|why| Stop::new("push", why))?;
                        let ours = log_text(gh.cwd, &["rev-parse", &format!("{head}^{{tree}}")], cfg.gh_timeout);
                        if tree != ours {
                            return Err(Stop::new("push", format!("GitHub reads {}'s tree as {tree}, but the land composed {}; pull request #{n} is not merged", short(head), if ours.is_empty() { "an unreadable tree" } else { &ours })));
                        }
                        let line = cfg.tree_receipt.replace("{tree}", &tree).replace("{lane}", lane).replace("{head}", head).replace("{branch}", branch);
                        match gh.tree_receipt(&line).map_err(|why| Stop::new("push", why))? {
                            Ok(run) => {
                                say.push(format!("fleet land: run {run} of {} in {} says {line:?}: this tree passed under another commit, so no {ctx} posts on {}", cfg.dispatch_workflow, gh.repo(), short(head)));
                                return admit(reader, n, head, "at admission", say);
                            }
                            Err(why) => receipt = format!("; no tree receipt {line:?} in {} runs: {why}", cfg.dispatch_workflow),
                        }
                    }
                    None => {}
                }
            }
            if clock.expired() {
                let why = if pr_head != head {
                    format!("pull request #{n}'s head reads {}, never the pushed {}, within {TIMEOUT_KEY} {} s", if pr_head.is_empty() { "nothing" } else { short(pr_head) }, short(head), cfg.status_timeout.as_secs())
                } else {
                    format!("no {ctx} status of success on {} within {TIMEOUT_KEY} {} s (a status on any other commit does not count){receipt}; pull request #{n} stays open, not merged", short(head), cfg.status_timeout.as_secs())
                };
                return Err(Stop::new("push", why));
            }
            if !told && !ctx.is_empty() {
                say.push(format!("fleet land: waiting for {ctx} on {} (pull request #{n}), every {} s for up to {} s", short(head), cfg.status_poll.as_secs(), cfg.status_timeout.as_secs()));
                told = true;
            }
            clock.wait_step(cfg.status_poll, wake_gen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_url_names_its_github_repository_in_both_spellings() {
        for url in ["git@example.invalid:acme/widgets.git", "https://example.invalid/acme/widgets", "ssh://git@example.invalid:22/acme/widgets.git/"] {
            assert_eq!(url_repo(url).unwrap(), ("example.invalid".to_owned(), "acme/widgets".to_owned()), "{url}");
        }
        for url in ["/srv/origin.git", "example.invalid:a/b/c", "file:///x/y", "git@example.invalid:../x"] {
            assert!(url_repo(url).is_err(), "{url}");
        }
        assert_eq!(pull_number("https://github.com/a/b/pull/2752\n"), Some(2752));
        assert_eq!(pull_number("no url"), None);
    }
}
