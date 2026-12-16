//! `fleet capabilities [--public] [--json]`: the wired-substrate self-index (gen3 `fleetd/capabilityverb.py` over the catalog
//! `fleetd/hooks/capability.py` holds, fleet-rebuild d343085b0f, moved there from gen 1's fleet/capability.py).
//!
//! The catalog is gen3's eight rows, verbatim. The live/absent dot is gen3's probe (`is_wired`): a CORE row is live unless it
//! names a product whose entry unit is not installed (gen3 `PRODUCT_UNITS` maps `fab` to the module fleetd/fabric.py,
//! which neither gen3's tree nor this one ships, so both read it absent); a POWERPACK row is live by its explicit
//! `FLEET_CAP_<ID>` flag, else its executable on the CALLER's PATH, else its MCP server (no shipped row names one). gen3's
//! host-authored private powerpacks read an always-empty layer (`_authored_powerpacks`), so none is added here, and
//! `--public` keeps the public rows, which is every shipped row. READ-ONLY: it starts nothing.

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{dumps_indented_utf8, PyJson};
use std::collections::BTreeMap;

pub const USAGE: &str = "usage: fleet capabilities [--public] [--json]\nThe wired-substrate self-index: what fleet gives you, grouped CORE and POWERPACK, each row with the mechanism that makes it live and a live/absent dot. --public shows only the shareable set (private-hold powerpacks withheld); --json prints the rows as itself. READ-ONLY: it probes the backing each row names and starts nothing";

/// The caller environment the probe reads: the PATH a powerpack's executable is looked up on, and each powerpack's flag.
pub const CALLER_ENV: [&str; 2] = ["PATH", "FLEET_CAP_RECALL"];

/// One catalog row: (field, value) in gen3's order; `tier`, `visibility`, and optional `product` / `exe` / `mcp`.
type Row = &'static [(&'static str, &'static str)];

/// gen3 hooks/capability.py `TOOLS`, verbatim.
pub const TOOLS: [Row; 8] = [
    &[("id", "chat-deliver"), ("verb", "fleet chat deliver"), ("tool", "fleet chat deliver"),
      ("what", "push a per-toolcall whisper to the fleet — fires on EVERY tool call, fleet-wide (the a2a/whisper/meld primitive)"),
      ("wired_via", "the PostToolUse hook (fleet chat)"),
      ("keywords", "a2a,whisper,per-toolcall,per toolcall,whisper meld,meld,deliver,broadcast,tell the fleet,push to the fleet,nudge the fleet,agent-to-agent,steer another agent,inject into another"),
      ("tier", "core"), ("visibility", "public")],
    &[("id", "meld"), ("verb", "fleet chat meld"), ("tool", "fleet chat meld"),
      ("what", "converge with another seat live — agree the plan and the bar in one exchange instead of N async review rounds"),
      ("wired_via", "fleet chat meld + the meld skill (playbook)"),
      ("keywords", "meld,a2a,second opinion,another seat,another model,second seat,another take,pair with,two models,cross-family,reach consensus,reach agreement,can we agree,agree on this,get on the same page,same page,hash this out,hash it out,sync up,another perspective,another agent,bounce this off,bounce it off,we disagree,resolve the disagreement,converge with a peer,converge with another,align with a peer"),
      ("tier", "core"), ("visibility", "public")],
    &[("id", "council"), ("verb", "/com (council-of-models)"), ("tool", "council-of-models skill"),
      ("what", "run a multi-model panel beneath one acting agent — proposers draft independently, you synthesize (Hermes MoA)"),
      ("wired_via", "the council-of-models skill (/com)"),
      ("keywords", "council,com,panel of models,multi-model,proposers,moa,model diversity,panel,ensemble"),
      ("tier", "core"), ("visibility", "public")],
    &[("id", "dispatch"), ("verb", "fab dispatch / lr"), ("tool", "fab dispatch"),
      ("what", "hand a bounded task to another seat and track it to done (the durable dispatch ledger + land-request loop)"),
      ("wired_via", "fab dispatch + lr (the dispatch ledger)"),
      ("keywords", "dispatch,delegate,hand off,handoff,land request,land-request,farm out,assign to,another seat do,review loop,track to done"),
      ("product", "fab"), ("tier", "core"), ("visibility", "public")],
    &[("id", "pending"), ("verb", "fleet chat pending"), ("tool", "fleet chat pending"),
      ("what", "see whether your @mention/DM was SEEN or ACTED on, which addressees are STRANDED, and which @names this roster could not resolve — the SENT/SEEN/ACTED consume ladder, so a silent reply is never mistaken for lost"),
      ("wired_via", "fleet chat pending + the ack-ladder consume ladder"),
      ("keywords", "did they see,did they see it,was it seen,did they act,did they ack,did they read it,did my message land,did it reach,no reply,no response,unanswered,who has not responded,waiting on a reply,message stranded,stranded,did it get delivered,ghosted"),
      ("tier", "core"), ("visibility", "public")],
    &[("id", "work-claims"), ("verb", "fab work claim"), ("tool", "fab work claim"),
      ("what", "claim a lane/worktree before touching it so two seats never collide on the same work"),
      ("wired_via", "fab work (the claims lane + worktree locks)"),
      ("keywords", "claim a lane,work claim,lane ownership,who owns,collision,avoid overlap,double-claim,claim the task,worktree lock"),
      ("product", "fab"), ("tier", "core"), ("visibility", "public")],
    &[("id", "store"), ("verb", "fleet premise / coach / store"), ("tool", "fleet premise"),
      ("what", "capture a durable premise/heuristic/lexicon that JIT-surfaces on relevant prompts (this index rides the same lane)"),
      ("wired_via", "fleet store + the inject JIT resolver"),
      ("keywords", "remember this,from now on,make this a rule,capture a premise,durable rule,learn this,standing truth,add to the store,never again,canon"),
      ("tier", "core"), ("visibility", "public")],
    &[("id", "recall"), ("verb", "cv search / cv pack (the recall skill)"), ("tool", "cv search --json"),
      ("what", "cold search over past agent sessions — 'have we solved this before / where's the prior art'"),
      ("wired_via", "cv search --json and the recall skill"),
      ("keywords", "recall,have we solved,solved this before,prior art,prior session,past session,cold recall,already solved,seen this before,did we do this,previously,dejavu"),
      ("tier", "powerpack"), ("visibility", "public"), ("exe", "cv")],
];

