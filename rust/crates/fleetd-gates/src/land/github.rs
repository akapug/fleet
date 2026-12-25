//! The forge of a project whose changes come as pull requests of GitHub (fleetd-land seams.rs [Forge]): its own client `gh`,
//! with the login it has on this machine. One bounded call a question, no prompt, and each names its repository.

use super::git;
use fleetd_land::kinds::{Fault, Oid, Project, Request, Requests};
use fleetd_land::seams::{Forge, Pull, Stands};
use serde_json::Value;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// So much is repeated of what gh said.
const SAID: usize = 300;
const FIELDS: &str = "number,url,state,isDraft,isCrossRepository,baseRefName,headRefName,headRefOid,title,body,author,mergeCommit";

struct Gh {
    conf: Requests,
    /// HOST/OWNER/NAME.
    repo: String,
}

/// None: its row says nothing of requests.
pub(super) fn of(project: &Project) -> Result<Option<Arc<dyn Forge>>, Fault> {
    let Some(conf) = project.requests.clone() else { return Ok(None) };
    let named = conf.repo.as_deref().map_or_else(|| url_repo(&project.url), repo_spec);
    let repo = named.map_err(|why| Fault(format!("the \"requests\" of {}: {why}", project.name)))?;
    Ok(Some(Arc::new(Gh { conf, repo })))
}

