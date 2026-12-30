use crate::{notify_cli, secrets_cli, Duty14Context};
use fleetd_infra::duty::{Call, Duty, Refusal, WORDS_OP, Writes};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The words this duty answers.
pub const VERBS: &[&str] = &["secrets", "notify"];

const WRITES: [(&str, &str); 9] = [
    ("notify", "push"),
    ("secrets", "put"),
    ("secrets", "bind"),
    ("secrets", "unbind"),
    ("secrets", "rotate"),
    ("secrets", "remove"),
    ("secrets", "admin-grant"),
    ("secrets", "render-proxy"),
    ("secrets", "run"),
];

const CALLER_ENV_VERBS: [&str; 1] = ["notify"];

/// The caller-environment names duty 14 reads, and no other: what the front may hand it from the peer.
///
/// The same names as notify_cli's `TOPIC_ENVS` (held by a test).
pub const CALLER_ENV: [&str; 2] = [
    "FLEET_NTFY_TOPIC",
    "MELD_NTFY_TOPIC",
];

/// Whether a `cli.run` request's words are one of duty 14's that read the caller's environment, so the front reads the
/// peer for it; every other call carries none.
pub fn reads_caller_env(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().is_some_and(|verb| CALLER_ENV_VERBS.contains(&verb.as_str()))
}

pub struct SecretsNotify {
    global: PathBuf,
    state_root: PathBuf,
}

impl SecretsNotify {
    /// The duty over the fleet-global tree `global` (its settings) and fleetd's state root `state_root` (the default
    /// vault `<state_root>/tool-secrets`, the push ledger).
    pub fn new(global: &Path, state_root: &Path) -> Self {
        Self { global: global.to_owned(), state_root: state_root.to_owned() }
    }
}

fn words_write(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    let (Some(verb), Some(child)) = (words.first(), words.get(1)) else {
        return false;
    };
    if notify_cli::asks_help(&words)
        || words.iter().take_while(|w| w.as_str() != "--").any(|w| w.as_str() == "--dry-run")
    {
        return false;
    }
    if verb == "secrets" && child == "id" {
        return words[2..].iter().take_while(|w| w.as_str() != "--").any(|w| w.as_str() == "--mint");
    }
    WRITES.iter().any(|(v, c)| v == verb && c == child)
}

impl Duty for SecretsNotify {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        VERBS
    }
    /// [`CALLER_ENV`] for a notify call ([`reads_caller_env`]), none for any other.
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        if reads_caller_env(request) { &CALLER_ENV } else { &[] }
    }
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(words_write as Writes)
    }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        let Some(verb) = words.first().filter(|w| VERBS.contains(&w.as_str())) else {
            return Err(Refusal::new("unsupported_operation"));
        };
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let mut ctx = Duty14Context::new(&self.state_root, &self.state_root)
            .with_global(&self.global)
            .with_caller(call.caller.cloned())
            .with_stdin(call.stdin().unwrap_or(""));
        ctx.cwd = call.request.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        let env = call.request.get("env").and_then(Value::as_object);
        if let Some(env) = env {
            ctx.env = env
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect();
        }
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        let answer = match verb.as_str() {
            "secrets" => secrets_cli::cli(&args, &ctx),
            other => notify_cli::cli(other, &args, &ctx),
        };
        Ok(answer.to_value())
    }
}
