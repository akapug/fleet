//! Which kind of install this process serves. A host the release door deploys has units, timers and jobs a person's own
//! install (`scripts/install`: one release, a terminal or two services) lacks on purpose, so a check written for the
//! first reads the second as broken (the 0.1.3 walk: 39 start lines and 2 doctor faults on a good fresh install). A check
//! whose rule is keyed to one kind asks here first.
use std::path::Path;

/// The release door's pointers under `seats.artifact_root`. `scripts/install` writes neither (its live link is under the
/// runtime folder), and refuses a home whose `current` leads elsewhere.
const DOOR_POINTERS: [&str; 2] = ["front", "current"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// The release door deploys this host: everything the release ships for a host is owed here.
    Deployed,
    /// A person's own install: only what they set or started is owed here.
    Local,
}

impl InstallKind {
    /// Local only when both pointers are read as absent. A dangling pointer, one that does not read, and no artifact root
    /// named (`seats.artifact_root` empty) are Deployed: a warning is dropped on proof, never on a failed read.
    pub fn of(artifact_root: Option<&Path>) -> Self {
        let absent = |root: &Path| {
            DOOR_POINTERS.iter().all(|name| {
                std::fs::symlink_metadata(root.join(name)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
        };
        if artifact_root.is_some_and(absent) { Self::Local } else { Self::Deployed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_root_read_with_no_door_pointer_is_local() {
        let root = std::env::temp_dir().join(format!("fleetd-install-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("runtime")).unwrap();
        assert_eq!(InstallKind::of(None), InstallKind::Deployed, "no root named");
        assert_eq!(InstallKind::of(Some(&root)), InstallKind::Local);
        assert_eq!(InstallKind::of(Some(&root.join("not-made"))), InstallKind::Local, "nothing installed by a door");
        for name in DOOR_POINTERS {
            std::os::unix::fs::symlink("nowhere", root.join(name)).unwrap();
            assert_eq!(InstallKind::of(Some(&root)), InstallKind::Deployed, "a dangling {name} is still the door's");
            std::fs::remove_file(root.join(name)).unwrap();
        }
        std::fs::write(root.join("file"), "").unwrap();
        assert_eq!(InstallKind::of(Some(&root.join("file"))), InstallKind::Deployed, "a root that does not read");
        let _ = std::fs::remove_dir_all(&root);
    }
}
