//! Folded chat verbs (`fleet chat standup`, `fleet chat council*`, `fleet chat reveal`,
//! `fleet chat verdict`) and the `fleet chat retire-rooms` seam on Duty 9 (`fleetd-chat`).
//!
//! Lifted verbatim from gen3 `rust/crates/fleetd-bin/src/cli_folded.rs` (`chat standup`)
//! and `rust/crates/fleetd-bin/src/cli_chat_write.rs` (`council`, `retire-rooms`).

use fleetd_infra::duty::CliAnswer;
use serde_json::{Map, Value};
use std::sync::Arc;

/// Seam bound by `fleetd-front` to Duty 13's `HousekeepingDuty::serve_retire_rooms`.
pub type RetireRoomsFn = Arc<dyn Fn(&[&str]) -> CliAnswer + Send + Sync>;

const MELD_INVITE: &str = "fleet chat meld invite PEER[,PEER...] TOPIC";

const COUNCIL_INTRO: &str = "fleet chat council is consolidated into `fleet chat meld` (docs/meld-first.md): a team that meets as a council sets `meeting.style=council` in its project settings, and the meld runs it -- every invited seat closes with an AGREED block on the tip (docs/meetings.md). There is no sealed vote and no tally: the owner dropped it 11-06. Open the meeting with `fleet chat meld standing <peer>` or `fleet chat meld invite <seats> <topic>`";

const LEDGER_NOTE: &str = " The `verdict`/`reveal` records themselves are kept, unchanged, in `<global>/councils/<room>.jsonl`; read them as files, not through a verb.";

const COUNCIL_USAGE: &str =
    "usage: fleet chat council    (consolidated; `fleet chat meld` is the meeting)";

const RETIRE_NOT_MOUNTED: &str =
    "fleet gc: the resident gc loop is not mounted here (gcloop.enabled is off, or this fleetd has no task fold)";

const RETIRE_USAGE: &str =
    "usage: fleet chat retire-rooms [--apply | --dry] [--idle-days N] [--json] [--wait]   (the retire-rooms step)";

/// `helpask.asks_help`: `--help` or `-h` before any `--` asks for usage.
pub fn asks_help(args: &[String]) -> bool {
    args.iter().take_while(|a| a.as_str() != "--").any(|a| matches!(a.as_str(), "--help" | "-h"))
}

fn help_answer(lines: Vec<String>) -> CliAnswer {
    CliAnswer { lines, notes: Vec::new(), rc: 0 }
}

fn folded_answer(args: &[String], usage: String, body: String) -> CliAnswer {
    if asks_help(args) { help_answer(vec![usage, body]) } else { CliAnswer::refuse(2, body) }
}

/// Gen3 `cli_folded.rs` `chat standup` arm.
pub fn serve_standup(args: &[String]) -> CliAnswer {
    let usage = format!("usage: fleet chat standup is folded into `{MELD_INVITE}`: name the peers and the topic there. A standup's style is the team norm `meeting.style` (pair, standup or council), stamped into the room at invite.");
    let body = format!("fleet chat standup is folded into one meeting verb: `{MELD_INVITE}` opens a standup (a peer list of two or more, under the team's `meeting.style=standup` norm, ending when every invited seat closes [DONE]). Nothing was posted.");
    folded_answer(args, usage, body)
}

/// Gen3 `cli_chat_write.rs` `council` (`chat council`, `council-abort`, `council-status`, `reveal`, `verdict`).
pub fn serve_council(sub: &str, args: &[String]) -> CliAnswer {
    let mut text = COUNCIL_INTRO.to_string();
    if matches!(sub, "verdict" | "reveal") {
        text.push_str(LEDGER_NOTE);
    }
    folded_answer(args, COUNCIL_USAGE.to_string(), text)
}

/// Gen3 `cli_chat_write.rs` `retirement` (`fleet chat retire-rooms`).
pub fn serve_retire_rooms(seam: Option<&RetireRoomsFn>, args: &[String]) -> CliAnswer {
    if let Some(f) = seam {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        return f(&refs);
    }
    if asks_help(args) { help_answer(vec![RETIRE_USAGE.to_string()]) } else { CliAnswer::refuse(1, RETIRE_NOT_MOUNTED.to_string()) }
}

/// Write classifier for Duty 9 `cli.run` words:
/// - `beacons`: writes iff `--post` (and not help).
/// - `chat retire-rooms`: writes iff `--apply` (and not help and not `--dry-run`, matching gen3 `writes.rs`).
/// - `chat log-flush`: never — it reads the rooms, appends their new rows to the disk journal and advances the
///   flush marks; no room row changes, so the verb is classified read-only.
/// - `chat restore-journal`: never — only dry-run `--positions` digest is served here (no room or cursor writes;
///   `--apply` is refused rc=2).
/// - Folded verbs (`chat standup`, `chat council*`, `chat reveal`, `chat verdict`): never write.
pub fn chat_words_writes(request: &Map<String, Value>) -> bool {
    let Some(words) = fleetd_infra::duty::words(request).filter(|w| !w.is_empty() && !asks_help(w)) else {
        return false;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["beacons", rest @ ..] => rest.contains(&"--post"),
        ["chat", "retire-rooms", rest @ ..] => !rest.contains(&"--dry-run") && rest.contains(&"--apply"),
        ["chat", "log-flush", ..] => false,
        ["chat", "restore-journal", ..] => false,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn standup_and_council_match_gen3_folded_contract() {
        let help = serve_standup(&["--help".into()]);
        assert_eq!(help.rc, 0);
        assert_eq!(help.lines.len(), 2);
        assert!(help.lines[0].contains("fleet chat meld invite"));

        let refuse = serve_standup(&["team".into()]);
        assert_eq!(refuse.rc, 2);
        assert!(refuse.lines.is_empty());
        assert!(refuse.notes[0].contains("Nothing was posted."));

        for sub in ["council", "council-abort", "council-status"] {
            let h = serve_council(sub, &["-h".into()]);
            assert_eq!(h.rc, 0);
            assert!(!h.lines[1].contains("councils/<room>.jsonl"));
            let r = serve_council(sub, &[]);
            assert_eq!(r.rc, 2);
            assert!(r.notes[0].contains("fleet chat meld"));
        }

        for sub in ["reveal", "verdict"] {
            let r = serve_council(sub, &[]);
            assert_eq!(r.rc, 2);
            assert!(r.notes[0].contains("councils/<room>.jsonl"));
        }
    }

    #[test]
    fn chat_words_write_classification() {
        let req = |w: Value| json!({ "words": w }).as_object().cloned().unwrap();
        assert!(!chat_words_writes(&req(json!(["beacons", "--json"]))));
        assert!(chat_words_writes(&req(json!(["beacons", "--post"]))));
        assert!(!chat_words_writes(&req(json!(["beacons", "--post", "--help"]))));

        assert!(!chat_words_writes(&req(json!(["chat", "retire-rooms"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "retire-rooms", "--dry"]))));
        assert!(chat_words_writes(&req(json!(["chat", "retire-rooms", "--apply"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "retire-rooms", "--apply", "--help"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "retire-rooms", "--apply", "--dry-run"]))));

        assert!(!chat_words_writes(&req(json!(["chat", "standup"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "council"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "verdict"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "restore-journal", "--positions"]))));
        assert!(!chat_words_writes(&req(json!(["chat", "restore-journal", "--positions", "--apply"]))));
    }
}
