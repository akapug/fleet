//! Which names of a caller's environment its hooks get. A caller's environment holds keys, so hosted rules and the fact
//! readers are handed the names listed here and nothing else (`Call::with_peer_environ`).
//!
//! So every name the sources ask for stands in one of the two lists below (the test at the end reads the sources),
//! and a rule that asks for one built at run time is told of in the log.

/// Handed over. None may hold a secret.
pub(crate) const HANDED: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "XDG_CONFIG_HOME",
    "GH_CONFIG_DIR",
    "FLEET_CHAT_NAME",
    "MELD_CHAT_NAME",
    "FLEET_SEAT",
    // The seat's declared role (e.g. `lead`, `hubkeeper`), read by hub-load-guard.
    "FLEET_SEAT_ROLE",
    "FLEET_CHAT_DIR",
    "FLEET_CHAT_ROOM",
    "MELD_CHAT_ROOM",
    "PWD",
    "FLEET_POWER_COMPACT",
    // The caller's command search path: legacy-fence resolves a bare `fab` on it, as the shell will, to tell a legacy
    // client from the current one (rules/legacy_fence.ts). A list of directories, no credential.
    "PATH",
    // Where a relative `cd` of the call may land: the shell reader names no folder for one while it is set.
    "CDPATH",
    // The caller's own Claude home: where its transcripts and skills lie (facts/lane_stop.rs).
    "CLAUDE_CONFIG_DIR",
    // How Claude was started: a headless run has no pane the owner reads (away_ending.rs, prompt_lanes.rs, hub_cost.ts).
    "CLAUDE_CODE_ENTRYPOINT",
    // Which program and model the seat runs: its prose budget (inject_format.rs), what a helper's model word runs there
    // (rules/fable_spawn.ts), the fold score's family (powercompact/attach.rs), Grok's start (rules/lead_hand.ts).
    "FLEET_AGENT_HARNESS",
    "FLEET_MODEL_ID",
    "FLEET_MODEL_FAMILY",
    "FLEET_MODEL_BACKEND",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    // One prompt's profile over the host's (inject_format.rs `is_lean_profile`).
    "FLEET_PROFILE",
    // Which day "tomorrow" is when `owner.timezone` is unset (facts/seat.rs).
    "TZ",
    "TMPDIR",
    "CLAUDE_CODE_TMPDIR",
    "FLEET_HELPER_AGENT",
];

/// Asked for by a reader and held back on purpose, with why. The reader sees the name as not set.
pub(crate) const HELD_BACK: &[(&str, &str)] = &[
    ("FAB_ALLOW_LOCAL_SUITE", "opens the local build guard; handing it over loosens a guard and wants its own review"),
    ("FLEETD_KEY_FILE", "names a key; SessionStart reads it natively, and no hosted rule may"),
    ("FLEET_CHAT_SESSION", "the payload's session is the one that counts"),
    ("FAB_HOME", "the front answers for its own fab, which no caller chooses"),
    ("FLEET_HOME", "the front refuses a caller of another fleet home before a hook runs"),
    ("MELD_HOME", "as FLEET_HOME"),
    ("FAB_NODES", "the front's own node list, which no caller chooses"),
    ("FABD_STATE_DIR", "the front's own fabd, which no caller chooses"),
    ("FABD_SOCKET", "the front's own fabd, which no caller chooses; read from the front's process"),
    ("FABD_TOKEN_FILE", "names a fabd credential file; read from the front's process, never a caller"),
    ("FLEETD_STATE_ROOT", "the front's own state, read from its process"),
    ("FLEET_RELEASE_ROOT", "the front's own release, read from its process"),
    ("FLEET_ADOPTED_DIR", "read from the front's process"),
    ("MELD_ADOPTED_DIR", "read from the front's process"),
    ("MELD_CHAT_DIR", "a former name; a launch sets FLEET_CHAT_DIR"),
    // An exported one is not seen by the push checks, only one written on the command itself.
    ("GIT_CONFIG_COUNT", GIT),
    ("GIT_CONFIG_GLOBAL", GIT),
    ("GIT_CONFIG_NOSYSTEM", GIT),
    ("GIT_CONFIG_PARAMETERS", "git -c lines, which can hold a login header; as the other git words, handing it over changes the push guard"),
    ("GIT_CONFIG_SYSTEM", GIT),
    ("GIT_SSH_COMMAND", GIT),
    ("GIT_DIR", GIT),
    ("GIT_COMMON_DIR", GIT),
    ("GIT_INDEX_FILE", GIT),
    ("GIT_WORK_TREE", GIT),
];
const GIT: &str = "git's own words can hold a credential, and they steer the push guard: a change there wants its own review";

/// A rule asked for `name`, which stands in neither list: said once a name when the caller does have it, so an empty
/// answer is never taken for "not set". `caller` is the pid whose environment the front read.
pub(crate) fn asked(name: &str, caller: Option<i32>) {
    use fleetd_seats::census::ProcFs;
    static SAID: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    const SAID_MAX: usize = 64;
    if HANDED.contains(&name) || HELD_BACK.iter().any(|(held, _)| *held == name) {
        return;
    }
    let has = |raw: &[u8]| raw.split(|b| *b == 0).any(|pair| pair.strip_prefix(name.as_bytes()).is_some_and(|rest| rest.starts_with(b"=")));
    // fail-open-allow: a line for the log; the rule's own answer does not depend on it
    if !caller.and_then(|pid| fleetd_seats::census::RealProc::default().file(pid, "environ").ok()).is_some_and(|raw| has(&raw)) {
        return;
    }
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < SAID_MAX && said.insert(name.to_owned()) {
        eprintln!("fleetd: a hook rule asked for the caller's {name}, which is set but not handed to hooks (fleetd-hooks peerenv.rs): it read as not set");
    }
}

