//! Host cgroup-binding check (`fleetd/hostbinding.py`, hotfix `dcb6876f`): whether a catalog
//! entry's `binds_on` controller is delegated on this host, read live from `/proc/self/cgroup`.

use std::path::{Path, PathBuf};

use super::val::Value;

fn read_host_text(path: &Path) -> std::io::Result<String> {
    String::from_utf8(fleetd_infra::fs::read_no_follow(path, 1 << 20, false)?.0)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub const FIELD: &str = "binds_on";
pub const CONTROLLER: &str = "cgroup_controller";
pub const CONTROLLERS: [&str; 8] = ["cpu", "cpuset", "io", "memory", "pids", "hugetlb", "rdma", "misc"];

/// Where the probe reads: the cgroup mount and the proc root.
pub struct Host {
    pub cgroup_root: PathBuf,
    pub proc_root: PathBuf,
}

impl Host {
    pub fn live() -> Host {
        Host { cgroup_root: PathBuf::from("/sys/fs/cgroup"), proc_root: PathBuf::from("/proc") }
    }
}

/// Why `entry`'s `binds_on` is malformed, else None.
pub fn entry_error(key: &str, entry: &Value) -> Option<String> {
    let ok = matches!(
        entry.get(FIELD)?,
        Value::Object(pairs) if pairs.len() == 1
            && pairs[0].0 == CONTROLLER
            && pairs[0].1.as_str().is_some_and(|c| CONTROLLERS.contains(&c))
    );
    (!ok).then(|| {
        let quoted_ctrl = format!("\"{CONTROLLER}\"");
        format!("{key} binds_on must be {{{quoted_ctrl}: one of {}}}", CONTROLLERS.join(", "))
    })
}

/// Deepest `user@*.service` directory named in `/proc/<pid>/cgroup`.
fn user_manager(text: &str, root: &Path) -> Option<PathBuf> {
    text.lines().find_map(|line| {
        let path = line.strip_prefix("0:")?.split_once(':')?.1;
        let elems: Vec<&str> = path.trim_matches('/').split('/').collect();
        let at = elems.iter().rposition(|e| e.starts_with("user@") && e.ends_with(".service"))?;
        let mut out = root.to_path_buf();
        out.extend(elems[..=at].iter().copied());
        Some(out)
    })
}

/// The explain line for a key whose entry declares `binds_on`, read from `host` now; `None` when none.
pub fn line(entry: &Value, host: &Host) -> Option<String> {
    let want = entry.get(FIELD)?.get(CONTROLLER)?.as_str()?;
    let self_cgroup = host.proc_root.join("self").join("cgroup");
    let text = match read_host_text(&self_cgroup) {
        Ok(t) => t,
        Err(e) => return Some(format!("bound on this host: UNKNOWN ({} does not read: {e})", self_cgroup.display())),
    };
    let Some(manager) = user_manager(&text, &host.cgroup_root) else {
        return Some(format!("bound on this host: UNKNOWN ({} names no user manager)", self_cgroup.display()));
    };
    let path = manager.join("cgroup.subtree_control");
    let sub = match read_host_text(&path) {
        Ok(t) => t,
        Err(e) => return Some(format!("bound on this host: UNKNOWN ({} does not read: {e})", path.display())),
    };
    let words: Vec<&str> = sub.split_whitespace().collect();
    let base = manager.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let name = base.strip_suffix(".service").unwrap_or(base);
    let joined = if words.is_empty() { "empty".to_string() } else { words.join(" ") };
    let said = format!("subtree_control: {joined}");
    if !words.contains(&want) {
        return Some(format!("not bound on this host: {want} is not delegated to {name} ({said})"));
    }
    if want != "io" {
        return Some(format!("bound on this host: {want} is delegated to {name} ({said})"));
    }
    Some(format!("prerequisite met on this host: io is delegated to {name} ({said}); {}", device_weighting(&host.cgroup_root)))
}

/// What reads `io.weight` on this host's disks, from the root's `io.cost.qos`.
pub fn device_weighting(cgroup_root: &Path) -> String {
    let path = cgroup_root.join("io.cost.qos");
    let text = match read_host_text(&path) {
        Ok(t) => t,
        Err(e) => return format!("device weighting UNKNOWN ({} does not read: {e})", path.display()),
    };
    let (mut any_row, mut on) = (false, Vec::new());
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(dev) = parts.next() else { continue };
        any_row = true;
        if parts.any(|p| p == "enable=1") {
            on.push(dev);
        }
    }
    if !on.is_empty() {
        return format!(
            "device weighting: io.cost on for {} (io.cost.qos), so io.weight is read there; a split under contention is not proven by this read",
            on.join(", ")
        );
    }
    let why = if any_row { "io.cost.qos: no device enable=1" } else { "io.cost.qos empty" };
    format!("device weighting missing: io.cost is off on every device ({why}), so io.weight is read only where a disk runs bfq")
}

#[cfg(test)]
mod fail_closed_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn hostbinding_reads_refuse_symlinks_and_read_regular_files() {
        let dir = std::env::temp_dir().join(format!("g5-hostbind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proc_self = dir.join("proc/self");
        let unit = format!("{}{}1000.service", "user", '@');
        let mgr = dir.join("cgroup/user.slice/user-1000.slice").join(&unit);
        std::fs::create_dir_all(&proc_self).unwrap();
        std::fs::create_dir_all(&mgr).unwrap();

        let real_cg = dir.join("real-cg");
        std::fs::write(&real_cg, format!("0::/user.slice/user-1000.slice/{unit}\n")).unwrap();
        let real_sub = dir.join("real-sub");
        std::fs::write(&real_sub, "cpu io memory\n").unwrap();
        let real_qos = dir.join("real-qos");
        std::fs::write(&real_qos, "8:0 enable=1\n").unwrap();

        let entry = Value::Object(vec![(
            FIELD.into(),
            Value::Object(vec![(CONTROLLER.into(), Value::Str("io".into()))]),
        )]);
        let host = Host {
            cgroup_root: dir.join("cgroup"),
            proc_root: dir.join("proc"),
        };

        symlink(&real_cg, proc_self.join("cgroup")).unwrap();
        let out = line(&entry, &host).unwrap();
        assert!(out.contains("UNKNOWN"), "symlinked cgroup must be UNKNOWN: {out}");

        std::fs::remove_file(proc_self.join("cgroup")).unwrap();
        std::fs::copy(&real_cg, proc_self.join("cgroup")).unwrap();
        symlink(&real_sub, mgr.join("cgroup.subtree_control")).unwrap();
        let out = line(&entry, &host).unwrap();
        assert!(out.contains("UNKNOWN"), "symlinked subtree_control must be UNKNOWN: {out}");

        std::fs::remove_file(mgr.join("cgroup.subtree_control")).unwrap();
        std::fs::copy(&real_sub, mgr.join("cgroup.subtree_control")).unwrap();
        symlink(&real_qos, host.cgroup_root.join("io.cost.qos")).unwrap();
        let out = device_weighting(&host.cgroup_root);
        assert!(out.contains("UNKNOWN"), "symlinked io.cost.qos must be UNKNOWN: {out}");

        std::fs::remove_file(host.cgroup_root.join("io.cost.qos")).unwrap();
        std::fs::copy(&real_qos, host.cgroup_root.join("io.cost.qos")).unwrap();
        let out = line(&entry, &host).unwrap();
        assert!(out.contains("io.cost on for 8:0"), "regular files must succeed: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
