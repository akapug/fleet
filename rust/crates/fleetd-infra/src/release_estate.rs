//! Where the release estate stands and what its folders are called: the words the release follower writes by and a
//! reader follows, here below both so that reading them ties no crate to the release engine. Each caller reads
//! [`ESTATE_ROOT_KEY`] through its own settings reader, the shipped default included, and hands the word to
//! [`expand`].
use std::path::{Path, PathBuf};

/// The catalog key naming the estate (`<root>/releases/<sha>`, `<root>/live`).
pub const ESTATE_ROOT_KEY: &str = "release.follow.estate_root";

/// The estate's own link to the release the front runs, which the skills hub reads through.
pub const LIVE_LINK: &str = "live";

/// The estate's folder of releases, one per commit.
pub const RELEASES_DIR: &str = "releases";

/// The estate's folder of releases that are tried before they are taken.
pub const STAGING_RELEASES_DIR: &str = "releases-staging";

pub fn expand(raw: &str, global: &Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    }
}