#[cfg(test)]
mod tests {
    use super::{HANDED, HELD_BACK};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    fn sources(dir: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, suffix, out);
            } else if path.to_str().is_some_and(|p| p.ends_with(suffix)) {
                out.push(path);
            }
        }
    }

    /// The upper-case name `text` starts with, and what follows it.
    fn name(text: &str) -> Option<(&str, &str)> {
        let end = text.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')).unwrap_or(text.len());
        (end > 1).then(|| text.split_at(end))
    }

    /// Every name `text` asks an environment map for: `environ.get("X")` on any receiver called an environment, the
    /// readers' own short forms, and a hosted rule's `fact("env", "X")` and `"env:X"`. A constant is given by its ident.
    fn asks(text: &str) -> BTreeSet<String> {
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ").replace(" .", ".").replace("( ", "(");
        let mut out = BTreeSet::new();
        for call in [".get(", ".contains_key("] {
            for (at, _) in flat.match_indices(call) {
                let word = flat[..at].rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or("");
                if !word.contains("env") { continue; }
                let arg = &flat[at + call.len()..];
                if let Some((n, _)) = arg.strip_prefix('"').and_then(name).filter(|(_, rest)| rest.starts_with('"')) {
                    out.insert(n.to_owned());
                } else if let Some((n, _)) = name(arg[..arg.find(')').unwrap_or(0)].rsplit("::").next().unwrap_or("")) {
                    out.insert(format!("const {n}"));
                }
            }
        }
        for form in ["env(\"", "given(\"", "held(\"", "unsettled(\"", "fact(\"env\", \"", "\"env:"] {
            for (at, _) in flat.match_indices(form) {
                // `.env("X", value)` sets a child's environment, and `my_env("X")` is another function.
                let own = !flat[..at].ends_with(|c: char| c == '.' || c == '_' || c.is_ascii_alphanumeric()) || form.starts_with("fact");
                if let Some((n, _)) = name(&flat[at + form.len()..]).filter(|(_, rest)| own && rest.starts_with('"')) {
                    out.insert(n.to_owned());
                }
            }
        }
        if flat.contains("fab_home_in(&|k| environ") || flat.contains("fab_home_in(&|k| self.environ") {
            out.extend([fleetd_infra::fabhome::FAB_ENV].into_iter().chain(fleetd_infra::fabhome::HOME_ENV).map(str::to_owned));
        }
        out
    }

    #[test]
    // danger: false-green: a rule reads "not set" for a word the seat did set, answers wrongly for it, and says nothing
    fn every_name_a_hook_asks_of_its_caller_is_handed_over_or_held_back_with_a_reason() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut rust, mut rules) = (Vec::new(), Vec::new());
        sources(&root.join("src"), ".rs", &mut rust);
        sources(&root.join("../../../rules"), ".ts", &mut rules);
        // These two are handed the whole environment, natively, before the list applies.
        let whole = ["src/sessionstart.rs", "src/adapters.rs", "src/peerenv.rs"];
        let mut asked: BTreeMap<String, String> = BTreeMap::new();
        for path in rust.iter().chain(&rules) {
            if whole.iter().any(|w| path.ends_with(w)) || path.to_str().unwrap().ends_with("tests.rs") { continue; }
            let text = std::fs::read_to_string(path).unwrap();
            // Without its test modules, which can stand in the middle (facts/mod.rs) and name another file (`mod tests;`).
            let mut parts = text.split("\n#[cfg(test)]\nmod ");
            let mut code = parts.next().unwrap().to_owned();
            for part in parts {
                let inline = part.lines().next().unwrap().ends_with('{');
                code.push_str(if inline { part.split_once("\n}\n").map_or("", |(_, after)| after) } else { part });
            }
            for n in asks(&code) {
                let n = match n.as_str() {
                    "const PANE_ENV" => fleetd_seats::host::PANE_ENV.to_owned(),
                    "const ENV_ENABLE" => crate::powercompact::ENV_ENABLE.to_owned(),
                    "const HELPER_AGENT_ENV" => fleetd_chat::delivery::HELPER_AGENT_ENV.to_owned(),
                    // Read from the whole request, not from the list.
                    "const PATIENCE_ENV" => continue,
                    n => n.to_owned(),
                };
                asked.entry(n).or_insert_with(|| path.display().to_string());
            }
        }
        for seen in ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_ENTRYPOINT", "FLEET_MODEL_ID", "FLEET_MODEL_BACKEND", "FLEET_CHAT_ROOM", "GIT_SSH_COMMAND", "FLEET_RELEASE_ROOT"] {
            assert!(asked.contains_key(seen), "the scan no longer sees {seen}: {asked:?}");
        }
        let listed = |n: &str| HANDED.contains(&n) || HELD_BACK.iter().any(|(held, _)| *held == n);
        let unlisted: Vec<_> = asked.iter().filter(|(n, _)| !listed(n)).collect();
        assert!(unlisted.is_empty(), "asked of the caller and in neither list, so it reads as not set (src/peerenv.rs): {unlisted:?}");
        let idle: Vec<_> = HELD_BACK.iter().map(|(n, _)| *n).filter(|n| !asked.contains_key(*n) || HANDED.contains(n)).collect();
        assert!(idle.is_empty(), "held back, but nobody asks for it or it is handed over too: {idle:?}");
    }
}
