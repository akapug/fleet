
use super::visibility::{api_with_env, valid_slug, ApiError};
use fleetd_infra::attribution::{github_slug, public_github_heads};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

/// The repository a fork was made from, and the commits its branches stand at now.
pub struct Parent {
    pub slug: String,
    pub heads: Vec<String>,
}

/// [`read`] with the caller's environment in it, or a test's stand-in: a fork's OWNER/REPO and the time there is.
pub type Read = dyn Fn(&str, Duration) -> Result<Parent, String> + Send + Sync;

/// What the parent lends to one push.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Lent {
    /// The commits at its branches that this clone holds: they and all before them are the parent's own.
    pub commits: Vec<String>,
    /// For a refusal that still stands: what the parent answered, or why none did. Empty where the push goes to no GitHub address.
    pub said: String,
}

/// GitHub's own answer: the parent of `slug`, then that repository's public branches. Err says which of the two is missing.
pub fn read(slug: &str, env: &[(String, String)], timeout: Duration) -> Result<Parent, String> {
    let began = Instant::now();
    let reply = api_with_env(&format!("repos/{slug}"), env, timeout).map_err(|e| match e {
        ApiError::NotFound => "gh is not installed here to ask GitHub".to_owned(),
        ApiError::Failed => format!("GitHub did not answer what {slug} is a fork of"),
    })?;
    let parent = parent_of(slug, &reply)?;
    let heads = public_github_heads(&format!("https://github.com/{parent}"), timeout.saturating_sub(began.elapsed()))
        .ok_or_else(|| format!("the branches of its parent {parent} did not answer"))?;
    Ok(Parent { slug: parent, heads })
}

fn parent_of(slug: &str, reply: &Value) -> Result<String, String> {
    let unread = || format!("GitHub's answer about {slug} does not read");
    if !reply["full_name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(slug)) {
        return Err(unread());
    }
    match reply["fork"].as_bool() {
        Some(true) => {}
        Some(false) => return Err(format!("GitHub names no parent of {slug}")),
        None => return Err(unread()),
    }
    let parent = reply["parent"]["full_name"].as_str().filter(|name| valid_slug(name)).ok_or_else(unread)?;
    // Whoever owns both may have put its own commit there.
    let owner = |slug: &str| slug.split('/').next().unwrap_or_default().to_ascii_lowercase();
    if owner(parent) == owner(slug) {
        return Err(format!("its parent {parent} has the same owner"));
    }
    if reply["parent"]["private"].as_bool() != Some(false) {
        return Err(format!("its parent {parent} is not public"));
    }
    Ok(parent.to_owned())
}

/// What the parent of the repository at `address`, where a push goes, lends it. `git` runs one git command in the pushing clone
/// with that input: its exit code and what it said, None where it could not run.
pub fn lent(address: &str, timeout: Duration, read: &Read, git: impl Fn(&[&str], &str) -> Option<(i32, String)>) -> Lent {
    let Some(slug) = github_slug(address) else { return Lent::default() };
    let none = |why: String| Lent { commits: Vec::new(), said: format!("A commit of the project a fork was made from passes where a branch of that project holds it; here {why}.") };
    match elsewhere(address, &slug, &git) {
        Some(false) => {}
        Some(true) => return none(format!("git's url.insteadOf sends the push to another place than {slug}")),
        None => return none("git's settings did not read".into()),
    }
    // A graft hangs a commit of ours under one of theirs. The callers leave replaced commits out of the walk themselves.
    let graft = git(&["rev-parse", "--path-format=absolute", "--git-path", "info/grafts"], "").filter(|(rc, _)| *rc == 0);
    if graft.is_none_or(|(_, at)| Path::new(at.trim_end_matches('\n')).exists()) {
        return none("this clone has a graft file, or did not say whether it has one".into());
    }
    let parent = match read(&slug, timeout) {
        Ok(parent) => parent,
        Err(why) => return none(why),
    };
    let asked: String = parent.heads.iter().map(|head| format!("{head}\n")).collect();
    let Some((0, kinds)) = git(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], &asked) else {
        return none("this clone did not say which of the parent's commits it holds".into());
    };
    let commits: Vec<String> = kinds.lines().filter_map(|row| row.strip_suffix(" commit")).map(str::to_owned).collect();
    let name = &parent.slug;
    let unread = match parent.heads.len() - commits.len() {
        0 => String::new(),
        n => format!(" {n} of them this clone has not fetched; if that commit is theirs: git fetch https://github.com/{name}.git 'refs/heads/*:refs/remotes/parent/*', then push again."),
    };
    Lent { commits, said: format!("GitHub names {name} as the parent of {slug}, and the branches of {name} that this clone holds do not have that commit.{unread}") }
}

/// Whether git's own rewriting of addresses (`url.BASE.insteadOf`, `pushInsteadOf`) leads `address` to another place than
/// `slug` on GitHub. None: the settings did not read.
fn elsewhere(address: &str, slug: &str, git: &impl Fn(&[&str], &str) -> Option<(i32, String)>) -> Option<bool> {
    let (rc, rows) = git(&["config", "-z", "--get-regexp", r"^url\..*\.(push)?insteadof$"], "")?;
    if rc == 1 {
        return Some(false); // none is set
    }
    (rc == 0).then_some(())?;
    Some(rows.split('\0').filter(|row| !row.is_empty()).any(|row| {
        let (key, from) = row.split_once('\n').unwrap_or((row, ""));
        let Some(rest) = address.strip_prefix(from) else { return false };
        let base = key.strip_prefix("url.").and_then(|key| key.rsplit_once('.')).map_or("", |(base, _)| base);
        !github_slug(&format!("{base}{rest}")).is_some_and(|to| to.eq_ignore_ascii_case(slug))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: secret: only a public parent of another owner, named by GitHub for this very repository, vouches for a commit
    #[test]
    fn only_the_public_parent_of_another_owner_counts() {
        let parent = |private: bool, name: &str| json!({"full_name": name, "private": private});
        let fork = |parent: Value| json!({"full_name": "us/widget", "fork": true, "parent": parent});
        assert_eq!(parent_of("Us/widget", &fork(parent(false, "them/widget"))), Ok("them/widget".to_owned()));
        for (reply, why) in [
            (json!({"full_name": "us/widget", "fork": false}), "names no parent"),
            (json!({"full_name": "us/widget", "fork": false, "parent": parent(false, "them/widget")}), "names no parent"),
            (json!({"full_name": "us/other", "fork": true, "parent": parent(false, "them/widget")}), "does not read"),
            (json!({"full_name": "us/widget", "parent": parent(false, "them/widget")}), "does not read"),
            (fork(Value::Null), "does not read"),
            (fork(parent(false, "them/../widget")), "does not read"),
            (fork(json!({"full_name": "them/widget"})), "not public"),
            (fork(parent(true, "them/widget")), "not public"),
            (fork(parent(false, "US/widget2")), "same owner"),
        ] {
            let said = parent_of("us/widget", &reply).expect_err(why);
            assert!(said.contains(why), "{reply}: {said}");
        }
    }
}
