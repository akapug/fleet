//! Where the owner's record lives: `quote_check.record_file` and the two files kept beside it, resolved ONCE for every
//! reader and writer. The prompt-time writer (fleetd-hooks `settle::ownerwords`), the hook readers (`facts::ownerwords`,
//! `settle::directives`, `settle::ownerask`) and duty 9's `fleet chat ack <owner-directive|rel-id> done|reopen|slug`
//! (fleetd-chat `ackop`) all call [`record_path`], so a directive the writer records is one the ack can close.
//!
//! `global` is THE FLEET GLOBAL DIR (`<fleet home>/_global`, gen3 `ownerwords.record_path()`'s `{global}`), never a
//! front's state root: under the routed default duty 9's `ChatStore::global_dir` is `<global>/fleetd-front`, and the
//! ack resolved there (12-11, row a682e70b9587: "the owner's record .../_global/fleetd-front/.state/owner-words.jsonl
//! does not read") while the writer kept `<global>/.state/owner-words.jsonl`. A chat caller passes
//! `ChatStore::settings_root()`, the estate dir the front binds (as `ChatStore::journal_dir` does).

use std::path::{Path, PathBuf};

/// The setting that names the record.
pub const RECORD_KEY: &str = "quote_check.record_file";
/// Its catalog default (shipped_fleet.json).
pub const DEFAULT_RECORD_FILE: &str = "{global}/.state/owner-words.jsonl";

/// `ownerwords.record_path()`: `raw` (the setting; absent or blank is the default) with `{global}` the fleet global
/// dir, `{fleet}` its parent and a leading `~/` the daemon's home (`home`, else `$HOME`).
pub fn record_path(global: &Path, raw: Option<&str>, home: Option<&str>) -> PathBuf {
    let raw = raw.filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_RECORD_FILE);
    let fleet = global.parent().unwrap_or(global);
    let expanded = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        let home = home.filter(|s| !s.is_empty()).map(str::to_string).or_else(|| std::env::var("HOME").ok().filter(|s| !s.is_empty()));
        if let Some(h) = home {
            return PathBuf::from(format!("{}/{rest}", h.trim_end_matches('/')));
        }
    }
    PathBuf::from(expanded)
}

fn beside(record: &Path, suffix: &str) -> PathBuf {
    let s = record.to_string_lossy();
    PathBuf::from(format!("{}.{suffix}.jsonl", s.strip_suffix(".jsonl").unwrap_or(&s)))
}

/// gen3 `directives.acts_path(record)`: owner-words.jsonl -> owner-words.directives.jsonl, beside it (binds, relays,
/// closes, reopens and slugs).
pub fn acts_path(record: &Path) -> PathBuf {
    beside(record, "directives")
}

/// gen3 `ownerwords.withdrawn_path(record)`: owner-words.jsonl -> owner-words.withdrawn.jsonl, beside it.
pub fn withdrawn_path(record: &Path) -> PathBuf {
    beside(record, "withdrawn")
}

/// The one owner prompt behind a record row: its session, its stamp and its words. Claude Code writes a typed prompt into
/// the transcript again under a new uuid (same `promptId`, same timestamp) after a compaction, so a row's id names a
/// transcript record, not a prompt: 241 of the 7776 prompts in the 12-12 record were held twice, each once with its seat
/// (the prompt-time writer) and once without (the backfill reading the re-written copy), e.g. 5a8f337a-7c8a and
/// a59193fa-1405. Two rows with one key are one directive: the backfill mints no second row for a key the record holds,
/// and the directive reader counts a close of either as a close of both. `None` when the row names no session or stamp,
/// where no two rows can be proven one prompt.
pub fn twin_key(session: Option<&str>, at: &str, words: &str) -> Option<String> {
    let session = session.filter(|s| !s.is_empty())?;
    (!at.is_empty()).then(|| format!("{session}\u{0}{at}\u{0}{words}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_prompt_written_twice_has_one_twin_key() {
        let a = twin_key(Some("0fdaef03"), "2026-12-12T04:26:02.157Z", "please check. savant seat proxy");
        assert_eq!(a, twin_key(Some("0fdaef03"), "2026-12-12T04:26:02.157Z", "please check. savant seat proxy"));
        assert_ne!(a, twin_key(Some("0fdaef03"), "2026-12-12T04:26:02.158Z", "please check. savant seat proxy"));
        assert_ne!(a, twin_key(Some("other"), "2026-12-12T04:26:02.157Z", "please check. savant seat proxy"));
        assert_eq!(twin_key(None, "2026-12-12T04:26:02.157Z", "x"), None, "no session proves no twin");
        assert_eq!(twin_key(Some(""), "2026-12-12T04:26:02.157Z", "x"), None);
        assert_eq!(twin_key(Some("s"), "", "x"), None, "no stamp proves no twin");
    }

    #[test]
    fn the_record_and_its_sidecars_resolve_under_the_fleet_global_dir() {
        let g = Path::new("/h/.fleet/_global");
        let rec = record_path(g, None, None);
        assert_eq!(rec, Path::new("/h/.fleet/_global/.state/owner-words.jsonl"));
        assert_eq!(record_path(g, Some("  "), None), rec, "a blank setting is the default");
        assert_eq!(acts_path(&rec), Path::new("/h/.fleet/_global/.state/owner-words.directives.jsonl"));
        assert_eq!(withdrawn_path(&rec), Path::new("/h/.fleet/_global/.state/owner-words.withdrawn.jsonl"));
        assert_eq!(record_path(g, Some("{fleet}/w.jsonl"), None), Path::new("/h/.fleet/w.jsonl"));
        assert_eq!(record_path(g, Some("~/w.jsonl"), Some("/home/x/")), Path::new("/home/x/w.jsonl"));
        assert_eq!(acts_path(Path::new("/r/words")), Path::new("/r/words.directives.jsonl"));
    }
}
