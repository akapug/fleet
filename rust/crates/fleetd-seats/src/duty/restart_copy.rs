//! THE SMALL COPY AT A RESTART. A conversation file grows without end, and every reader of it pays for bytes the
//! model never sees again. A relaunch of a Claude Code seat whose file is over
//! `seats.restart_small_copy_over_bytes` (0: never; `--small-copy-over BYTES` says it for one ask) goes on from a
//! copy that holds everything since the last compaction ([`crate::expert_fork::small_copy`]), under a new session
//! id. The old file is only read: it stays whole, and `fleet seat relaunch <seat> --session <old id>` goes back to
//! it. On any doubt the old id is resumed whole, with a line that says why.
//!
//! WHAT IS KEYED ON THE SESSION ID, AND WHAT THE NEW ONE GETS:
//! - follows by itself: the record's `session` and `session_prev` (the start's own publication), the owner's words to the
//!   seat (read across its sessions by seat, `powercompact::lineage`), the last compaction's summary and attachments (they
//!   are in the copy), the title (Claude Code writes it again after a compaction), session timers and watches (named in the
//!   first turn from the old file before the stop), the hook-filed session binding.
//! - linked here: `<project>/<id>/subagents` (a helper goes on from its own file) and `<home>/tasks/<id>`.
//! - stays with the old id: `tool-results` (the records name them by full path), the file-history checkpoints of
//!   `/rewind`, fleet's reflex counters and compaction store files (written again as the new session runs), and a fold's
//!   way-back row (`fleet seat fold undo` of a fold made before the copy: use `--session`).

use super::*;

pub(super) const OVER_KEY: &str = "seats.restart_small_copy_over_bytes";
/// The relaunch's own word for one ask's limit.
pub(super) const OVER_FLAG: &str = "--small-copy-over";

/// A copy made for one start: the id it goes under, what the seat and its log are told, and what it wrote.
pub(super) struct Small {
    pub session: String,
    pub said: String,
    made: [PathBuf; 3],
}

impl Small {
    /// Take back what the copy made, for a start that never ran it. Every path is under the id minted for it.
    // writes: <the agent's claude home>/projects and tasks, the copy's own new names; asked fleet seat relaunch
    pub fn undo(&self) {
        let _ = std::fs::remove_file(&self.made[0]);
        let _ = std::fs::remove_dir_all(&self.made[1]);
        let _ = std::fs::remove_dir_all(&self.made[2]);
    }
}

/// The limit of this ask: its own `--small-copy-over`, else the setting; 0 makes no copy.
pub(super) fn over(global: &Path, args: &[String]) -> u64 {
    let asked = crate::wake::relaunch::parse_args(args).ok().and_then(|(_, flags, _)| flags.get(OVER_FLAG).and_then(|v| v.parse::<u64>().ok()));
    asked.or_else(|| start_settings_map(global).ok()?.get(OVER_KEY).and_then(Value::as_u64)).unwrap_or(0)
}

/// The small copy of `seat`'s session `old` when its file is over `over` bytes. None: not asked, or not over it. Err: why
/// the old one is resumed whole.
pub(super) fn make(seat: &str, record: &Map<String, Value>, old: &str, over: u64) -> Option<Result<Small, String>> {
    if over == 0 {
        return None;
    }
    let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    let path = crate::facts::newest_transcript(home, old)?;
    let len = std::fs::metadata(&path).ok()?.len();
    (len > over && path.extension().is_some_and(|e| e == "jsonl")).then(|| copy(seat, Path::new(home), &path, len, old))
}

fn copy(seat: &str, home: &Path, path: &Path, len: u64, old: &str) -> Result<Small, String> {
    let new = crate::fold::uuid4();
    let project = path.parent().ok_or_else(|| format!("{} has no folder", path.display()))?;
    let made = [project.join(format!("{new}.jsonl")), project.join(&new), home.join("tasks").join(&new)];
    let size = crate::expert_fork::small_copy(path, &made[0], old, &new)?;
    let small = Small {
        said: format!(
            "Your conversation file had grown to {} MB, so you resume a copy of it from your last compaction ({} MB, session {new}). The old one is whole at {} (session {old}); `fleet seat relaunch {seat} --session {old}` goes back to it.",
            len >> 20, size >> 20, path.display()
        ),
        session: new,
        made,
    };
    for (from, to) in [(project.join(old).join("subagents"), small.made[1].join("subagents")), (home.join("tasks").join(old), small.made[2].clone())] {
        if from.is_dir() {
            if let Err(e) = rehome::copy_tree_longer(&from, &to, true) {
                small.undo();
                return Err(format!("{} could not be linked into the copy ({e})", from.display()));
            }
        }
    }
    Ok(small)
}

/// Put `new` where the built start names `old` to resume. False (the start left as it was) when it names it nowhere.
pub(super) fn swap(start: &mut crate::recipe::Start, old: &str, new: &str) -> bool {
    let mut named = false;
    for word in &mut start.argv {
        if word == old {
            new.clone_into(word);
            named = true;
            continue;
        }
        for before in ["--resume ", "--resume=", "--resume '"] {
            let from = format!("{before}{old}");
            if word.contains(&from) {
                *word = word.replace(&from, &format!("{before}{new}"));
                named = true;
            }
        }
    }
    if named {
        start.session = Some(new.to_owned());
    }
    named
}
