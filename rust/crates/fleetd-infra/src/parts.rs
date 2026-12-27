//! The one key above each optional part a person may already have elsewhere. The older keys stay beneath it as
//! details. A word that is absent or unknown reads as the shipped default.

/// `web`, `ntfy`, `both` (shipped), `proven` (by kind, [`crate::pushproof`]) or `none`: how a message reaches the
/// owner's phone.
pub const PHONE: &str = "notify.phone";
/// `ours` (shipped), `theirs` or `none`: whose model proxy the box runs.
pub const PROXY: &str = "proxy.provider";
/// `on` (shipped) or `none`: whether fleet asks for new releases.
pub const RELEASE: &str = "release.watch";

pub fn phone_web(word: Option<&str>) -> bool {
    !matches!(word, Some("ntfy" | "none"))
}

pub fn phone_ntfy(word: Option<&str>) -> bool {
    !matches!(word, Some("web" | "none"))
}

/// Whether fleet starts, watches and restarts a proxy.
pub fn own_proxy(word: Option<&str>) -> bool {
    !matches!(word, Some("theirs" | "none"))
}

pub fn watch_releases(word: Option<&str>) -> bool {
    word != Some("none")
}
