//! The projects of this machine with their checkouts and trunks, for the keepers that read every one of them: the registry's
//! projects, with the trunk a row of `land.next.projects` names.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One registered project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub checkout: PathBuf,
    /// The trunk its landing row names; None: it has no row, or the row names none.
    pub trunk: Option<String>,
    /// It lands through the door (`land.next.on`).
    pub lands: bool,
    /// The words its landing row runs its tests with, one line; empty: it has no row.
    pub tests: String,
}

/// Every registered project, by name. Err says why the registry did not read: a keeper then names that, and reads nobody.
pub fn all(global: &Path) -> Result<Vec<Project>, String> {
    let doc = |name: &str| -> Option<Value> { serde_json::from_slice(&fleetd_infra::fs::read_regular(&global.join(name)).ok()?).ok() };
    let registry = doc("registry.json").ok_or("the registry of projects did not read")?;
    let settings = doc("settings.json").unwrap_or_default();
    let words = |key: &str| -> Vec<String> { settings[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() };
    let rows: BTreeMap<String, Value> = words("land.next.projects")
        .iter()
        .filter_map(|row| {
            let (name, said) = row.split_once('=')?;
            Some((name.trim().to_owned(), serde_json::from_str::<Value>(said).ok()?))
        })
        .collect();
    let landing = words("land.next.on");
    let mut all: Vec<Project> = registry["projects"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, record)| {
            let checkout = PathBuf::from(record["path"].as_str()?);
            let row = rows.get(name);
            let trunk = row.and_then(|r| r["trunk"].as_str()).map(str::to_owned);
            let tests = row.and_then(|r| r["tests"].as_array()).into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
            checkout.join(".git").is_dir().then(|| Project { name: name.clone(), checkout, trunk, lands: landing.contains(name), tests })
        })
        .collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

impl Project {
    fn git(&self, args: &[&str]) -> Result<String, String> {
        let mut git = std::process::Command::new("git");
        git.arg("-C").arg(&self.checkout).args(args)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        let out = fleetd_infra::child::bounded(&mut git, None, GIT_TIMEOUT).map_err(|e| format!("git did not start: {e}"))?;
        if !out.finished() {
            return Err(format!("git ran past its bound of {} s and was stopped", GIT_TIMEOUT.as_secs()));
        }
        if !out.ok() {
            return Err(out.err_text().trim().to_owned());
        }
        Ok(out.out_text())
    }

    /// The ref of its main that moved last: the trunk its row names (else `main`, else `master`), here or at any remote, for a
    /// checkout's own branch and its remote's may each stand behind.
    pub fn trunk_ref(&self) -> Result<String, String> {
        let names: Vec<&str> = self.trunk.as_deref().map_or_else(|| vec!["main", "master"], |t| vec![t]);
        for name in &names {
            let (here, there) = (format!("refs/heads/{name}"), format!("refs/remotes/*/{name}"));
            let said = self.git(&["for-each-ref", "--sort=-committerdate", "--count=1", "--format=%(refname)", &here, &there])?;
            if let Some(found) = said.lines().next() {
                return Ok(found.to_owned());
            }
        }
        Err(format!("no ref named {}", names.join(" or ")))
    }

    /// The files on its main.
    pub fn files(&self) -> Result<std::collections::BTreeSet<String>, String> {
        let trunk = self.trunk_ref()?;
        Ok(self.git(&["ls-tree", "-r", "--name-only", &trunk])?.lines().map(str::to_owned).collect())
    }

    /// When each first-parent commit of its main was made, since `since` (epoch seconds): one for each landed change.
    pub fn landed_since(&self, since: i64) -> Result<Vec<i64>, String> {
        let trunk = self.trunk_ref()?;
        let said = self.git(&["log", "--first-parent", &format!("--since=@{since}"), "--format=%ct", &trunk])?;
        Ok(said.lines().filter_map(|l| l.trim().parse().ok()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The keeper's reads answer through the bounded, prompt-silent git: a checkout's trunk, files and landings.
    #[test]
    fn a_projects_git_reads_answer_inside_their_bound() {
        let root = std::env::temp_dir().join(format!("g5-projgit-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let repo = root.join("store");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "one"]);
        let project = Project { name: "store".into(), checkout: repo, trunk: None, lands: false, tests: String::new() };
        assert_eq!(project.trunk_ref().unwrap(), "refs/heads/main");
        assert!(project.files().unwrap().contains("a.txt"));
        assert_eq!(project.landed_since(0).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
