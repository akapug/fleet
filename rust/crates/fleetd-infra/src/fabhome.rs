//! The fab home a process names: the one answer to "which fab is this process's?" Every gen5 reader asks it here (gen3
//! `fleetd/fleethome.py` `resolve_fab`, the client's `envhome.FabHome`, which change to this same rule together).
//!
//! 1. `FAB_HOME` set and not empty: that path, user-expanded and absolute.
//! 2. Else a named fleet home (`FLEET_HOME`, else `MELD_HOME`; the first one SET decides, so a set but empty FLEET_HOME
//!    never falls through to MELD_HOME) that is the same directory as `<HOME>/.fleet` (spelling, else realpath):
//!    `<HOME>/.fab`. The default fleet's fab lives beside it, where registry-authored.json, nodes.toml and the
//!    visibility cache are; until 12-09 a hub process that named only `FLEET_HOME=~/.fleet` read them under ~/.fleet.
//! 3. Else a named non-default fleet home: that fleet home, so a sandboxed fleet keeps fab inside it.
//! 4. Else `<HOME>/.fab`; None when HOME is unset or empty.
//!
//! A caller whose fleet home comes from its own global dir rather than the environment asks `beside`: the same legs with
//! that fleet home in leg 2/3's place. A front composition and the seat starts that must read its fab ask `composed`
//! (gen3 `compose.homes`, a separate rule gen3 keeps): FAB_HOME, else the `.fab` beside the fleet home. The two agree
//! for the default fleet home (`<HOME>/.fleet` -> `<HOME>/.fab`) and differ only for a non-default one, which
//! `beside` keeps fab inside and `composed` puts beside.
use std::path::{Component, Path, PathBuf};

/// The name that pins fab's home outright.
pub const FAB_ENV: &str = "FAB_HOME";
/// The names a process's environment sets its fleet home by, in rank order.
pub const HOME_ENV: [&str; 2] = ["FLEET_HOME", "MELD_HOME"];
/// The default fleet home under a user's home.
pub const FLEET_ROOT: &str = ".fleet";
/// fab's root under a user's home.
pub const FAB_ROOT: &str = ".fab";

/// The rule over values already read: `fab_home` (FAB_HOME), the fleet home (named or derived), `home` (HOME) and the
/// working directory a relative value is made absolute against (None: left relative).
pub fn resolve(fab_home: Option<&str>, fleet_home: Option<&Path>, home: Option<&str>, cwd: Option<&Path>) -> Option<PathBuf> {
    let home = home.filter(|h| !h.is_empty());
    if let Some(pinned) = fab_home.filter(|v| !v.is_empty()) {
        return Some(absolute(pinned, home, cwd));
    }
    if let Some(fleet) = fleet_home.filter(|p| !p.as_os_str().is_empty()) {
        let fleet = absolute_path(fleet, cwd);
        if let Some(h) = home {
            if same(&fleet, &absolute(h, None, cwd).join(FLEET_ROOT)) {
                return Some(absolute(h, None, cwd).join(FAB_ROOT));
            }
        }
        return Some(fleet);
    }
    home.map(|h| absolute(h, None, cwd).join(FAB_ROOT))
}

/// The fleet home value an environment names: FLEET_HOME when SET (even empty), else MELD_HOME; "" when neither or empty.
pub fn named(env: &dyn Fn(&str) -> Option<String>) -> String {
    HOME_ENV.iter().find_map(|k| env(k)).unwrap_or_default()
}

/// The fab home the environment `env` names (a caller's environ, or this process's through `fab_home`).
pub fn fab_home_in(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let home = env("HOME");
    let cwd = std::env::current_dir().ok();
    let named = named(env);
    let fleet = (!named.is_empty()).then(|| absolute(&named, home.as_deref().filter(|h| !h.is_empty()), cwd.as_deref()));
    resolve(env(FAB_ENV).as_deref(), fleet.as_deref(), home.as_deref(), cwd.as_deref())
}

