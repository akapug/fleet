//! Run the shipped `rules/class_brief.ts` over a CLASS-only builder brief and print the verdict it returns.
//!
//! This is a behavioural receipt, not a test assertion: it compiles the real rule, drives the real QuickJS engine with a
//! real fact host, and prints the verdict kind and text, so a reader can see that the door NOTES the absent TARGET/BENCH
//! and does not refuse the spawn (mode `target` is the shipped default).
//!
//!   cargo run -p fleetd-hooks --example class_brief_probe -- <path-to-rules-dir>

use std::collections::BTreeMap;

use fleetd_hooks::host::{Engine, FactHost, RuleVerdict};
use fleetd_hooks::quickjs::QuickJsEngine;
use fleetd_hooks::{Call, Event};
use serde_json::{json, Value};

struct Settings(BTreeMap<String, Value>, Value);

impl FactHost for Settings {
    fn read(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "setting" => args
                .as_str()
                .and_then(|key| self.0.get(key).cloned())
                .ok_or_else(|| format!("no setting {args}")),
            "payload" => match args.as_str() {
                Some("tool_input") => Ok(self.1.clone()),
                Some("session_id") => Ok(json!("sess-class-brief-probe")),
                other => Err(format!("no payload {other:?}")),
            },
            "angles.named" => Ok(json!([])),
            other => Err(format!("no fact {other}")),
        }
    }
}

fn arm(engine: &QuickJsEngine, rule: &fleetd_hooks::host::Compiled, settings: &BTreeMap<String, Value>, extra: &str) -> RuleVerdict {
    let class = "CLASS: brief door | CURE: deletes the unassigned line | guard a census";
    let mut inputs = serde_json::Map::new();
    inputs.insert("prompt".into(), json!(format!("{class}\n{extra}")));
    inputs.insert("subagent_type".into(), json!("builder"));
    let call = Call::decode(
        Event::PreToolUse,
        serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Agent",
            "tool_input": inputs,
        }))
        .unwrap()
        .as_bytes(),
    )
    .expect("decode call");
    let mut host = Settings(settings.clone(), json!(inputs));
    match engine.run(rule, &call, &mut host) {
        fleetd_hooks::host::ScriptOutcome::Verdict { verdict, .. } => verdict,
        other => panic!("class-brief did not answer: {other:?}"),
    }
}

fn main() {
    let dir = fleetd_infra::argv::process_args()
        .into_iter()
        .next()
        .expect("usage: class_brief_probe <rules-dir>");
    let src = std::fs::read_to_string(std::path::Path::new(&dir).join("class_brief.ts")).expect("read class_brief.ts");
    let engine = QuickJsEngine::with_defaults();
    let rule = engine.compile("class_brief.ts", &src).expect("class_brief.ts compiles");
    let mut settings = BTreeMap::new();
    settings.insert("classbrief.mode".to_string(), json!("target"));
    settings.insert("classbrief.agent_types".to_string(), json!(["builder", "fixer"]));
    settings.insert("classbrief.prior_art_mode".to_string(), json!("off"));
    settings.insert("classbrief.angles_mode".to_string(), json!("off"));

    let without = arm(&engine, &rule, &settings, "");
    let with = arm(
        &engine,
        &rule,
        &settings,
        "TARGET: the exact artifact and the check that reads it\nBENCH: the command that measures it",
    );
    println!("WITHOUT TARGET/BENCH -> {}", describe(&without));
    println!("WITH TARGET/BENCH    -> {}", describe(&with));
}

fn describe(v: &RuleVerdict) -> String {
    match v {
        RuleVerdict::Note { text } => format!("note (spawn permitted): {text}"),
        RuleVerdict::Missing { lines, .. } => {
            format!("missing (refused): {:?}", lines.iter().map(|l| l.check.clone()).collect::<Vec<_>>())
        }
        RuleVerdict::Abstain => "abstain (spawn permitted, nothing to say)".to_string(),
        other => format!("{other:?}"),
    }
}