/// An owner or a repository, as it can stand in an address.
fn forge_name(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().all(|c| c == '.') && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn repo_spec(spec: &str) -> Result<String, String> {
    match spec.trim_end_matches('/').split('/').collect::<Vec<_>>()[..] {
        [host, owner, name] if forge_name(host) && forge_name(owner) && forge_name(name) => Ok(format!("{host}/{owner}/{name}")),
        _ => Err(format!("{spec:?} is not HOST/OWNER/NAME")),
    }
}

/// The repository of a remote: `[user@]host:owner/name.git` or `scheme://[user@]host[:port]/owner/name.git`.
fn url_repo(url: &str) -> Result<String, String> {
    let none = || format!("{url:?} names no repository of GitHub. Next: add \"repo\": \"HOST/OWNER/NAME\"");
    let (authority, path) = match url.split_once("://") {
        Some(("https" | "http" | "ssh" | "git", rest)) => rest.split_once('/'),
        Some(_) => None,
        None => url.split_once(':').filter(|(a, _)| !a.contains('/')),
    }
    .ok_or_else(none)?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next().unwrap_or(host);
    let path = path.trim_end_matches('/');
    repo_spec(&format!("{host}/{}", path.strip_suffix(".git").unwrap_or(path))).map_err(|_| none())
}

impl Gh {
    /// `gh pr VERB NUMBER` of this repository, with `input` for whatever of it reads a file "-".
    fn pr(&self, verb: &str, number: u64, rest: &[&str], input: Option<&[u8]>) -> Result<String, Fault> {
        let mut cmd = Command::new(&self.conf.client);
        cmd.args(["pr", verb, &number.to_string(), "--repo", &self.repo]).args(rest);
        self.said(cmd, &format!("gh pr {verb} {number}"), input)
    }

    /// `gh api repos/OWNER/NAME/<path>` on this repository's host.
    fn api(&self, path: &str) -> Result<String, Fault> {
        let mut parts = self.repo.split('/');
        let (Some(host), Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Err(Fault(format!("the requests repo {} is not HOST/OWNER/NAME", self.repo)));
        };
        let mut cmd = Command::new(&self.conf.client);
        cmd.args(["api", &format!("repos/{owner}/{name}/{path}"), "--hostname", host]);
        self.said(cmd, &format!("gh api {path}"), None)
    }

    /// A bounded `gh` call with the login it has here and no prompt: its answer, or the first thing it said when it ended badly.
    fn said(&self, mut cmd: Command, what: &str, input: Option<&[u8]>) -> Result<String, Fault> {
        cmd.env("GH_PROMPT_DISABLED", "1").env("GIT_TERMINAL_PROMPT", "0").env("GH_NO_UPDATE_NOTIFIER", "1").env_remove("GIT_DIR");
        let (code, out, err) = git::bounded(cmd, "gh", Duration::from_millis(self.conf.wall_ms), input);
        let out = String::from_utf8_lossy(&out);
        if code != 0 {
            let said = err.lines().chain(out.lines()).map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
            return Err(Fault(format!("{what} ended with {code}: {}", said.chars().take(SAID).collect::<String>())));
        }
        // Whatever it has to say beside an answer, it says on the other one.
        Ok(if out.trim().is_empty() { err } else { out.into_owned() })
    }
}

/// Refused is what reads otherwise than it was asked: another number, or a request of another repository.
fn read(doc: &Value, number: u64, repo: &str) -> Result<Pull, String> {
    let text = |key: &str| doc[key].as_str().ok_or_else(|| format!("no {key}"));
    let flag = |key: &str| doc[key].as_bool().ok_or_else(|| format!("no {key}"));
    let commit = |said: &Value, what: &str| said.as_str().and_then(|s| Oid::try_from(s.to_owned()).ok()).ok_or_else(|| format!("no {what}"));
    let url = text("url")?;
    if doc["number"].as_u64() != Some(number) || !url.eq_ignore_ascii_case(&format!("https://{repo}/pull/{number}")) {
        return Err(format!("another request, {url}"));
    }
    let stands = match text("state")? {
        "OPEN" => Stands::Open,
        "CLOSED" => Stands::Closed,
        "MERGED" => Stands::Merged(commit(&doc["mergeCommit"]["oid"], "commit of the merge")?),
        other => return Err(format!("a state {other:?}")),
    };
    let login = doc["author"]["login"].as_str().ok_or("no author")?;
    // The client writes a program's login as app/NAME, and a commit of it says NAME[bot].
    let author = if doc["author"]["is_bot"] == true { format!("{}[bot]", login.trim_start_matches("app/")) } else { login.to_owned() };
    Ok(Pull {
        number,
        stands,
        draft: flag("isDraft")?,
        fork: flag("isCrossRepository")?,
        base: text("baseRefName")?.to_owned(),
        branch: text("headRefName")?.to_owned(),
        head: commit(&doc["headRefOid"], "headRefOid")?,
        title: text("title")?.to_owned(),
        body: text("body")?.to_owned(),
        author,
    })
}

impl Forge for Gh {
    fn pull(&self, number: u64) -> Result<Pull, Fault> {
        let said = self.pr("view", number, &["--json", FIELDS], None)?;
        let doc = serde_json::from_str(&said).map_err(|e| e.to_string());
        doc.and_then(|doc: Value| read(&doc, number, &self.repo)).map_err(|why| Fault(format!("gh pr view {number} of {} answered {why}", self.repo)))
    }

    /// The REST answer's `.base.sha`: the same commit `baseRefOid` named, which `pr view` of gh 2.46 cannot give.
    fn onto(&self, number: u64) -> Result<Oid, Fault> {
        let said = self.api(&format!("pulls/{number}"))?;
        let doc = serde_json::from_str(&said).map_err(|e| e.to_string());
        doc.and_then(|doc: Value| {
            doc["base"]["sha"].as_str().and_then(|s| Oid::try_from(s.to_owned()).ok()).ok_or_else(|| "no base.sha".to_owned())
        }).map_err(|why| Fault(format!("gh api pulls/{number} of {} answered {why}", self.repo)))
    }

    fn merge(&self, request: &Request, head: &Oid, title: &str, body: &str) -> Result<String, Fault> {
        self.pr("merge", request.number, &["--squash", "--match-head-commit", head.as_str(), "--subject", title, "--body-file", "-"], Some(body.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_names_its_repository_or_none() {
        for url in ["dev@example.invalid:acme/shop.git", "https://example.invalid/acme/shop", "ssh://dev@example.invalid:22/acme/shop.git/"] {
            assert_eq!(url_repo(url), Ok("example.invalid/acme/shop".into()), "{url}");
        }
        for url in ["/work/shop.git", "file:///work/shop.git", "https://example.invalid/shop", "-o/x:y/z"] {
            assert!(url_repo(url).is_err(), "{url}");
        }
    }
}