/// The fab home this process's environment names.
pub fn fab_home() -> Option<PathBuf> {
    fab_home_in(&process_env)
}

/// Relative path of a fab home's box client binding (`fabd.box_client_root` default).
const BOX_CLIENT_REL: &str = "_global/fabd-client/fabd-client.json";

/// The fab home a child `fab` client (`fab capacity --json`, `fab status --json`, `fab nodes`)
/// should read from `env`: [`fab_home_in`], except when `FAB_HOME` is unset/empty, the resolved
/// sibling `<HOME>/.fab` holds no box client (`_global/fabd-client/fabd-client.json`), and the
/// named fleet home (`FLEET_HOME`/`MELD_HOME`, e.g. staging's `<home>/.fleet`) holds one.
fn client_fab_home_in(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let resolved = fab_home_in(env)?;
    if env(FAB_ENV).is_some_and(|v| !v.is_empty()) || resolved.join(BOX_CLIENT_REL).is_file() {
        return Some(resolved);
    }
    let fleet_env = named(env);
    if !fleet_env.is_empty() {
        let home = env("HOME");
        let cwd = std::env::current_dir().ok();
        let fleet = absolute(&fleet_env, home.as_deref().filter(|h| !h.is_empty()), cwd.as_deref());
        if fleet.join(BOX_CLIENT_REL).is_file() {
            return Some(fleet);
        }
    }
    Some(resolved)
}

/// The fab home a child `fab` client should read for this process's environment.
pub fn client_fab_home() -> Option<PathBuf> {
    client_fab_home_in(&process_env)
}

/// The fab home beside `fleet_home`, a fleet home the caller derived itself (from its global dir), under this process's
/// FAB_HOME and HOME: FAB_HOME, else `<HOME>/.fab` when `fleet_home` is `<HOME>/.fleet`, else `fleet_home`.
pub fn beside(fleet_home: &Path) -> PathBuf {
    beside_in(fleet_home, &process_env)
}

/// As `beside`, over the environment `env`.
pub fn beside_in(fleet_home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let cwd = std::env::current_dir().ok();
    resolve(env(FAB_ENV).as_deref(), Some(fleet_home), env("HOME").as_deref(), cwd.as_deref())
        .unwrap_or_else(|| fleet_home.to_path_buf())
}

/// gen3 `compose.homes`: the fab home a composition over `fleet_home` reads, under this process's FAB_HOME: FAB_HOME
/// when set and not empty, else the `.fab` beside `fleet_home` (`<fleet_home>/.fab` for a root without a parent).
pub fn composed(fleet_home: &Path) -> PathBuf {
    composed_in(fleet_home, &process_env)
}

/// Resolve `FAB_HOME` from `env` through [`absolute`], or `fallback` when unset/empty.
pub fn pinned_in(fallback: impl FnOnce() -> PathBuf, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    env(FAB_ENV)
        .filter(|v| !v.is_empty())
        .map(|pinned| {
            let home = env("HOME");
            let cwd = std::env::current_dir().ok();
            absolute(&pinned, home.as_deref().filter(|h| !h.is_empty()), cwd.as_deref())
        })
        .unwrap_or_else(fallback)
}

/// As `composed`, over the environment `env`.
pub fn composed_in(fleet_home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    pinned_in(|| fleet_home.parent().map_or_else(|| fleet_home.join(FAB_ROOT), |p| p.join(FAB_ROOT)), env)
}

/// Resolve fab's home for a global dir (`<fleet_home>/_global` -> [`composed_in`], opaque dir -> `FAB_HOME` via
/// [`absolute`] else `<global>/.fab`), shared by `SettingsDuty::new` and `ReplicaDuty::new`.
pub fn for_global_in(global: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match (global.file_name().and_then(|n| n.to_str()) == Some("_global")).then(|| global.parent()).flatten() {
        Some(home) => composed_in(home, env),
        None => pinned_in(|| global.join(FAB_ROOT), env),
    }
}