fn field(row: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    row.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// gen3 `_flag`: FLEET_CAP_<ID> as 1/true/yes/on or 0/false/no/off/''; anything else defers to the row's own probe.
fn flag(id: &str, env: &BTreeMap<String, String>) -> Option<bool> {
    let raw = env.get(&format!("FLEET_CAP_{}", id.to_uppercase().replace('-', "_")))?;
    match raw.trim().to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

const MAX_PATH_ENTRIES: usize = 256;

/// gen3 `_exe_on_path`: an executable file named `name` on the PATH the caller passed; the front's own PATH is not read.
fn exe_on_path(name: &str, env: &BTreeMap<String, String>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return false;
    }
    env.get("PATH").is_some_and(|path| {
        path.split(':')
            .filter(|d| !d.is_empty())
            .take(MAX_PATH_ENTRIES)
            .filter(|d| std::path::Path::new(d).is_absolute())
            .any(|dir| {
                std::fs::metadata(std::path::Path::new(dir).join(name))
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    })
}

/// gen3 `is_wired`.
pub fn is_wired(row: &[(&'static str, &'static str)], env: &BTreeMap<String, String>) -> bool {
    if field(row, "tier") == Some("core") {
        // gen3 `product_installed`: no product's entry unit (fleetd/fabric.py for `fab`) ships, so a row naming one reads absent.
        return field(row, "product").is_none();
    }
    if let Some(f) = field(row, "id").and_then(|id| flag(id, env)) {
        return f;
    }
    if let Some(exe) = field(row, "exe") {
        return exe_on_path(exe, env);
    }
    // A row naming an MCP server would probe the caller's config home here; no shipped row names one.
    false
}

/// gen3 `rows`: every catalog row with its live dot; `public` keeps the public ones.
fn rows(public: bool, env: &BTreeMap<String, String>) -> Vec<(Row, bool)> {
    TOOLS.iter().copied()
        .filter(|r| !public || field(r, "visibility") == Some("public"))
        .map(|r| (r, is_wired(r, env)))
        .collect()
}

/// gen3 `render`: CORE then POWERPACK, each row a dot, its verb and what, then its wired-via.
fn render(rows: &[(Row, bool)]) -> Vec<String> {
    let mut lines = vec!["fleet capabilities — what fleet gives you (● live · ○ absent)".to_owned(), String::new()];
    for (tier, label) in [("core", "CORE"), ("powerpack", "POWERPACK")] {
        let group: Vec<&(Row, bool)> = rows.iter().filter(|(r, _)| field(r, "tier") == Some(tier)).collect();
        if group.is_empty() {
            continue;
        }
        lines.push(label.to_owned());
        for (r, live) in group {
            let hold = if field(r, "visibility") == Some("public") { "" } else { "  [hold: private]" };
            lines.push(format!("  {} {} — {}{hold}", if *live { "●" } else { "○" }, field(r, "verb").unwrap_or(""), field(r, "what").unwrap_or("")));
            lines.push(format!("      wired via {}  ·  {}", field(r, "wired_via").unwrap_or(""), if *live { "live" } else { "absent" }));
        }
        lines.push(String::new());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// gen3 `json.dumps(rows, indent=2, ensure_ascii=False, sort_keys=True)`.
fn as_json(rows: &[(Row, bool)]) -> Vec<String> {
    let docs = rows.iter().map(|(r, live)| {
        let mut pairs: Vec<(String, PyJson)> = r.iter().map(|(k, v)| (k.to_string(), PyJson::Str(v.to_string()))).collect();
        pairs.push(("live".into(), PyJson::Bool(*live)));
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        PyJson::Object(pairs)
    }).collect();
    dumps_indented_utf8(&PyJson::Array(docs), 2).split('\n').map(str::to_owned).collect()
}

/// `fleet capabilities ...` (gen3 `serve`): `args` are the words after the verb, `env` the caller's environment.
pub fn serve(args: &[String], env: &BTreeMap<String, String>) -> CliAnswer {
    let (mut public, mut json) = (false, false);
    for word in args {
        match word.as_str() {
            "--public" => public = true,
            "--json" => json = true,
            "-h" | "--help" | "help" => return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect()),
            other => {
                return CliAnswer::refuse(2, format!("fleet capabilities: unknown arg {} ({})", fleetd_infra::text::repr(other), USAGE.split('\n').next().unwrap_or(USAGE)));
            }
        }
    }
    let got = rows(public, env);
    CliAnswer::out(0, if json { as_json(&got) } else { render(&got) })
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[test]
    fn hardening_exe_on_path_blocks_traversal_relative_dirs_and_path_dos() {
        let dir = std::env::temp_dir().join(format!(
            "hardening-caps-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("cv");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. Absolute or traversal exe name must never bypass PATH.
        let mut env_none = BTreeMap::new();
        env_none.insert("PATH".into(), "/nonexistent-hardening-path".into());
        let abs_row = [("tier", "powerpack"), ("exe", "/bin/sh")];
        assert!(
            !is_wired(&abs_row, &env_none),
            "absolute exe name must not bypass PATH"
        );

        // 2. Relative PATH entry must not probe relative to daemon cwd.
        let cwd = std::env::current_dir().unwrap();
        let mut rel = PathBuf::new();
        for _ in 0..cwd.components().count() {
            rel.push("..");
        }
        if let Ok(stripped) = dir.strip_prefix("/") {
            rel.push(stripped);
        }
        assert!(!rel.is_absolute());
        let mut env_rel = BTreeMap::new();
        env_rel.insert("PATH".into(), rel.to_string_lossy().into_owned());
        assert!(
            !exe_on_path("cv", &env_rel),
            "relative PATH entry must not be probed against daemon cwd"
        );

        // 3. Unbounded PATH stat storm must be capped.
        let mut entries: Vec<String> = (0..300)
            .map(|i| format!("/nonexistent-hardening-dir-{i}"))
            .collect();
        entries.push(dir.to_string_lossy().into_owned());
        let mut env_many = BTreeMap::new();
        env_many.insert("PATH".into(), entries.join(":"));
        let got_many = exe_on_path("cv", &env_many);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !got_many,
            "PATH scan must stop at a bounded entry limit instead of scanning 300+ dirs"
        );
    }
}
