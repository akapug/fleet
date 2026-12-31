
use std::path::{Path, PathBuf};

/// The name agent-browser reads its namespace from.
pub const ENV: &str = "AGENT_BROWSER_NAMESPACE";

/// The word of the agent whose key stands at `key_file`; None when that file names no public key. Short, because the
/// word is part of a unix socket's path. Only the public half is looked at.
pub fn word(key_file: &Path) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(key_file).ok()?;
    let doc = fleetd_infra::json::decode::<serde_json::Value>(&bytes).ok()?;
    let public = doc.get("public_key_hex")?.as_str()?.get(..16)?;
    public.bytes().all(|b| b.is_ascii_hexdigit()).then(|| format!("a{}", public.to_ascii_lowercase()))
}

/// The folders agent-browser may keep `word`'s session streams in; None when no start has given the agent that word.
pub fn folders(home: &Path, word: &str) -> Option<Vec<PathBuf>> {
    let own = home.join(".agent-browser/namespaces").join(word);
    // agent-browser's own order: the runtime folder of the user's session, else beside its state.
    let runtime = [std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from), Some(PathBuf::from(format!("/run/user/{}", fleetd_infra::peer::effective_uid())))];
    let folders: Vec<_> = runtime.into_iter().flatten().map(|dir| dir.join("agent-browser/namespaces").join(word).join("run")).chain([own.join("run")]).collect();
    (own.is_dir() || folders.iter().any(|dir| dir.is_dir())).then_some(folders)
}

/// Keeps the logins an agent saved (`--session-name`) where they stand: a namespace looks for them in a folder of its
/// own, which is made a link to the shared one. Nothing is copied. What already stands there is left alone. Where nobody
/// has the program or anything of it, nothing is made: "Remove it" would leave a folder the person never asked for.
pub fn keep_logins(home: &Path, word: &str, installed: bool) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let root = home.join(".agent-browser");
    if !installed && !root.is_dir() { return Ok(()); }
    let state = root.join("namespaces").join(word).join("state");
    let own = state.join("sessions");
    if own.symlink_metadata().is_ok() { return Ok(()); }
    let mut dirs = std::fs::DirBuilder::new();
    dirs.recursive(true).mode(0o700);
    dirs.create(root.join("sessions"))?;
    dirs.create(&state)?;
    match std::os::unix::fs::symlink("../../../sessions", &own) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}
