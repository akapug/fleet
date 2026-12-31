//! Which tool calls wait for somebody else: `subagent_cap.machine_wait_commands` names them by a command's first words, and the
//! shell reader the guards use (`fleetd_infra::shell`) says which commands a call runs. A build, a test in the call's own
//! process or a command that only mentions one of them is work.

use fleetd_infra::shell::{self, basename, Command, ShellReadConfig};
use serde_json::Value;
use std::collections::BTreeMap;

/// The shell text of one tool call: a shell tool's `command`, or each shell template of a code-mode script (`script`: the
/// newest one, whose end a `Poll` waits for). Any other tool has none, and reads as work.
pub(crate) fn texts(call: &Value, script: &str) -> Vec<String> {
    let input = &call["input"];
    if let Some(command) = input["command"].as_str() {
        return vec![command.to_owned()];
    }
    match call["name"].as_str() {
        Some(tool) if fleetd_infra::transcript::REPL_TOOLS.contains(&tool) => templates(input["code"].as_str().unwrap_or_default()),
        Some("Poll") => templates(script),
        _ => Vec::new(),
    }
}

/// The text of each `\$\`...\`` template in `code`.
fn templates(code: &str) -> Vec<String> {
    code.split("$`").skip(1).filter_map(|rest| rest.split('`').next()).map(str::to_owned).collect()
}

/// Whether one of the commands in `texts` is one of `waits`, by its own words.
pub(crate) fn waits(texts: &[String], waits: &[String]) -> bool {
    let read = |text: &String| shell::read_with_config(text, None, &BTreeMap::new(), ShellReadConfig::default());
    texts.iter().filter_map(|text| read(text).ok()).any(|got| got.commands.iter().any(|c| waits.iter().any(|w| begins(c, w))))
}

/// `wait`'s first word is the program (a path in it matches a path's end) and its other words are the command's next ones.
fn begins(command: &Command, wait: &str) -> bool {
    let mut words = wait.split_whitespace();
    let (Some(program), Some(first)) = (words.next(), command.words.first().filter(|w| !w.dynamic)) else { return false };
    let named = basename(&first.text) == program || first.text == program || first.text.ends_with(&format!("/{program}"));
    let mut args = command.args().iter();
    named && words.all(|want| args.next().is_some_and(|a| !a.dynamic && a.text == want))
}
