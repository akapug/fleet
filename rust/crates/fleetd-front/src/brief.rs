
use std::path::Path;

pub const MAX_BYTES: u64 = 12_000;
const BRIEF_READ_MAX: u64 = 1024 * 1024;
const FILES: [&str; 3] = ["AGENTS.md", "culture/plain/rules.md", "culture/plain/agents.json"];

pub fn check(root: &Path, brief: &str, extra: &str) -> Result<u64, String> {
    let mut total = (brief.len() as u64)
        .saturating_add(extra.len() as u64)
        .saturating_add((FILES.len() + 1) as u64);
    for rel in FILES {
        let (raw, _) = fleetd_infra::fs::read_no_follow(&root.join(rel), BRIEF_READ_MAX, false)
            .map_err(|e| format!("{rel}: {e}"))?;
        total = total.saturating_add(
            String::from_utf8(raw)
                .map_err(|e| format!("{rel}: not UTF-8: {e}"))?
                .len() as u64,
        );
    }
    if total > MAX_BYTES { return Err(format!("{total} bytes ({} budget tokens) exceeds {MAX_BYTES} bytes; shorten the startup brief or rules", total.div_ceil(4))); }
    Ok(total)
}


#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn hardening_check_bounds_file_read_before_allocating_oversized_file() {
        let dir = std::env::temp_dir().join(format!(
            "hardening-brief-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("culture/plain")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), vec![b'a'; 1_500_000]).unwrap();
        for rel in &FILES[1..] {
            std::fs::write(dir.join(rel), "ok\n").unwrap();
        }
        let err = check(&dir, "", "").unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.contains("bound"),
            "oversized file must be rejected by bounded read before full allocation: {err}"
        );
    }
}
