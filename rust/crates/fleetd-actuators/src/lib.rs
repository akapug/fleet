
#![forbid(unsafe_code)]

// A `git` too old for a flag, for the tests that prove the flagless path (rust/testsupport/oldgit.rs).
#[cfg(test)]
#[path = "../../../testsupport/oldgit.rs"]
mod oldgit;

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "fire, team tools, actuators";

/// The CLI ledger's duty-14 verbs no composed duty-14 duty claims yet, each with why: the front answers them `not_implemented` naming duty 14.
pub const UNSERVED: [(&str, &str); 5] = [
    ("clarity", "cut: the word and its verb are gone; the ledger row stays until land-regen retires it"),
    ("interview", "cut: the word and its verb are gone; the ledger row stays until land-regen retires it"),
    ("fire", "retired: the setting fire.cure_red stops the cures of red tests, the console's Fire page shows them"),
    ("superfan", "cut: watchers and the served verb are gone; the ledger row stays until land-regen retires it"),
    ("telegram", "retired phone bridge; never used or tested, not served"),
];


/// The crate's process-wide memos no duty holds, for the front's heap census: the sealed ledgers' verdicts.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    fire::census()
}

pub mod digest;
pub use digest::Digest;
mod duty14;
pub mod resident;
pub use duty14::{reads_caller_env, SecretsNotify, CALLER_ENV};
mod elder;
pub use elder::Elder;
pub mod fire;
mod cure_beside;
mod cure_edits;
mod cure_land;
pub mod cure_rules;
pub mod cure_up;
pub mod fire_cure;
pub mod notify_cli;
pub mod obligation_digest;
mod reflex;
pub use reflex::Reflex;
pub mod secrets_cli;
pub mod score;
pub use score::Score;
pub mod suite_cost;
pub mod work_cost;
pub mod tuning;
pub mod secrets_notify;
pub mod slice;
pub mod superfan;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current UNIX timestamp in seconds.
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Atomically write bytes to `path` via a temp file in the same directory and rename.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], mode_0600: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mode = if mode_0600 { 0o600 } else { 0o644 };
    fleetd_infra::fs::replace_atomic(path, bytes, fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|err| match err {
            fleetd_infra::fs::ReplaceError::NotPublished(e)
            | fleetd_infra::fs::ReplaceError::PublishedButNotSynced(e) => e,
        })
}

/// Ensure a directory exists with `0700` permissions on Unix.
pub(crate) fn ensure_dir_0700(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Execution context for the Duty 14 verb router.
///
/// It carries secrets: `stdin` is the one channel a secret value is read from (`secrets put` /
/// `secrets rotate`), and `env` can hold a token. `Debug` is written by
/// hand so neither reaches a log or a panic message.
#[derive(Clone)]
pub struct Duty14Context {
    pub state_root: PathBuf,
    pub repo_root: PathBuf,
    pub env: BTreeMap<String, String>,
    pub stdin: String,
    pub now_override: Option<u64>,
    /// The fleet-global tree whose settings (`tool_secrets.*`, `notify.*`) a verb reads; empty reads the
    /// shipped defaults.
    pub global: PathBuf,
    /// The proved caller's identity row the front attested (its `capabilities` list gates `secrets`), None when the
    /// call carried none.
    pub caller: Option<serde_json::Value>,
    pub cwd: Option<PathBuf>,
}

/// Whether an environment name holds a secret, by name alone (its value is never inspected).
fn is_secret_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "API_KEY",
        "APIKEY",
        "PRIVATE",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
        || upper.ends_with("_KEY")
        || upper == "KEY"
}

impl std::fmt::Debug for Duty14Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: BTreeMap<&str, &str> = self
            .env
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str(),
                    if is_secret_env(k) {
                        "[REDACTED]"
                    } else {
                        v.as_str()
                    },
                )
            })
            .collect();
        f.debug_struct("Duty14Context")
            .field("state_root", &self.state_root)
            .field("repo_root", &self.repo_root)
            .field("env", &env)
            // The stdin value is the secret channel; show that it is set, never its bytes.
            .field(
                "stdin",
                &if self.stdin.is_empty() {
                    "empty".to_string()
                } else {
                    format!("[REDACTED: {} bytes]", self.stdin.len())
                },
            )
            .field("now_override", &self.now_override)
            .field("global", &self.global)
            .field("caller", &self.caller.as_ref().map(|_| "[attested]"))
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl Duty14Context {
    pub fn new(state_root: impl Into<PathBuf>, repo_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
            repo_root: repo_root.into(),
            env: BTreeMap::new(),
            stdin: String::new(),
            now_override: None,
            global: PathBuf::new(),
            caller: None,
            cwd: None,
        }
    }

    /// The same context reading settings under `global`.
    pub fn with_global(mut self, global: impl Into<PathBuf>) -> Self {
        self.global = global.into();
        self
    }

    /// The same context for the attested caller `caller`.
    pub fn with_caller(mut self, caller: Option<serde_json::Value>) -> Self {
        self.caller = caller;
        self
    }


    pub fn with_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }

    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = stdin.into();
        self
    }

    pub fn with_now(mut self, ts: u64) -> Self {
        self.now_override = Some(ts);
        self
    }
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-actuators-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_on_failed_rename() {
        let dir = scratch("tmp-leak");
        let target = dir.join("secret.bin");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("child"), b"x").unwrap();

        let err = atomic_write(&target, b"TOP-SECRET-VALUE", true);
        assert!(err.is_err(), "rename over non-empty directory must fail");

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "secret.bin")
            .collect();
        assert!(leftovers.is_empty(), "failed atomic_write must not leak secret temp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

}
