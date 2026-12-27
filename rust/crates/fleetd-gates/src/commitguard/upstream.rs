//! WHAT AN APPROVED UPSTREAM HAS PUBLISHED.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use fleetd_store::settings::{catalog::Catalog, products::Product};

use super::git::Repo;

/// The one question to an upstream; checks/pushed.go remoteWait is the like of it.
const UPSTREAM_WAIT: Duration = Duration::from_secs(20);

fn approved(global: &Path) -> Vec<String> {
    let fab_home = fleetd_infra::fabhome::for_global(global);
    match Product::fleet(global, Some(&fab_home), Catalog::shipped_fleet_arc()).lookup("judge.attribution_upstreams", None) {
        Some((fleetd_infra::pyjson::PyJson::Array(words), _)) => words.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

fn lines(repo: &Repo, args: &[&str]) -> Option<Vec<String>> {
    let o = repo.git(args);
    o.ok().then(|| o.text().lines().map(str::to_owned).collect())
}

/// Only the isolated public read can prove publication. The checkout tells us which of those commits we hold,
/// never how to contact the upstream. Returns the tips this clone holds, and how many of them it does NOT: a clone that
/// has not fetched the upstream since it moved holds none of what it published since, so its own commits read as ours.
fn live(repo: &Repo, address: &str) -> Option<(Vec<String>, usize)> {
    let published = || fleetd_infra::attribution::public_github_tips(address, UPSTREAM_WAIT);
    #[cfg(not(test))]
    let tips = published()?;
    // The whole-hook test binary stands in for fleetd. Read its bare fixtures directly, without any Git transport.
    #[cfg(test)]
    let tips = if Path::new(address).is_absolute() {
        lines(repo, &["--git-dir", address, "for-each-ref", "--format=%(objectname)", "refs/heads", "refs/tags"])?
    } else {
        published()?
    };
    let shas: std::collections::BTreeSet<String> = tips.into_iter().filter(|s| super::hostpath::is_sha(s)).collect();
    let held = super::hostpath::held_from_shas(repo, &shas);
    let unheld = shas.len().saturating_sub(held.len());
    Some((held, unheld))
}

pub(super) fn tips(repo: &Repo, global: &Path, remote: &str, url: Option<&str>) -> (Vec<String>, Option<(String, usize)>) {
    let approved = approved(global);
    let behind = std::cell::RefCell::new(None);
    let tips = fleetd_infra::attribution::other_remote_tips(
        &approved,
        Some(remote),
        url,
        || lines(repo, &["remote"]),
        |name| lines(repo, &["remote", "get-url", "--all", "--", name]),
        |name, address| {
            let found = live(repo, address)?;
            let mut at = behind.borrow_mut();
            if at.as_ref().is_none_or(|(_, n)| n < &found.1) {
                *at = Some((name.to_owned(), found.1));
            }
            drop(at);
            Some(found.0)
        },
    );
    let grafted = || repo.var("GIT_GRAFT_FILE").is_some()
        || lines(repo, &["rev-parse", "--git-path", "info/grafts"]).is_none_or(|at| at.iter().any(|p| repo.root.join(p).exists()));
    let behind = behind.into_inner();
    if (tips.is_empty() && behind.is_none()) || grafted() { (Vec::new(), None) } else { (tips, behind) }
}

pub fn main(rest: &[String], repo: &Repo, global: &Path, err: &mut dyn Write) -> i32 {
    let (remote, url) = match rest {
        [remote] => (remote, None),
        [remote, url] => (remote, Some(url.as_str())),
        _ => {
            let _ = writeln!(err, "usage: fleetd commit-guard upstream-tips REMOTE [URL]  (run by the scan of a push)");
            return 2;
        }
    };
    let (tips, behind) = tips(repo, global, remote, url);
    for tip in &tips {
        let _ = writeln!(err, "{tip}");
    }
    if let Some((name, n)) = behind.filter(|(_, n)| *n > 0) {
        let _ = writeln!(err, "{BEHIND} {}", fetch_line(&name, n));
    }
    0
}

/// The one word `fleetd commit-guard upstream-tips` prefixes its sentence of what this clone has not fetched with.
pub const BEHIND: &str = "# behind";

pub fn fetch_line(name: &str, n: usize) -> String {
    let branches = if n == 1 { "branch" } else { "branches" };
    format!("{name} has {n} {branches} this clone has not fetched: git fetch {name}, then push again")
}
