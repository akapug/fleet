//! A computer with a memory wall of its own (a container: the cgroup the daemon sits in has a `memory.max`), where jobs
//! run beside agents and there may be no other machine. What a job may ask is what is left under the wall, and a job
//! that did not fit is told so in words for a person, with the way out. No wall, or a reading that cannot be read: nothing
//! is refused and nothing is said.

use crate::probe::{detect_self_cgroup_path, SensorPaths};

pub(super) struct Wall {
    /// Under the wall and not held by anything that runs there now; file cache the kernel can drop is not held.
    pub(super) left: u64,
    /// How often the kernel has killed a program under this wall for want of memory.
    pub(super) kills: u64,
}

pub(super) fn wall(paths: &SensorPaths) -> Option<Wall> {
    let dir = detect_self_cgroup_path(paths).unwrap_or_else(|| paths.cgroup_root.clone());
    let read = |name: &str| fleetd_infra::fs::read_regular(&dir.join(name)).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
    let number = |name: &str| read(name)?.trim().parse::<u64>().ok();
    let field = |text: &str, key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')?.trim().parse::<u64>().ok()).unwrap_or(0);
    // "max" (no wall) is not a number.
    let (max, current) = (number("memory.max")?, number("memory.current")?);
    let stat = read("memory.stat").unwrap_or_default();
    let held = current.saturating_sub(field(&stat, "file").saturating_sub(field(&stat, "shmem")));
    Some(Wall { left: max.saturating_sub(held), kills: field(&read("memory.events").unwrap_or_default(), "oom_kill") })
}

fn way_out(project: &str) -> String {
    format!("let another machine of your team run it (fab node add NAME --ssh user@address --project {project}; docs/more-machines.md), or push the branch and let your code host run it.")
}

fn gb(bytes: u64) -> String { format!("{:.1} GB", bytes as f64 / crate::BYTES_PER_GIB as f64) }

pub(super) fn too_big(need: u64, left: u64, project: &str) -> String {
    format!("This test asks for {} of memory and only {} is free on this computer beside what is running, so it was not started: {}", gb(need), gb(left), way_out(project))
}

pub(super) fn ran_out(project: &str) -> String {
    format!("This computer ran out of memory while this test ran, so the test was stopped: {}", way_out(project))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wall_is_what_is_left_under_it_and_no_reading_is_no_wall() {
        let dir = std::env::temp_dir().join(format!("fab-box-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proc/self")).unwrap();
        std::fs::write(dir.join("proc/self/cgroup"), "0::/\n").unwrap();
        let paths = SensorPaths { proc_root: dir.join("proc"), cgroup_root: dir.clone(), ..SensorPaths::default() };
        let put = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        assert!(wall(&paths).is_none(), "no files");
        for (max, current) in [("max\n", "5\n"), ("", "5\n"), ("4294967296\n", ""), ("42949", "x")] {
            put("memory.max", max);
            put("memory.current", current);
            assert!(wall(&paths).is_none(), "{max:?} {current:?}");
        }
        put("memory.max", "4294967296\n");
        put("memory.current", "2147483648\n");
        let w = wall(&paths).unwrap();
        assert_eq!((w.left, w.kills), (2147483648, 0), "no stat and no events: all of current is held");
        put("memory.stat", "anon 1\nfile 1073741824\nshmem 0\nfile_mapped 7\n");
        put("memory.events", "low 0\noom 3\noom_kill 2\noom_group_kill 9\n");
        let w = wall(&paths).unwrap();
        assert_eq!((w.left, w.kills), (3221225472, 2));
        // Cut in half: what is missing counts as held.
        put("memory.stat", "anon 1\nfil");
        assert_eq!(wall(&paths).unwrap().left, 2147483648);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
