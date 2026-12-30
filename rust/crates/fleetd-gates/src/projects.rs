//! The projects of this machine with their checkouts and trunks, for the keepers that read every one of them: the registry's
//! projects, with the trunk a row of `land.next.projects` names.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

/// The number a project's lead set for itself (`<fab home>/<project>/settings.json`), else the one for all (`_global`); None:
/// neither is set, or neither reads, and the reader takes the shipped default.
pub fn number(fab_home: &Path, name: &str, key: &str) -> Option<f64> {
    let of = |folder: &str| -> Option<f64> {
        let raw = fleetd_infra::fs::read_regular(&fab_home.join(folder).join("settings.json")).ok()?;
        serde_json::from_slice::<Value>(&raw).ok()?[key].as_f64()
    };
    of(name).or_else(|| of("_global"))
}

impl Project {
    fn git(&self, args: &[&str]) -> Result<String, String> {
        let mut git = std::process::Command::new("git");
        git.arg("-C").arg(&self.checkout).args(args).env("GIT_NO_LAZY_FETCH", "1").env("GIT_CONFIG_GLOBAL", "/dev/null");
        let out = git.output().map_err(|e| format!("git did not start: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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