/// As [`for_global_in`], over the process environment.
pub fn for_global(global: &Path) -> PathBuf {
    for_global_in(global, &process_env)
}

/// This process's environment as a lookup: a value that is not UTF-8 is read lossily.
pub fn process_env(key: &str) -> Option<String> {
    std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
}

/// Whether two homes are one directory: the same spelling, else their real paths agree (a path that does not resolve
/// compares as spelled).
pub fn same(a: &Path, b: &Path) -> bool {
    a == b || realpath_lossy(a) == realpath_lossy(b)
}

fn realpath_lossy(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// posixpath.abspath(expanduser(value)): "~" and "~/..." through `home` (no HOME keeps the literal), then joined to
/// `cwd` when relative, then normalized lexically.
pub fn absolute(value: &str, home: Option<&str>, cwd: Option<&Path>) -> PathBuf {
    let expanded = match (value.strip_prefix('~'), home.filter(|h| !h.is_empty())) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => {
            let joined = format!("{}{rest}", h.trim_end_matches('/'));
            PathBuf::from(if joined.is_empty() { "/".to_owned() } else { joined })
        }
        _ => PathBuf::from(value),
    };
    absolute_path(&expanded, cwd)
}

fn absolute_path(p: &Path, cwd: Option<&Path>) -> PathBuf {
    let joined = match cwd {
        Some(base) if p.is_relative() => base.join(p),
        _ => p.to_path_buf(),
    };
    normalize(&joined)
}

