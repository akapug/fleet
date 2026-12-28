//! The page draws the words through [`fleetd_infra::teamstyle::title_for`] and knows no style by name. A style is a
//! small data file of posts beside the real agents, never rules, skills, rights, hooks or settings; it is picked by
//! `fleet.team_style`, never through `fleet.culture`.

use fleetd_infra::teamstyle;
use std::path::Path;

/// The styles that carry a `style.json`, own ones first (own ones win over shipped ones of one name), then the
/// setting's pick. A reading that does not read is empty: the row stands and names no style to pick.
pub(crate) fn choices(global: &Path) -> Vec<String> {
    choices_at(global, teamstyle::release_root().as_deref())
}

/// [`choices`] with the release root named, so a test (and any caller that already read the release once) passes the
/// environment and paths explicitly instead of setting a process-wide variable.
pub(crate) fn choices_at(global: &Path, rel: Option<&Path>) -> Vec<String> {
    let mut names: Vec<String> = teamstyle::listed(global, rel).into_iter().map(|(n, _)| n).collect();
    let pick = teamstyle::chosen(global);
    if !names.contains(&pick) {
        names.push(pick);
    }
    names.sort();
    names.dedup();
    names
}

