
use std::path::PathBuf;

pub fn is_fabd_atom(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// The identity arm of computeroute.go `fabdName`. The prefix must leave room for all 52 base32 digest characters.
/// A member can request only a literal name, never supply or choose the mapped id.
pub fn literal_project(name: &str, prefix: &str) -> bool {
    is_fabd_atom(prefix) && prefix.len() + 52 <= 64 && is_fabd_atom(name) && !name.starts_with(prefix)
}

/// The project a checkout serves, and the gitident readers under it, are fleetd-infra's (one copy with the trunk keeper's
/// placement in fleetd-gates).
pub use fleetd_infra::routeread::{
    common_gitdir, normalize_remote, origin_url, project_identity, project_of, project_record_of_projects, ProjectMatch, HOPS,
};

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    fleetd_infra::fs::configwrite::expand_path(raw, None)
}
