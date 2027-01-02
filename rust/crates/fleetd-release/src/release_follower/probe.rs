
use super::Host;
use std::path::Path;

/// The verb a release's own fleetd answers with its cases (`fleetd tick release follow probe-cases`).
pub const PROBE_CASES_VERB: &str = "probe-cases";

/// (name, the command the envelope holds, the answer it must get). `{rel}` is the release's folder. The refusal is
/// file-write/hub-kept's, a guard shipped `fixed`: the Guards page cannot make it a note.
const OWN: [(&str, &str, &str); 2] = [("allow", "printf ok", "allow"), ("deny", "mv {rel}/hook-probe-x /tmp/", "deny")];

/// At most this many cases are asked: each may take ten seconds of a flip.
const MOST: usize = 8;

/// How long the call for the cases may take: it prints one line, and the follow lock is held meanwhile.
const WITHIN_S: u64 = 30;

/// One case: its name, the command asked about, and the answer wanted.
pub type Case = (String, String, String);

fn own_cases() -> Vec<Case> {
    OWN.iter().map(|(name, cmd, want)| ((*name).to_owned(), (*cmd).to_owned(), (*want).to_owned())).collect()
}

/// The whole call the follower makes of a release's fleetd.
pub fn probe_cases_argv(bin: &str) -> [String; 5] { [bin, "tick", "release", "follow", PROBE_CASES_VERB].map(str::to_owned) }

/// This version's cases, one line of JSON.
pub fn probe_cases_json() -> String { serde_json::json!(own_cases()).to_string() }

/// The cases `rel` is judged by: those its own sealed fleetd names. A release from before the verb answers a usage error,
/// and any failure of that call but one is met the same way: with this version's own cases, which hold no less than they did.
/// A call that hangs, an answer that is no list, or lacks a call that must be allowed or one that must be refused, certifies nothing.
/// -> the cases, `{rel}` filled in, and whose they are.
pub(super) fn cases_of(host: &mut dyn Host, rel: &Path) -> Result<(Vec<Case>, &'static str), String> {
    let bin = rel.join("bin/fleetd").display().to_string();
    let (code, out) = host.run_within(&probe_cases_argv(&bin), rel, WITHIN_S);
    if code == -2 { return Err(format!("{bin} {PROBE_CASES_VERB} timed out after {WITHIN_S} s")); }
    let (cases, whose) = if code == 0 {
        // What the program said beside it (a warning on stderr) stands before or after the list, never in its line.
        let line = out.lines().rev().find(|l| l.starts_with('[')).unwrap_or_default();
        let cases: Vec<Case> = serde_json::from_str(line).map_err(|e| format!("{bin} {PROBE_CASES_VERB} named no probe cases: {e}"))?;
        let has = |want: &str| cases.iter().any(|c| c.2 == want);
        if !has("allow") || !has("deny") || cases.len() > MOST || cases.iter().any(|c| c.2 != "allow" && c.2 != "deny") {
            return Err(format!("{bin} {PROBE_CASES_VERB}: its cases need an allow and a deny, nothing else, at most {MOST}; it named {}", cases.len()));
        }
        (cases, "its own")
    } else {
        (own_cases(), "the follower's")
    };
    let at = rel.display().to_string();
    Ok((cases.into_iter().map(|(name, cmd, want)| (name, cmd.replace("{rel}", &at), want)).collect(), whose))
}
