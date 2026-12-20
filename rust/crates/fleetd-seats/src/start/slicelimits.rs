
use std::path::Path;

pub(super) const FACT_MAX_BYTES: u64 = 1 << 20; // The existing self/cgroup read bound.
const GIB: u64 = 1024 * 1024 * 1024;
const DEFAULT_FLOOR_GB: u64 = 6; // recorded-literal: slicelimits.py _gb_setting's shipped fallback.

/// A missing fact cannot size the box; a measured box too small for its floor is a derivation error, not UNKNOWN.
#[derive(Debug)]
pub(super) enum LineError {
    Unknown(String),
    Refused(String),
}

/// Resource facts use the existing finite launch bounds and canonical no-follow reader, never a prefix.
/// Keep I/O kinds so the live reader distinguishes absent files from read/decode failures before falling back.
pub(super) fn resource_text(path: &Path, bound: u64) -> std::io::Result<String> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, bound, false)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("would not decode ({e})")))
}

fn text(path: &Path) -> Result<String, String> {
    resource_text(path, FACT_MAX_BYTES).map_err(|e| format!("{} would not read ({e})", path.display()))
}

fn decimal(word: &str) -> Option<u64> {
    (!word.is_empty() && word.bytes().all(|b| b.is_ascii_digit())).then(|| word.parse().ok()).flatten()
}

fn cpulist(raw: &str) -> Option<u64> {
    let mut spans = Vec::new();
    for part in raw.trim().split(',') {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        let (a, z) = (decimal(lo)?, decimal(hi)?);
        if z < a { return None; }
        spans.push((a, z));
    }
    spans.sort_unstable();
    if spans.windows(2).any(|p| p[1].0 <= p[0].1) { return None; }
    spans.into_iter().try_fold(0u64, |n, (a, z)| n.checked_add(z.checked_sub(a)?.checked_add(1)?)).filter(|n| *n > 0)
}

/// The required box facts, not an affinity or cgroup quota. CPU validity is required even though this policy uses only RAM.
fn box_memory(sys_root: &Path, proc_root: &Path) -> Result<u64, String> {
    let online = sys_root.join("devices/system/cpu/online");
    let raw = text(&online)?;
    cpulist(&raw).ok_or_else(|| format!("{} would not read as a CPU list", online.display()))?;
    let meminfo = proc_root.join("meminfo");
    let raw = text(&meminfo)?;
    raw.lines().filter(|l| l.starts_with("MemTotal:")).find_map(|l| l.split_whitespace().nth(1))
        .and_then(decimal).and_then(|kb| kb.checked_mul(1024))
        .ok_or_else(|| format!("{} carries no representable MemTotal", meminfo.display()))
}

/// agents.slice's ONE MemoryHigh/MemoryMax line, MemTotal minus the system floor, down to whole GiB.
pub(super) fn memory_line(sys_root: &Path, proc_root: &Path) -> Result<(u64, String), LineError> {
    let mem = box_memory(sys_root, proc_root).map_err(LineError::Unknown)?;
    let floor_gb = DEFAULT_FLOOR_GB;
    let src = format!("{floor_gb}G (default; not in fab's settings catalog)");
    let remaining = mem.checked_sub(floor_gb * GIB).filter(|n| *n >= GIB)
        .ok_or_else(|| LineError::Refused(format!("MemTotal {mem} bytes - {floor_gb}G system floor ({src}) leaves under 1G: the box is too small to size agents.slice")))?;
    let line = remaining / GIB * GIB;
    Ok((line, format!("MemTotal {mem} bytes - {floor_gb}G system floor, down to whole GiB; the floor is {src}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_resource_reads_are_bounded_nofollow_and_keep_unknown_named() {
        let t = std::env::temp_dir().join(format!("slice-box-facts-{}", std::process::id()));
        std::fs::create_dir_all(t.join("sys/devices/system/cpu")).unwrap();
        std::fs::create_dir_all(t.join("proc")).unwrap();
        let cpu = t.join("sys/devices/system/cpu/online");
        let mem = t.join("proc/meminfo");
        for target in [&cpu, &mem] {
            for bad in ["oversize", "symlink", "decode"] {
                std::fs::write(&cpu, "0-7\n").unwrap();
                std::fs::write(&mem, "MemTotal: 34078720 kB\n").unwrap();
                match bad {
                    "oversize" => std::fs::File::create(target).unwrap().set_len(FACT_MAX_BYTES + 1).unwrap(),
                    "symlink" => {
                        std::fs::remove_file(target).unwrap();
                        std::os::unix::fs::symlink(t.join("absent-fact"), target).unwrap();
                    }
                    _ => std::fs::write(target, [0xff]).unwrap(),
                }
                match memory_line(&t.join("sys"), &t.join("proc")) {
                    Err(LineError::Unknown(why)) => {
                        assert!(why.contains(target.to_str().unwrap()), "{why}");
                        if bad == "oversize" { assert!(why.contains("byte bound"), "{why}"); }
                        if bad == "decode" { assert!(why.contains("would not decode"), "{why}"); }
                    }
                    other => panic!("{bad} must stay UNKNOWN, not an invented box: {other:?}"),
                }
                std::fs::remove_file(target).unwrap();
            }
        }
        std::fs::write(&cpu, "0-7\n").unwrap();
        std::fs::write(&mem, "MemTotal: 34078720 kB\n").unwrap();
        let (line, why) = memory_line(&t.join("sys"), &t.join("proc")).unwrap();
        assert_eq!(line, 26 * GIB);
        assert!(why.contains("default; not in fab's settings catalog"), "{why}");
        std::fs::remove_dir_all(t).unwrap();
    }

    #[test]
    fn online_cpu_lists_require_nonoverlapping_whole_ranges() {
        for (raw, expected) in [("0-7", Some(8)), ("0-3,8-11", Some(8)), ("7,0-3", Some(5)), ("0", Some(1)),
            ("", None), ("0-3,3-7", None), ("3-0", None), ("+1", None), ("0-1-2", None), ("0,", None),
            ("0-18446744073709551615", None)] {
            assert_eq!(cpulist(raw), expected, "{raw:?}");
        }
    }
}
