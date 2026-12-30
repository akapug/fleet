
use std::path::PathBuf;

pub fn is_fabd_atom(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// The bare seat name a holder names, or `None` for free text: a plain atom (`seat`), or a helper under one
/// (`seat/adc4`, `seat/helper/id`) where every slash-separated piece is an atom.
pub fn holder_seat(holder: &str) -> Option<&str> {
    if is_fabd_atom(holder) { return Some(holder); }
    let (seat, rest) = holder.split_once('/')?;
    (is_fabd_atom(seat) && !rest.is_empty() && rest.split('/').all(is_fabd_atom)).then_some(seat)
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
