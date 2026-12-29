//! Is the owner on the line: the one reading of the console's voice-call sheets for a part that waits on him.

use std::path::Path;

/// The page hangs up console.voice_quiet_end_min after her last answer, but an answer on its way or a long one holds it, and the
/// sheet says nothing of that. So a call without a close stands no less than this.
const UNCLOSED_MIN: u64 = 10;

/// The minutes a call sheet without a close still says that he is on the line, by console.voice_quiet_end_min (0: the page
/// never hangs up, and a forgotten sheet must not stand for ever).
pub fn unclosed_min(quiet_end_min: Option<u64>) -> u64 {
    quiet_end_min.unwrap_or(0).max(UNCLOSED_MIN)
}

/// The newest call sheet of the console under `front` (`voice-calls/<start>.json`): open until it says `ended`, or
/// until neither it nor the newest recording of a turn has changed for `quiet_s`; one that says `ended` still counts for
/// `redial_s` after it. One that does not read is no call.
pub fn call_is_open(front: &Path, now: u64, quiet_s: u64, redial_s: u64) -> bool {
    let files = |dir: &str| std::fs::read_dir(front.join(dir)).into_iter().flatten().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|x| x == "json"));
    let Some(raw) = files("voice-calls").max().and_then(|p| crate::fs::read_regular(&p).ok()) else { return false };
    let Ok(sheet) = serde_json::from_slice::<serde_json::Value>(&raw) else { return false };
    let Some(updated) = sheet["updated_ms"].as_u64() else { return false };
    if sheet["ended"] != false {
        return sheet["ended"] == true && now.saturating_sub(updated / 1000) < redial_s;
    }
    let turn = files("console/voice-turns").filter_map(|p| p.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).max();
    now.saturating_sub((updated / 1000).max(turn.unwrap_or(0))) <= quiet_s
}