/// posixpath.normpath: drop "." and repeated or trailing separators, fold ".." lexically (never past the root).
fn normalize(p: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) => {}
                _ => stack.push(Component::ParentDir),
            },
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return PathBuf::from(if p.is_absolute() { "/" } else { "." });
    }
    let mut out = PathBuf::new();
    for c in stack {
        out.push(c.as_os_str());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |k: &str| map.get(k).cloned()
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("g5fabhome-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join(".fab/_global")).unwrap();
            std::fs::create_dir_all(dir.join(".fleet/_global")).unwrap();
            Scratch(dir)
        }
        fn s(&self) -> String { self.0.to_string_lossy().into_owned() }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// Leg 1: FAB_HOME wins over every other name, user-expanded and made absolute; an absolute value comes back as spelled.
    #[test]
    fn leg1_fab_home_pins() {
        let env = env_of(&[("FAB_HOME", "/pinned/fab"), ("FLEET_HOME", "/h/.fleet"), ("HOME", "/h")]);
        assert_eq!(fab_home_in(&env), Some(PathBuf::from("/pinned/fab")));
        let env = env_of(&[("FAB_HOME", "~/fab"), ("HOME", "/h")]);
        assert_eq!(fab_home_in(&env), Some(PathBuf::from("/h/fab")));
        assert_eq!(resolve(Some("rel/fab"), None, Some("/h"), Some(Path::new("/cwd"))), Some(PathBuf::from("/cwd/rel/fab")));
        // A set but empty FAB_HOME is unset.
        let env = env_of(&[("FAB_HOME", ""), ("HOME", "/h")]);
        assert_eq!(fab_home_in(&env), Some(PathBuf::from("/h/.fab")));
    }

    /// Leg 2, tooth (a): no FAB_HOME, FLEET_HOME is <HOME>/.fleet, so fab is <HOME>/.fab, never the fleet home.
    #[test]
    fn leg2_default_fleet_home_reads_fab_beside_it() {
        let tmp = Scratch::new("leg2");
        let fleet = format!("{}/.fleet", tmp.s());
        let env = env_of(&[("FLEET_HOME", &fleet), ("HOME", &tmp.s())]);
        assert_eq!(fab_home_in(&env), Some(tmp.0.join(".fab")));
        // MELD_HOME names it when FLEET_HOME is absent; a trailing slash is the same spelling.
        let env = env_of(&[("MELD_HOME", &format!("{fleet}/")), ("HOME", &tmp.s())]);
        assert_eq!(fab_home_in(&env), Some(tmp.0.join(".fab")));
        // ~ spelling of the default.
        let env = env_of(&[("FLEET_HOME", "~/.fleet"), ("HOME", &tmp.s())]);
        assert_eq!(fab_home_in(&env), Some(tmp.0.join(".fab")));
        // A link to <HOME>/.fleet is the same directory by realpath.
        let link = tmp.0.join("fleet-link");
        std::os::unix::fs::symlink(tmp.0.join(".fleet"), &link).unwrap();
        let env = env_of(&[("FLEET_HOME", &link.to_string_lossy()), ("HOME", &tmp.s())]);
        assert_eq!(fab_home_in(&env), Some(tmp.0.join(".fab")));
        // The path-derived form agrees.
        assert_eq!(beside_in(&tmp.0.join(".fleet"), &env_of(&[("HOME", &tmp.s())])), tmp.0.join(".fab"));
    }

    /// Leg 3, tooth (b): a named non-default fleet home keeps fab inside it, even when <HOME>/.fab exists.
    #[test]
    fn leg3_sandbox_fleet_home_keeps_fab_inside() {
        let tmp = Scratch::new("leg3");
        let env = env_of(&[("FLEET_HOME", "/some/sandbox"), ("HOME", &tmp.s())]);
        assert_eq!(fab_home_in(&env), Some(PathBuf::from("/some/sandbox")));
        // A set but empty FLEET_HOME is named (the default), never falling through to MELD_HOME.
        let env = env_of(&[("FLEET_HOME", ""), ("MELD_HOME", "/meld"), ("HOME", "/h")]);
        assert_eq!(fab_home_in(&env), Some(PathBuf::from("/h/.fab")));
        // FLEET_HOME decides over MELD_HOME.
        let env = env_of(&[("FLEET_HOME", "/sand"), ("MELD_HOME", "/h/.fleet"), ("HOME", "/h")]);
        assert_eq!(fab_home_in(&env), Some(PathBuf::from("/sand")));
        // Another user's .fleet is not this HOME's default.
        assert_eq!(beside_in(Path::new("/estate/.fleet"), &env_of(&[("HOME", "/h")])), PathBuf::from("/estate/.fleet"));
        // No HOME: a named fleet home is that home.
        assert_eq!(resolve(None, Some(Path::new("/x/.fleet")), None, None), Some(PathBuf::from("/x/.fleet")));
    }

    /// Leg 4: nothing named is <HOME>/.fab; no HOME is no answer.
    #[test]
    fn leg4_nothing_named_is_home_fab() {
        assert_eq!(fab_home_in(&env_of(&[("HOME", "/h")])), Some(PathBuf::from("/h/.fab")));
        assert_eq!(fab_home_in(&env_of(&[])), None);
        assert_eq!(fab_home_in(&env_of(&[("HOME", "")])), None);
    }

    /// The composition rule: FAB_HOME, else beside; it agrees with leg 2 for the default fleet home.
    #[test]
    fn composed_is_fab_beside_the_fleet_home() {
        let h = env_of(&[("HOME", "/h")]);
        assert_eq!(composed_in(Path::new("/h/.fleet"), &h), PathBuf::from("/h/.fab"));
        assert_eq!(composed_in(Path::new("/h/.fleet"), &h), beside_in(Path::new("/h/.fleet"), &h));
        assert_eq!(composed_in(Path::new("/t/x/.fleet"), &h), PathBuf::from("/t/x/.fab"));
        assert_eq!(composed_in(Path::new("/t/x/.fleet"), &env_of(&[("FAB_HOME", "/pin")])), PathBuf::from("/pin"));
        assert_eq!(composed_in(Path::new("/"), &h), PathBuf::from("/.fab"));
    }

    #[test]
    fn normalize_is_posix_normpath() {
        assert_eq!(normalize(Path::new("/a/./b//c/../d/")), PathBuf::from("/a/b/d"));
        assert_eq!(normalize(Path::new("/../a")), PathBuf::from("/a"));
        assert_eq!(normalize(Path::new("/a/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("a/../..")), PathBuf::from(".."));
        assert_eq!(normalize(Path::new("a/..")), PathBuf::from("."));
        assert_eq!(normalize(Path::new("a/../b")), PathBuf::from("b"));
        assert_eq!(normalize(Path::new("x/y/../../z")), PathBuf::from("z"));
        assert_eq!(normalize(Path::new("../../a")), PathBuf::from("../../a"));
        assert_eq!(normalize(Path::new("../..")), PathBuf::from("../.."));
        assert_eq!(normalize(Path::new(".")), PathBuf::from("."));
        assert_eq!(normalize(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn client_fab_home_prefers_box_client_binding_without_breaking_hub_or_sandbox() {
        let tmp = Scratch::new("client-box");
        let h = tmp.s();
        let fleet = tmp.0.join(".fleet");
        let fab = tmp.0.join(".fab");
        let isolated = tmp.0.join("isolated");
        let other = tmp.0.join("other");
        std::fs::create_dir_all(isolated.join("_global")).unwrap();
        std::fs::create_dir_all(other.join("_global/fabd-client")).unwrap();
        std::fs::write(other.join(BOX_CLIENT_REL), "{}").unwrap();
        let fleet_s = fleet.to_string_lossy().into_owned();
        let isolated_s = isolated.to_string_lossy().into_owned();
        let other_s = other.to_string_lossy().into_owned();
        // Neither dir holds a box client yet: keeps <HOME>/.fab (leg 2).
        let env = env_of(&[("HOME", &h), ("FLEET_HOME", &fleet_s)]);
        assert_eq!(client_fab_home_in(&env), Some(fab.clone()));
        // Staging layout: box client lives under <HOME>/.fleet only -> picks <HOME>/.fleet.
        std::fs::create_dir_all(fleet.join("_global/fabd-client")).unwrap();
        std::fs::write(fleet.join(BOX_CLIENT_REL), "{}").unwrap();
        assert_eq!(client_fab_home_in(&env), Some(fleet));
        // Explicit FAB_HOME always wins even when the pinned dir lacks a box client.
        let pinned = env_of(&[("HOME", &h), ("FLEET_HOME", &fleet_s), ("FAB_HOME", &isolated_s)]);
        assert_eq!(client_fab_home_in(&pinned), Some(isolated.clone()));
        // Isolated non-default FLEET_HOME never leaks onto <HOME>/.fab.
        let sandbox = env_of(&[("HOME", &h), ("FLEET_HOME", &isolated_s)]);
        assert_eq!(client_fab_home_in(&sandbox), Some(isolated));
        // Set-but-empty FLEET_HOME does not fall through to MELD_HOME even when MELD_HOME has a box client.
        let empty_fh = env_of(&[("HOME", &h), ("FLEET_HOME", ""), ("MELD_HOME", &other_s)]);
        assert_eq!(client_fab_home_in(&empty_fh), Some(fab.clone()));
        // Hub layout: once <HOME>/.fab holds a box client, <HOME>/.fab wins even if <HOME>/.fleet also has one.
        std::fs::create_dir_all(fab.join("_global/fabd-client")).unwrap();
        std::fs::write(fab.join(BOX_CLIENT_REL), "{}").unwrap();
        assert_eq!(client_fab_home_in(&env), Some(fab));
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn absolute_treats_empty_home_as_unset_and_keeps_root_home() {
        assert_eq!(
            absolute("~/fab", Some(""), Some(Path::new("/cwd"))),
            PathBuf::from("/cwd/~/fab")
        );
        assert_eq!(
            absolute("~", Some(""), Some(Path::new("/cwd"))),
            PathBuf::from("/cwd/~")
        );
        assert_eq!(
            absolute("~", Some("/"), Some(Path::new("/cwd"))),
            PathBuf::from("/")
        );
        assert_eq!(
            absolute("~/fab", Some("/"), Some(Path::new("/cwd"))),
            PathBuf::from("/fab")
        );
    }
}
