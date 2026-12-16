//! `hostprojects` — the projects a pane host keeps whose folder is gone, counted and removed through the host's own call.
//!
//! WHY. Orca keeps a project (a repo or folder in its sidebar) after its folder is deleted, and nothing removed one: a
//! lane room or seat worktree that work-gc collected left its project behind. By 12-13 five such projects sat in Orca, one
//! scanning 2140 phantom workspaces; meta removed them by hand over the renderer (owner 12-13: "make sure all of this is
//! removed by agent-hand"). gen3 and gen5 never had a reader or a remover for Orca projects (`git grep removeForHost`:
//! none in either); `PaneHost::worktree_inventory` reads panes, never projects.
//!
//! WHAT IT DOES. [`sweep`] reads the host's projects ([`PaneHost::projects`]), names each whose folder this box proves
//! absent ([`folder_gone`]), and, asked to, removes each one by the host's own remove call
//! ([`PaneHost::remove_project`]: Orca's runtime `repo.rm`, the function its Remove button reaches). It never removes a
//! project whose folder exists or does not read, nor one on another execution host, never edits the host's state files,
//! and proves each removal by a fresh list. `seats.orca_prune_missing_projects` governs it ([`Mode`]); the gc loop's
//! `orca-projects` step and `fleet seat close` run it, and `fleet doctor` counts what it would remove.

use crate::host::{HostError, PaneHost, Project};
use std::path::Path;

/// The setting that governs the sweep: `on` removes, `report` lists, `off` reads nothing.
pub const MODE_KEY: &str = "seats.orca_prune_missing_projects";

/// What a sweep may do (`seats.orca_prune_missing_projects`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Remove each project whose folder is gone.
    On,
    /// Read and name them; remove nothing.
    Report,
    /// Read nothing.
    Off,
}

impl Mode {
    /// The mode a setting's word names; `None` for any other word.
    pub fn parse(word: &str) -> Option<Mode> {
        match word.trim() {
            "on" => Some(Mode::On),
            "report" => Some(Mode::Report),
            "off" => Some(Mode::Off),
            _ => None,
        }
    }

    /// The setting's word for this mode.
    pub fn word(self) -> &'static str {
        match self {
            Mode::On => "on",
            Mode::Report => "report",
            Mode::Off => "off",
        }
    }
}

/// The mode a setting read names. A read that fails or a word that is not a mode is `report` (nothing is removed on an
/// unread setting), with the line that says why.
pub fn mode_of(read: Result<String, String>) -> (Mode, Option<String>) {
    match read {
        Ok(word) => match Mode::parse(&word) {
            Some(mode) => (mode, None),
            None => (Mode::Report, Some(format!("{MODE_KEY} is {word:?}, not on, report or off; read as report"))),
        },
        Err(why) => (Mode::Report, Some(format!("{MODE_KEY} did not read ({why}); read as report"))),
    }
}

/// One sweep's outcome.
#[derive(Debug, Default, Clone)]
pub struct Swept {
    /// How many projects the host listed; `None` when it keeps none or the list did not read.
    pub projects: Option<usize>,
    /// The projects whose folder this box proves absent.
    pub missing: Vec<Project>,
    /// The projects removed and proven gone from a fresh list.
    pub removed: Vec<Project>,
    /// The projects a removal was asked for and did not prove, each with why.
    pub failed: Vec<(Project, String)>,
    /// Why the project list did not read (the count is UNKNOWN), when it did not.
    pub unread: Option<String>,
    /// What the sweep says, one line each.
    pub lines: Vec<String>,
}

impl Swept {
    /// A sweep that read nothing, and why (no host here, the setting is off).
    pub fn nothing(why: impl Into<String>) -> Swept {
        Swept { lines: vec![why.into()], ..Swept::default() }
    }

    /// A sweep whose host did not answer, and why: the count is UNKNOWN.
    pub fn unread(why: impl Into<String>) -> Swept {
        let why = why.into();
        Swept { lines: vec![format!("orca-projects: UNKNOWN, the project list did not read ({why})")], unread: Some(why), ..Swept::default() }
    }
}

/// Whether this box proves `path`'s folder absent: an absolute path whose own entry (a symlink not followed) answers
/// NotFound. Any other answer (it exists, it is not absolute, it does not read) is not proof, so the project stays.
pub fn folder_gone(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute() && matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// The `(path, why)` line a project carries in a report.
fn named(project: &Project) -> String {
    format!("{} ({}, id {})", project.path, project.name, project.id)
}

/// Read `host`'s projects and name each whose folder is gone; with `remove`, remove each one through the host's own
/// remove call, re-proving the folder absent just before, then prove every removal by a fresh list.
pub fn sweep(host: &dyn PaneHost, remove: bool, gone: &dyn Fn(&str) -> bool) -> Swept {
    let listed = match host.projects() {
        None => return Swept::nothing(format!("orca-projects: the pane host {} keeps no projects", host.name())),
        // No running Orca answers here: nobody sees its sidebar now, and the next sweep with one running reads it.
        Some(Err(err)) if err.code() == Some("runtime_unavailable") => {
            return Swept::nothing(format!("orca-projects: nothing read, no running {} answers here ({err})", host.name()))
        }
        Some(Err(err)) => return Swept::unread(err.to_string()),
        Some(Ok(listed)) => listed,
    };
    let mut got = Swept { projects: Some(listed.len()), ..Swept::default() };
    got.missing = listed.into_iter().filter(|p| p.remote.is_none() && gone(&p.path)).collect();
    if remove {
        let mut asked = Vec::new();
        for project in &got.missing {
            if !gone(&project.path) {
                got.lines.push(format!("orca-projects: kept {}: its folder is back", named(project)));
                continue;
            }
            match host.remove_project(&project.id) {
                Ok(()) => asked.push(project.clone()),
                Err(err) => got.failed.push((project.clone(), err.to_string())),
            }
        }
        if !asked.is_empty() {
            match host.projects() {
                Some(Ok(fresh)) => {
                    for project in asked {
                        if fresh.iter().any(|p| p.id == project.id) {
                            got.failed.push((project, "still listed after its removal".to_owned()));
                        } else {
                            got.removed.push(project);
                        }
                    }
                }
                Some(Err(err)) => {
                    let why = format!("removal asked, unproven: the project list did not re-read ({err})");
                    got.failed.extend(asked.into_iter().map(|p| (p, why.clone())));
                }
                None => got.failed.extend(asked.into_iter().map(|p| (p, "removal asked, unproven: the host lists no projects".to_owned()))),
            }
        }
    }
    for project in &got.removed {
        got.lines.push(format!("orca-projects: removed {}: its folder is gone", named(project)));
    }
    for (project, why) in &got.failed {
        got.lines.push(format!("orca-projects: did not remove {}: {why}", named(project)));
    }
    if !remove {
        for project in &got.missing {
            got.lines.push(format!("orca-projects: would remove {}: its folder is gone", named(project)));
        }
    }
    got.lines.push(format!(
        "orca-projects: {} projects, {} with a missing folder, {} removed, {} not removed",
        got.projects.unwrap_or(0),
        got.missing.len(),
        got.removed.len(),
        got.failed.len()
    ));
    got
}

/// The sweep's result as a remover sees it: a removal that failed or a list that did not read.
pub fn faulted(got: &Swept) -> bool {
    got.unread.is_some() || !got.failed.is_empty()
}

/// The sweep of a host that would not build: UNKNOWN, naming why.
pub fn host_unread(err: &HostError) -> Swept {
    Swept::unread(format!("the pane host did not build: {err}"))
}
