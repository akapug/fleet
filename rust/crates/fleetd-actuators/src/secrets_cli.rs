//! Capability gates come before any vault I/O: put, rotate and remove need `tool_secrets.put`; bind and unbind
//! `tool_secrets.grant`; run `tool_secrets.use`. A refused gate writes nothing, its audit row included.
use crate::secrets_notify::fleet_settings;
use crate::Duty14Context;
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{HeldDirectory, LockGuard};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use fleetd_infra::json::truthy;

const PUT: &str = "tool_secrets.put";
const USE: &str = "tool_secrets.use";
const SECRET_GRANT: &str = fleetd_seats::identity::SECRET_GRANT;
const AGE_SUFFIX: &str = ".age";
const IDENTITY_NAME: &str = "age-identity.txt";
/// The largest identity file read, in bytes.
const IDENTITY_MAX_BYTES: usize = 16_384;
const AGE_OVERHEAD: usize = 65536;
const ADMIN_KEY_FILE: &str = "admin-key.json";
const OUTPUT_MODES: [&str; 2] = ["none", "redacted"];
const RECIPIENTS_KEY: &str = "tool_secrets.age_recipients";
const BACKEND_KEY: &str = "tool_secrets.backend";
/// Default number of audit rows `fleet secrets log` prints.
const LOG_LINES: usize = 200;
/// The files `put|rotate --from-file` may read: path globs, `~/` the fleet user's home, `*` never crossing a `/`.
const FROM_FILE_ALLOW_KEY: &str = "tool_secrets.from_file_allow";
/// The largest file `--from-file` reads, in bytes; a larger one is refused unread past the cap.
const FROM_FILE_MAX_BYTES: usize = 65_536;
/// The fingerprint a `--from-file` store prints: this many hex characters of the value's sha256.
const FINGERPRINT_HEX: usize = 12;
/// toolsecrets.py `Vault.lock` waits `pk.DEFAULT_LOCK_WAIT_S` for the vault directory's flock.
const VAULT_LOCK_WAIT: Duration = Duration::from_secs(30);
/// `_audit_log` reads at most this tail of the audit file.
const LOG_TAIL_BYTES: u64 = 4 * 1024 * 1024;
pub const BIND_UNSERVED: &str = "secret_bind_unserved";
const BIND_UNSERVED_WHY: &str =
    "the store's bind receipts (fleetd.tool_secrets/1) are not supported here; nothing was bound or unbound";

/// toolsecrets.py `USAGE`.
pub const USAGE: &str = "usage: fleet secrets run REF [--env NAME] -- /ABS/TOOL [ARGS...]   (fleetd runs TOOL with NAME=<REF's value> and NAME_FILE=<a 0600 key file holding it>, its stdin the caller's; NAME defaults to REF upper-cased, - and . as _; you get its exit code, and its output only where the binding says redacted)
       fleet secrets put REF [--from-file /ABS/PATH --json-path A.B | --env-key NAME]   (a new reference; the value is read from stdin, or fleetd reads the one value out of a file tool_secrets.from_file_allow admits and prints only its fingerprint; needs tool_secrets.put)
       fleet secrets rotate REF [--from-file /ABS/PATH --json-path A.B | --env-key NAME]   (an existing reference's new value, from stdin or a file as put takes it; needs tool_secrets.put)
       fleet secrets remove REF   (deletes a reference's value; needs tool_secrets.put)
       fleet secrets admin-grant down   (the migration's down path: revokes the admin key's migrated tool_secrets.grant)
       fleet secrets bind REF /ABS/TOOL IDENTITY [--output none|redacted]   (needs tool_secrets.grant)
       fleet secrets unbind REF /ABS/TOOL IDENTITY   (needs tool_secrets.grant)
       fleet secrets render-proxy <global>/seats/SEAT --provider P --model M --upstream-key-ref REF [--port N]   (renders that folder's proxy config.yaml with REF's value as the provider's outbound key: written into config.yaml's own inode so the running proxy's watch still fires, the seat register untouched; answers written or unchanged; needs tool_secrets.use and either your own seat or effective seats.manage)
       fleet secrets log      (the newest 200 audit rows: who, reference, tool, verdict; never a value)
       fleet secrets id [--mint]   (this node's age public key; --mint makes one where there is none, and never replaces a file)
       fleet secrets list      (references and the bindings that name them; never a value)";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verb {
    Put,
    Rotate,
    Remove,
    Bind,
    Unbind,
    AdminGrantDown,
    Run,
    List,
    Log,
    Id { mint: bool },
    RenderProxy,
    Usage,
}

impl Verb {
    fn word(self) -> &'static str {
        match self {
            Verb::Put => "put",
            Verb::Rotate => "rotate",
            Verb::Remove => "remove",
            Verb::Bind => "bind",
            Verb::Unbind => "unbind",
            Verb::AdminGrantDown => "admin-grant-down",
            Verb::Run => "run",
            Verb::List => "list",
            Verb::Log => "log",
            Verb::Id { .. } => "id",
            Verb::RenderProxy => "render-proxy",
            Verb::Usage => "usage",
        }
    }
}

/// `Verb.answer`'s routing; every other shape is the usage refusal.
fn verb_of(args: &[&str]) -> Verb {
    match (args.first().copied(), args.len()) {
        // REF alone (the value on stdin), or REF and one file source (`--from-file PATH` and one extractor).
        (Some("put"), 2 | 6) => Verb::Put,
        (Some("rotate"), 2 | 6) => Verb::Rotate,
        (Some("remove"), 2) => Verb::Remove,
        (Some("admin-grant"), 2) if args[1] == "down" => Verb::AdminGrantDown,
        (Some("bind"), _) => Verb::Bind,
        (Some("unbind"), _) => Verb::Unbind,
        (Some("list"), 1) => Verb::List,
        (Some("log"), 1) => Verb::Log,
        (Some("id"), 1) => Verb::Id { mint: false },
        (Some("id"), 2) if args[1] == "--mint" => Verb::Id { mint: true },
        (Some("run"), _) if args.contains(&"--") => Verb::Run,
        (Some("render-proxy"), 8 | 10) => Verb::RenderProxy,
        _ => Verb::Usage,
    }
}

/// verbs.py `refused(text, rc)`: the text's lines as notes.
fn refused(text: &str, rc: i32) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: text.split('\n').map(String::from).collect(), rc }
}

fn said(line: String) -> CliAnswer {
    CliAnswer::out(0, vec![line])
}

/// One `fleet secrets ...` call; `args` are the words after `secrets`.
pub fn cli(args: &[&str], ctx: &Duty14Context) -> CliAnswer {
    let verb = verb_of(args);
    if verb == Verb::Usage {
        return refused(USAGE, 2);
    }
    let Some(caller) = ctx.caller.as_ref().filter(|c| c.is_object()) else {
        return refused(&format!("fleet secrets {}: no attested caller; every secrets word needs one", verb.word()), 1);
    };
    let call = Call { caller, conf: Conf::read(ctx), ctx };
    match verb {
        Verb::Put | Verb::Rotate => match source_of(&args[2..]) {
            Some(source) => value_op(&call, verb, args[1], source),
            None => refused(USAGE, 2),
        },
        Verb::Remove => value_op(&call, verb, args[1], Source::Stdin),
        Verb::Bind | Verb::Unbind => bind(&call, verb, &args[1..]),
        Verb::AdminGrantDown => admin_grant_down(&call),
        Verb::Run => run(&call, &args[1..]),
        Verb::List => list(&call),
        Verb::Log => audit_log(&call),
        Verb::Id { mint } => node_id(&call, mint),
        Verb::RenderProxy => match RenderAsk::of(&args[1..]) {
            Some(ask) => render_proxy(&call, &ask),
            None => refused(USAGE, 2),
        },
        Verb::Usage => refused(USAGE, 2),
    }
}

/// One admitted call: the attested caller, the settings it reads and the context.
struct Call<'a> {
    caller: &'a Value,
    conf: Conf,
    ctx: &'a Duty14Context,
}

impl Call<'_> {
    /// `seatauth.has_capability(ctx, cap)`: the caller's `capabilities` list holds `cap`; anything not a list of
    /// strings holds nothing.
    fn may(&self, cap: &str) -> bool {
        let held: Option<BTreeSet<String>> = self.caller.get("capabilities").and_then(Value::as_array).and_then(|a| {
            a.iter().map(|v| v.as_str().map(String::from)).collect::<Option<BTreeSet<String>>>()
        });
        fleetd_seats::identity::has_capability(held.as_ref(), cap)
    }

    fn field(&self, key: &str) -> &str {
        self.caller.get(key).and_then(Value::as_str).unwrap_or_default()
    }

    /// `_who`: principal, name and (when set) project.
    fn who(&self) -> Map<String, Value> {
        let mut row = Map::new();
        row.insert("principal".into(), json!(self.field("principal_id")));
        row.insert("name".into(), self.caller.get("name").and_then(Value::as_str).map_or(Value::Null, |n| json!(n)));
        if !self.field("project_id").is_empty() {
            row.insert("project_id".into(), json!(self.field("project_id")));
        }
        row
    }

    /// `Verb._record`: one metadata line, keys sorted, `ts` to the millisecond; never a value, and fail-open.
    // writes: fleet's own
    fn record(&self, extra: &[(&str, Value)]) {
        let mut row = self.who();
        for (k, v) in extra {
            row.insert((*k).to_string(), v.clone());
        }
        let now = match self.ctx.now_override {
            Some(ts) => ts as f64,
            None => std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()),
        };
        row.insert("ts".into(), json!((now * 1000.0).round() / 1000.0));
        let line = fleetd_infra::pyjson::dumps_value(&Value::Object(row), None, true) + "\n";
        if let Some(parent) = self.conf.log.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut opts = fs::OpenOptions::new();
        opts.append(true).create(true).mode(0o600);
        // A pipe must neither stall the caller nor receive audit metadata if a reader is present.
        let Ok(mut f) = fleetd_infra::fs::open_no_follow(&self.conf.log, &mut opts, true) else { return };
        if f.metadata().is_ok_and(|meta| meta.is_file()) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

// ------------------------------------------------------------------ names

/// toolsecrets.py `REFERENCE`: `[A-Za-z0-9][A-Za-z0-9._-]{0,127}`.
fn is_reference(text: &str) -> bool {
    let b = text.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// toolsecrets.py `AGE_RECIPIENT`: "age1" then 58 bech32 characters, the classic kind. The post-quantum kind that
/// `age-keygen` 1.4.0 makes when not told otherwise ("age1pq1", 1959 characters) is none: `age` refuses to encrypt one
/// file to both kinds, and an older `age`, as Ubuntu ships, reads only this one.
fn is_recipient(text: &str) -> bool {
    const BECH32: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    text.len() == 62 && text.starts_with("age1") && text[4..].chars().all(|c| BECH32.contains(c))
}

/// `env_name`: REF upper-cased, every character outside [A-Za-z0-9_] as `_`.
fn env_name(reference: &str) -> String {
    reference.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c.to_ascii_uppercase() } else { '_' }).collect()
}

/// toolsecrets.py `ENV_NAME`: `[A-Za-z_][A-Za-z0-9_]{0,127}`.
fn is_env_name(text: &str) -> bool {
    let b = text.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

// ------------------------------------------------------------------ the settings a call reads

/// A value that refuses: toolsecrets.py `Refusal(reason)`, optionally carrying a user-facing detail
/// while keeping `code` as the sanitized machine verdict for audit logs and callers like `notify_cli`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refuse {
    code: &'static str,
    detail: Option<Cow<'static, str>>,
}

impl Refuse {
    const fn new(code: &'static str) -> Self {
        Self { code, detail: None }
    }
    const fn with_detail(code: &'static str, detail: &'static str) -> Self {
        Self { code, detail: Some(Cow::Borrowed(detail)) }
    }
    fn text(self) -> String {
        match self.detail {
            Some(detail) => format!("{} ({detail})", self.code),
            None => self.code.to_owned(),
        }
    }
}

/// `secret_vault_unsafe` and why, in words for a person; there is no form of it without them. No word of a key or of a
/// value belongs in `why`.
fn unsafe_because(why: impl Into<Cow<'static, str>>) -> Refuse {
    Refuse { code: "secret_vault_unsafe", detail: Some(why.into()) }
}
/// [`unsafe_because`] of what is at `path`.
fn unsafe_at(path: &Path, why: impl std::fmt::Display) -> Refuse {
    unsafe_because(format!("{}: {why}", path.display()))
}
const AGE_MISSING: Refuse = Refuse::with_detail(
    "secret_vault_unsafe",
    "age or age-keygen is not installed; install age or set tool_secrets.age_path",
);
const POLICY: Refuse = Refuse::new("secret_policy_invalid");

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.mode() & 0o111 != 0))
}

pub fn resolve_age_exe_on(path_env: Option<&std::ffi::OsStr>, extra_dirs: &[PathBuf]) -> Option<(String, String)> {
    resolve_age_exe_by(path_env, extra_dirs, only_root_may_write)
}

/// [`resolve_age_exe_on`] with the test of a folder given: `of_root` says which folders only root may write in.
pub fn resolve_age_exe_by(
    path_env: Option<&std::ffi::OsStr>,
    extra_dirs: &[PathBuf],
    of_root: impl Fn(&Path) -> bool,
) -> Option<(String, String)> {
    let mut dirs: Vec<PathBuf> = path_env
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|d| !d.as_os_str().is_empty())
        .collect();
    dirs.extend(extra_dirs.iter().cloned());
    dirs.sort_by_key(|dir| !of_root(dir));
    for dir in &dirs {
        let (age, keygen) = (dir.join("age"), dir.join("age-keygen"));
        if is_executable_file(&age) && is_executable_file(&keygen) {
            return Some((age.to_string_lossy().into_owned(), keygen.to_string_lossy().into_owned()));
        }
    }
    let age = dirs.iter().map(|d| d.join("age")).find(|p| is_executable_file(p))?;
    let keygen = dirs.iter().map(|d| d.join("age-keygen")).find(|p| is_executable_file(p))?;
    Some((age.to_string_lossy().into_owned(), keygen.to_string_lossy().into_owned()))
}

/// Whether only root may write in `dir`: root owns it and neither group nor others may write. A folder that does not
/// read is not one.
fn only_root_may_write(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
}

fn resolve_age_exe() -> Option<(String, String)> {
    let mut extra: Vec<PathBuf> = [
        "/usr/bin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    if let Some(prefix) = std::env::var_os("HOMEBREW_PREFIX").filter(|v| !v.is_empty()) {
        extra.push(PathBuf::from(prefix).join("bin"));
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            extra.push(PathBuf::from(home).join(".local/bin"));
        }
    }
    resolve_age_exe_on(std::env::var_os("PATH").as_deref(), &extra)
}

fn io_at<T>(path: &Path, r: std::io::Result<T>) -> Result<T, Refuse> {
    r.map_err(|e| unsafe_at(path, e))
}

fn positive_int(v: &Value) -> Option<usize> {
    v.as_u64().filter(|n| *n > 0).and_then(|n| usize::try_from(n).ok())
}

/// A positive finite number of seconds; None otherwise.
fn positive_seconds(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite() && *f > 0.0)
}

#[derive(Clone)]
struct Conf {
    /// `setting(VAULT) or <root>/tool-secrets`: None when it is set and not a string.
    vault: Option<String>,
    max_bytes: Value,
    backend: Value,
    age_exe: Value,
    recipients: Value,
    identity_path: Value,
    age_timeout: Value,
    log: PathBuf,
    from_file_allow: Value,
}

impl Conf {
    fn read(ctx: &Duty14Context) -> Conf {
        Self::read_at(&ctx.global, &ctx.state_root)
    }

    fn read_at(global: &Path, state_root: &Path) -> Conf {
        // Each name is written whole: the settings-readers check reads a key only where source spells it or builds it
        // inside a getter's call, and a name joined here from a list read as no reader at all.
        const KEYS: [&str; 8] = [
            "tool_secrets.vault",
            "tool_secrets.max_bytes",
            "tool_secrets.backend",
            "tool_secrets.age_path",
            "tool_secrets.age_recipients",
            "tool_secrets.age_identity_path",
            "tool_secrets.age_timeout_s",
            "tool_secrets.from_file_allow",
        ];
        let got = fleet_settings(global, &KEYS);
        let get = |key: &str| {
            KEYS.iter().position(|k| k.strip_prefix("tool_secrets.") == Some(key)).and_then(|i| got[i].clone()).unwrap_or(Value::Null)
        };
        let vault = get("vault");
        let vault = if truthy(&vault) {
            vault.as_str().map(String::from)
        } else {
            Some(state_root.join("tool-secrets").to_string_lossy().into_owned())
        };
        let log = state_root.join("tool-secrets.jsonl");
        let recipients = get("age_recipients");
        let identity_path = get("age_identity_path");
        Conf {
            vault,
            max_bytes: get("max_bytes"),
            backend: get("backend"),
            age_exe: get("age_path"),
            recipients: if truthy(&recipients) { recipients } else { Value::Array(Vec::new()) },
            identity_path: if truthy(&identity_path) { identity_path } else { Value::Null },
            age_timeout: get("age_timeout_s"),
            log,
            from_file_allow: get("from_file_allow"),
        }
    }

}

struct AgeConf {
    exe: String,
    keygen: String,
    timeout: Duration,
    recipients: Vec<String>,
    identity_path: Option<String>,
}

// ------------------------------------------------------------------ the vault (toolsecrets.py Vault)

fn random_hex(n: usize) -> String {
    let mut out = String::new();
    while out.len() < 2 * n {
        out.push_str(&hex_encode(&random_bytes::<8>().unwrap_or_else(|_| {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            (t as u64 ^ u64::from(std::process::id())).to_le_bytes()
        })));
    }
    out.truncate(2 * n);
    out
}

fn sync_dir(root: &Path) -> std::io::Result<()> {
    // fail-open-allow: the open's error propagates to the caller, which refuses the write it was syncing.
    fs::File::open(root)?.sync_all()
}

fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn euid() -> u32 {
    fleetd_infra::peer::effective_uid()
}

/// `os.open(path, O_RDONLY | O_NOFOLLOW)` and the vault's checks: a regular file of this user's, private, at most `cap`
/// bytes. Missing is `secret_missing`; anything else that is not that is `secret_vault_unsafe`. The link check is the
/// lstat before the open and the same inode after it.
fn read_private(path: &Path, cap: usize) -> Result<Vec<u8>, Refuse> {
    let before = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refuse::new("secret_missing")),
        st => io_at(path, st)?,
    };
    if !before.file_type().is_file() {
        return Err(unsafe_at(path, "it is a link or a folder, not a plain file"));
    }
    let mut file = io_at(path, fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true))?;
    let st = io_at(path, file.metadata())?;
    if st.ino() != before.ino() || st.dev() != before.dev() || !st.file_type().is_file() {
        return Err(unsafe_at(path, "it changed while it was opened; try again"));
    }
    if st.uid() != euid() {
        return Err(unsafe_at(path, "it belongs to another user"));
    }
    if st.mode() & 0o077 != 0 {
        return Err(unsafe_at(path, "other users may open it; chmod 600 it"));
    }
    let mut raw = Vec::new();
    io_at(path, (&mut file).take(cap as u64 + 1).read_to_end(&mut raw))?;
    if raw.len() > cap {
        return Err(unsafe_at(path, format!("it is larger than {cap} bytes")));
    }
    Ok(raw)
}

/// The public key of the identity file `raw`, or why Fleet cannot use that file; the words hold nothing of it.
fn identity_public(raw: &[u8]) -> Result<String, &'static str> {
    let text = std::str::from_utf8(raw).unwrap_or_default();
    let public = text.lines().find_map(|l| l.strip_prefix("# public key:")).unwrap_or_default().trim();
    let holds = |key: &str| text.lines().any(|l| l.starts_with(key));
    if is_recipient(public) && holds("AGE-SECRET-KEY-1") {
        return Ok(public.to_string());
    }
    Err(if holds("AGE-SECRET-KEY-PQ-1") {
        "it holds a post-quantum age key (age1pq1...), and Fleet uses the classic kind, which age-keygen -pq=false makes"
    } else if holds("AGE-SECRET-KEY-1") {
        "it holds an age key without its line '# public key: age1...'; age-keygen -y prints that key"
    } else {
        "it holds no age key that Fleet can read"
    })
}

/// Whether `raw` is, line for line, what `age-keygen` 1.4.0 writes when not told otherwise. Fleet up to 0.1.12 put that
/// into its vault at a first join, refused it, and left it there.
fn is_post_quantum_keygen_output(raw: &[u8]) -> bool {
    let lines: Vec<&str> = std::str::from_utf8(raw).unwrap_or_default().lines().collect();
    matches!(lines[..], [created, public, secret] if created.starts_with("# created: ")
        && public.starts_with("# public key: age1pq1")
        && secret.starts_with("AGE-SECRET-KEY-PQ-1"))
}

/// An exclusive flock on the directory `dir` itself.
fn lock_dir(dir: &Path) -> Result<LockGuard, Refuse> {
    LockGuard::dir_until(dir, Instant::now() + VAULT_LOCK_WAIT, Duration::from_millis(10))
        .map_err(|e| unsafe_at(dir, format!("the folder could not be locked ({e})")))
}

/// `_run_age`: `cmd` with `input` on its stdin, stdout kept, bounded at the age timeout (the shared bounded child,
/// group-killed at the deadline); a helper that cannot start or outlives the bound is `secret_vault_unsafe`.
fn run_age(cmd: &mut Command, input: Option<&[u8]>, timeout: Duration) -> Result<(bool, Vec<u8>), Refuse> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let got = fleetd_infra::child::bounded(cmd, input, timeout).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AGE_MISSING
        } else {
            unsafe_because(format!("{name} could not be run: {e}"))
        }
    })?;
    if !got.finished() {
        return Err(unsafe_because(format!("{name} did not end within {} s (tool_secrets.age_timeout_s)", timeout.as_secs_f64())));
    }
    Ok((got.ok(), got.out))
}

/// Refuse the folder `dir` unless it is this user's and closed to everybody else.
fn private_dir(dir: &Path, st: &fs::Metadata) -> Result<(), Refuse> {
    if !st.file_type().is_dir() {
        return Err(unsafe_at(dir, "it is not a folder"));
    }
    if st.uid() != euid() {
        return Err(unsafe_at(dir, "the folder belongs to another user"));
    }
    if st.mode() & 0o077 != 0 {
        return Err(unsafe_at(dir, "other users may open the folder; chmod 700 it"));
    }
    Ok(())
}

/// `age-keygen` into the new file `tmp`, 0600 and synced: a key of the classic kind, asked for by name, and plainly where
/// that `age-keygen` does not know the word (1.2.1). What it made is read before it counts.
// writes: fleet's own
fn keygen(conf: &AgeConf, tmp: &Path) -> Result<(), Refuse> {
    for classic in [&["-pq=false"][..], &[]] {
        let (ok, _) = run_age(Command::new(&conf.keygen).args(classic).arg("-o").arg(tmp), None, conf.timeout)?;
        if ok {
            io_at(tmp, fs::set_permissions(tmp, fs::Permissions::from_mode(0o600)))?;
            if identity_public(&read_private(tmp, IDENTITY_MAX_BYTES)?).is_ok() {
                // fail-open-allow: the open's error refuses the mint.
                return io_at(tmp, fs::File::open(tmp).and_then(|file| file.sync_all()));
            }
        }
        let _ = fs::remove_file(tmp);
    }
    Err(unsafe_because(format!("{} made no age key of the classic kind in {}", conf.keygen, tmp.parent().unwrap_or(tmp).display())))
}

struct Vault<'a> {
    conf: &'a Conf,
}

impl Vault<'_> {
    fn backend(&self) -> Result<&'static str, Refuse> {
        match self.conf.backend.as_str() {
            Some("file") => Ok("file"),
            Some("age") => Ok("age"),
            _ => Err(POLICY),
        }
    }

    fn suffix(&self) -> Result<&'static str, Refuse> {
        Ok(if self.backend()? == "age" { AGE_SUFFIX } else { "" })
    }

    /// `_identity_path`: the override when absolute, else <root>/age-identity.txt; "" when the root is not absolute.
    fn identity_path(&self) -> String {
        if let Some(custom) = self.conf.identity_path.as_str().filter(|c| c.starts_with('/')) {
            return custom.to_string();
        }
        match &self.conf.vault {
            Some(root) if root.starts_with('/') => Path::new(root).join(IDENTITY_NAME).to_string_lossy().into_owned(),
            _ => String::new(),
        }
    }

    fn reserved(&self) -> Option<String> {
        Path::new(&self.identity_path()).file_name().map(|n| n.to_string_lossy().into_owned())
    }

    /// `_name`: a reference's stored file name; the node identity's own name is never a reference.
    fn name(&self, reference: &str) -> Result<String, Refuse> {
        let name = format!("{reference}{}", self.suffix()?);
        if self.reserved().as_deref() == Some(reference) {
            return Err(Refuse::new("secret_scope_denied"));
        }
        Ok(name)
    }

    /// `_other_name`: the same reference under the other backend's name.
    fn other_name(&self, reference: &str) -> Result<String, Refuse> {
        Ok(format!("{reference}{}", if self.backend()? == "age" { "" } else { AGE_SUFFIX }))
    }

    fn age_conf(&self) -> Result<AgeConf, Refuse> {
        let raw = self.conf.age_exe.as_str().map(str::trim).ok_or(POLICY)?;
        let (exe, keygen) = if raw == "age" || raw.is_empty() {
            resolve_age_exe().ok_or(AGE_MISSING)?
        } else if raw.starts_with('/') {
            (raw.to_owned(), format!("{raw}-keygen"))
        } else {
            return Err(POLICY);
        };
        let identity_path = match &self.conf.identity_path {
            Value::Null => None,
            Value::String(p) if p.starts_with('/') => Some(p.clone()),
            _ => return Err(POLICY),
        };
        let timeout = positive_seconds(&self.conf.age_timeout).ok_or(POLICY)?;
        let Value::Array(items) = &self.conf.recipients else {
            return Err(POLICY);
        };
        let mut recipients = Vec::new();
        for r in items {
            match r.as_str() {
                Some(r) if is_recipient(r) => recipients.push(r.to_string()),
                _ => return Err(POLICY),
            }
        }
        let timeout = fleetd_infra::time::safe_duration_secs(timeout.min(86_400.0));
        Ok(AgeConf { keygen, exe, timeout, recipients, identity_path })
    }

    /// `_dir(create)`: the vault root, absolute, a directory of this user's no one else can enter.
    fn dir(&self, create: bool) -> Result<PathBuf, Refuse> {
        let root = match &self.conf.vault {
            Some(root) if root.starts_with('/') => PathBuf::from(root),
            _ => return Err(unsafe_because("tool_secrets.vault names no absolute path")),
        };
        if create {
            io_at(&root, fs::DirBuilder::new().recursive(true).mode(0o700).create(&root))?;
        }
        let st = match fs::symlink_metadata(&root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refuse::new("secret_missing")),
            st => io_at(&root, st)?,
        };
        private_dir(&root, &st)?;
        Ok(root)
    }

    /// `Vault.lock`: an exclusive flock on the vault directory itself, held across a change.
    fn lock(&self) -> Result<LockGuard, Refuse> {
        lock_dir(&self.dir(true)?)
    }

    fn cap(&self) -> Result<usize, Refuse> {
        positive_int(&self.conf.max_bytes).ok_or(POLICY)
    }

    /// `_mint`: a new identity at `path`, made in a dotfile beside it. It never replaces what is there: only an empty file
    /// gives way, and [`Vault::set_aside`]'s one case, which keeps the old file under another name. Judged and placed under
    /// the lock of the folder, so of two first uses at once the second finds the key of the first.
    // writes: fleet's own
    fn mint(&self, conf: &AgeConf, path: &Path) -> Result<(), Refuse> {
        self.dir(true)?;
        let (Some(parent), Some(base)) = (path.parent(), path.file_name().map(|n| n.to_string_lossy())) else {
            return Err(unsafe_at(path, "it is no file name"));
        };
        private_dir(parent, &io_at(parent, fs::symlink_metadata(parent))?)?;
        let _held = lock_dir(parent)?;
        let there = match read_private(path, IDENTITY_MAX_BYTES) {
            Err(why) if why.code == "secret_missing" => None,
            got => Some(got?),
        };
        let aside = there.as_ref().is_some_and(|raw| self.set_aside(conf, raw));
        if !aside && there.as_ref().is_some_and(|raw| !raw.is_empty()) {
            return Ok(());
        }
        let tmp = parent.join(format!(".{base}.tmp-{}", random_hex(8)));
        let placed = keygen(conf, &tmp).and_then(|()| {
            if aside {
                io_at(path, fs::rename(path, parent.join(format!(".{base}.unused-{}", random_hex(4)))))?;
            } else if there.is_some() {
                io_at(path, fs::remove_file(path))?;
            }
            // A link, not a rename: it refuses where a file stands, also one that a person put there this moment.
            io_at(path, fs::hard_link(&tmp, path))
        });
        let _ = fs::remove_file(&tmp);
        placed?;
        io_at(parent, sync_dir(parent))
    }

    /// Whether the identity file `raw` may be moved aside for a new one: Fleet made it itself (it stands in the vault, where
    /// no setting names it, and is [`is_post_quantum_keygen_output`]) and nothing in the vault is encrypted.
    fn set_aside(&self, conf: &AgeConf, raw: &[u8]) -> bool {
        let nothing_encrypted = || {
            let names = self.dir(false).ok().and_then(|root| fs::read_dir(root).ok())?;
            let names = names.collect::<std::io::Result<Vec<_>>>().ok()?;
            Some(!names.iter().any(|e| e.file_name().to_string_lossy().ends_with(AGE_SUFFIX)))
        };
        conf.identity_path.is_none() && is_post_quantum_keygen_output(raw) && nothing_encrypted() == Some(true)
    }

    /// `_identity(conf, mint)`: (this node's age public key, the identity's path), minting it on first use when `mint`;
    /// without `mint` a missing identity refuses and nothing is written. A file that does not read as an identity refuses
    /// either way and stays as it is.
    fn identity(&self, conf: &AgeConf, mint: bool) -> Result<(String, String), Refuse> {
        let path = match &conf.identity_path {
            Some(p) => PathBuf::from(p),
            None => self.dir(mint)?.join(IDENTITY_NAME),
        };
        let read = || {
            let raw = read_private(&path, IDENTITY_MAX_BYTES)?;
            if raw.is_empty() {
                return Err(Refuse::new("secret_missing"));
            }
            identity_public(&raw).map_err(|why| {
                unsafe_at(&path, format!("{why}. The file was left as it is: move it away yourself, or name another in tool_secrets.age_identity_path"))
            })
        };
        let public = match read() {
            Err(why) if mint && (why.code == "secret_missing" || conf.identity_path.is_none()) => {
                self.mint(conf, &path)?;
                read()?
            }
            got => got?,
        };
        Ok((public, path.to_string_lossy().into_owned()))
    }

    /// `node_public(mint)`: `fleet secrets id`'s key, under the age backend only.
    fn node_public(&self, mint: bool) -> Result<(String, String), Refuse> {
        if self.backend()? != "age" {
            return Err(POLICY);
        }
        self.identity(&self.age_conf()?, mint)
    }

    /// `references`: the references stored under this backend, sorted; none when the vault does not read.
    fn references(&self) -> Vec<String> {
        let (Ok(root), Ok(suffix)) = (self.dir(false), self.suffix()) else {
            return Vec::new();
        };
        let reserved = self.reserved();
        let mut refs: Vec<String> = fs::read_dir(&root)
            .map(|it| it.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|name: &String| Some(name) != reserved.as_ref() && name.ends_with(suffix))
            .map(|n| n[..n.len() - suffix.len()].to_string())
            .filter(|r| is_reference(r))
            .collect();
        refs.sort();
        refs
    }

    /// `foreign`: names in the vault in the other backend's stored shape, what a backend switch left unreachable.
    fn foreign(&self) -> Vec<String> {
        let (Ok(root), Ok(backend)) = (self.dir(false), self.backend()) else {
            return Vec::new();
        };
        let reserved = self.reserved();
        let mut out: Vec<String> = fs::read_dir(&root)
            .map(|it| it.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        out.retain(|name| {
            if Some(name) == reserved.as_ref() || name.starts_with('.') {
                return false;
            }
            if backend == "age" {
                !name.ends_with(AGE_SUFFIX) && is_reference(name)
            } else {
                name.strip_suffix(AGE_SUFFIX).is_some_and(is_reference)
            }
        });
        out.sort();
        out
    }

    /// `check_value`: the value's bytes, non-empty, NUL-free and within `tool_secrets.max_bytes`.
    fn check_value(&self, value: &str) -> Result<Vec<u8>, Refuse> {
        let raw = value.as_bytes().to_vec();
        if raw.is_empty() || raw.len() > self.cap()? || raw.contains(&0) {
            return Err(Refuse::new("secret_value_invalid"));
        }
        Ok(raw)
    }

    /// `encode_for`: the bytes a put writes, the value itself or its ciphertext to every recipient and this node.
    fn encode_for(&self, value: &str) -> Result<Vec<u8>, Refuse> {
        let raw = self.check_value(value)?;
        if self.backend()? != "age" {
            return Ok(raw);
        }
        let conf = self.age_conf()?;
        let (public, _path) = self.identity(&conf, true)?;
        let mut recipients = conf.recipients.clone();
        if !recipients.contains(&public) {
            recipients.push(public);
        }
        let mut cmd = Command::new(&conf.exe);
        cmd.arg("-e");
        for one in recipients {
            cmd.arg("-r").arg(one);
        }
        let (ok, out) = run_age(&mut cmd, Some(&raw), conf.timeout)?;
        if !ok || out.is_empty() {
            return Err(unsafe_because(format!("{} could not encrypt to this computer's key and those in {RECIPIENTS_KEY}", conf.exe)));
        }
        if out.len() > self.cap()? + AGE_OVERHEAD {
            return Err(Refuse::new("secret_value_invalid"));
        }
        Ok(out)
    }

    /// `_write_raw`: a 0600 temp beside the target, written and fsynced, renamed over it, the directory synced.
    // writes: fleet's own
    fn write_raw(&self, name: &str, raw: &[u8]) -> Result<(), Refuse> {
        let root = self.dir(true)?;
        let (tmp, mut file) = loop {
            let tmp = root.join(format!(".put-{}", random_hex(4)));
            // fail-open-allow: an exclusive create of a fresh 0600 staging file; every error refuses.
            match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(unsafe_at(&root, format!("no file could be written there ({e})"))),
            }
        };
        let written = file
            .set_permissions(fs::Permissions::from_mode(0o600))
            .and_then(|_| file.write_all(raw))
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&tmp, root.join(name)))
            .and_then(|_| sync_dir(&root));
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        io_at(&root.join(name), written)
    }

    fn exists(&self, reference: &str) -> Result<bool, Refuse> {
        Ok(lexists(&self.dir(true)?.join(self.name(reference)?)))
    }

    fn exists_stale(&self, reference: &str) -> Result<bool, Refuse> {
        Ok(lexists(&self.dir(true)?.join(self.other_name(reference)?)))
    }

    /// `_check_stored`: each file a remove will sweep is this user's private regular file (never decrypted).
    fn check_stored(&self, reference: &str) -> Result<(), Refuse> {
        let (root, cap) = (self.dir(false)?, self.cap()? + AGE_OVERHEAD);
        for name in [self.name(reference)?, self.other_name(reference)?] {
            if lexists(&root.join(&name)) {
                read_private(&root.join(&name), cap)?;
            }
        }
        Ok(())
    }

    /// `settle`'s remove: both backends' files of the reference go, then the directory is synced.
    // writes: fleet's own
    fn sweep(&self, reference: &str) -> Result<(), Refuse> {
        let root = self.dir(false)?;
        for one in [self.name(reference)?, self.other_name(reference)?] {
            if lexists(&root.join(&one)) {
                io_at(&root.join(&one), fs::remove_file(root.join(&one)))?;
            }
        }
        io_at(&root, sync_dir(&root))
    }

    fn read(&self, reference: &str) -> Result<String, Refuse> {
        if !is_reference(reference) {
            return Err(Refuse::new("secret_scope_denied"));
        }
        let cap = self.cap()?;
        let backend = self.backend()?;
        let name = self.name(reference)?;
        let root = self.dir(false)?;
        let read_cap = cap.saturating_add(if backend == "age" { AGE_OVERHEAD } else { 0 });
        let raw = read_private(&root.join(name), read_cap)?;
        let raw = if backend == "age" {
            let conf = self.age_conf()?;
            let (_public, id_path) = self.identity(&conf, false).map_err(|e| match e {
                Refuse { code: "secret_missing", .. } => Refuse::new("secret_key_denied"),
                other => other,
            })?;
            let (ok, out) = run_age(Command::new(&conf.exe).arg("-d").arg("-i").arg(&id_path), Some(&raw), conf.timeout)?;
            if !ok {
                return Err(Refuse::new("secret_key_denied"));
            }
            out
        } else {
            raw
        };
        if raw.len() > cap {
            return Err(unsafe_because(format!("the stored value is larger than {cap} bytes (tool_secrets.max_bytes)")));
        }
        match String::from_utf8(raw) {
            Ok(value) if !value.is_empty() && !value.contains('\0') => Ok(value),
            _ => Err(unsafe_because("the stored value is empty or no plain text")),
        }
    }
}

pub fn read_secret(global: &Path, state_root: &Path, reference: &str) -> Result<String, &'static str> {
    let conf = Conf::read_at(global, state_root);
    Vault { conf: &conf }.read(reference).map_err(|r| r.code)
}

/// A project's key, kept under `reference` in the same vault, or (None) taken away: that of its own Claude account
/// (`fleet projects account`) or of a room it joined (`fleet room join`). The verb that asks has judged whose word it is; the
/// audit log names it as `op` and says who, never the value.
/// -> whether another key stood there, which the new one replaced for good.
pub fn keep_project_key(global: &Path, state_root: &Path, caller: &Value, op: &str, reference: &str, key: Option<&str>) -> Result<bool, String> {
    let ctx = Duty14Context::new(state_root, state_root).with_global(global);
    let call = Call { caller, conf: Conf::read(&ctx), ctx: &ctx };
    let vault = Vault { conf: &call.conf };
    let kept = if is_reference(reference) { Ok(()) } else { Err(Refuse::new("secret_scope_denied")) }
        .and_then(|()| key.map(|key| vault.encode_for(key)).transpose())
        .and_then(|encoded| match encoded {
            Some(raw) => match change(&vault, Verb::Put, reference, Some(&raw)) {
                Err(why) if why.code == "secret_exists" => change(&vault, Verb::Rotate, reference, Some(&raw)).map(|()| "rotated"),
                done => done.map(|()| "stored"),
            },
            None => match change(&vault, Verb::Remove, reference, None) {
                Err(why) if why.code == "secret_missing" => Ok("none"),
                done => done.map(|()| "removed"),
            },
        });
    let verdict = kept.as_ref().map_or_else(|why| why.code, |done| *done);
    if verdict == "none" { return Ok(false); }
    call.record(&[("op", json!(op)), ("reference", json!(reference)), ("verdict", json!(verdict))]);
    kept.map(|done| done == "rotated").map_err(Refuse::text)
}

/// Whether the key under `reference` reads now, or why not; never its value.
pub fn account_key_reads(global: &Path, state_root: &Path, reference: &str) -> Result<(), String> {
    Vault { conf: &Conf::read_at(global, state_root) }.read(reference).map(drop).map_err(Refuse::text)
}

/// Hand out the key of project `project`'s own account, whose reference `allowed` names, or refuse as `allowed` does. Either way
/// one audit row says who asked for which project's key.
pub fn hand_account_key(global: &Path, state_root: &Path, caller: &Value, project: &str, allowed: Result<String, String>) -> Result<String, String> {
    let ctx = Duty14Context::new(state_root, state_root).with_global(global);
    let call = Call { caller, conf: Conf::read(&ctx), ctx: &ctx };
    let read = allowed.map_err(|why| ("refused", why)).and_then(|reference| Vault { conf: &call.conf }.read(&reference).map_err(|why| (why.code, why.text())));
    call.record(&[("op", json!("account-key")), ("project", json!(project)), ("verdict", json!(read.as_ref().map_or_else(|(code, _)| *code, |_| "handed")))]);
    read.map_err(|(_, why)| why)
}

// ------------------------------------------------------------------ the words

/// `Verb._value_op`: put, rotate or remove, each gated on `tool_secrets.put` before any vault I/O. A put or rotate takes
/// its value from stdin, or (`--from-file`) fleetd reads it out of an admitted file itself, so the value never crosses a
/// shell the caller sees; that answer names the value's fingerprint, never the value.
fn value_op(call: &Call, verb: Verb, reference: &str, source: Source) -> CliAnswer {
    let op = verb.word();
    if !call.may(PUT) {
        return refused(
            &format!(
                "fleet secrets {op}: this identity lacks {PUT} (opt-in: no key holds it by default). A holder of {SECRET_GRANT} grants it."
            ),
            1,
        );
    }
    if !is_reference(reference) {
        return refused(&format!("fleet secrets {op}: a reference is a plain name"), 1);
    }
    let vault = Vault { conf: &call.conf };
    let row = |verdict: &str| vec![("op", json!(op)), ("reference", json!(reference)), ("verdict", json!(verdict))];
    let fail = |why: Refuse| {
        call.record(&row(why.code));
        let hint = match why.code {
            "secret_exists" => format!(" (fleet secrets rotate {reference} replaces it)"),
            "secret_missing" => format!(" (fleet secrets put {reference} stores a new one)"),
            _ => String::new(),
        };
        refused(&format!("fleet secrets {op}: {}{hint}", why.text()), 1)
    };
    let from_file = match &source {
        Source::Stdin => None,
        Source::File { path, pick } => match read_source(&call.conf, path, pick) {
            Ok(got) => Some(got),
            Err(why) => {
                call.record(&[("op", json!(op)), ("reference", json!(reference)), ("source", json!(path)), ("verdict", json!("secret_source_refused"))]);
                return refused(&format!("fleet secrets {op}: secret_source_refused ({why}); nothing was stored"), 1);
            }
        },
    };
    let value: Option<&str> = match (&from_file, verb) {
        (_, Verb::Remove) => None,
        (Some(got), _) => Some(got.value.as_str()),
        (None, _) => {
            let stdin = call.ctx.stdin.as_str();
            Some(stdin.strip_suffix('\n').unwrap_or(stdin))
        }
    };
    let size = value.map_or(0, str::len);
    // The stored bytes (age -e and, on first use, age-keygen) are made before the lock is taken.
    let encoded = match value.map(|v| vault.encode_for(v)).transpose() {
        Ok(e) => e,
        Err(why) => return fail(why),
    };
    if let Err(why) = change(&vault, verb, reference, encoded.as_deref()) {
        return fail(why);
    }
    let verdict = match verb {
        Verb::Put => "stored",
        Verb::Rotate => "rotated",
        _ => "removed",
    };
    let mut extra = row(verdict);
    extra.push(("bytes", json!(size)));
    if let (Some(got), Source::File { pick, .. }) = (&from_file, &source) {
        extra.push(("source", json!(got.path)));
        extra.push(("pick", json!(pick.text())));
        extra.push(("fingerprint", json!(got.fingerprint)));
        call.record(&extra);
        return said(format!(
            "{verdict} {reference} ({size} bytes, sha256 {}) from {} {}; the value was never printed",
            got.fingerprint,
            got.path,
            pick.text()
        ));
    }
    call.record(&extra);
    said(match verb {
        Verb::Remove => format!("removed {reference}; a binding that names it now refuses secret_missing"),
        Verb::Put => format!("stored {reference} ({size} bytes); bind it with fleet secrets bind before a tool can use it"),
        _ => format!("rotated {reference} ({size} bytes)"),
    })
}

// ------------------------------------------------------------------ a value read out of a file (`--from-file`)

/// Where a put or rotate takes its value: the caller's stdin, or one value fleetd extracts from a file.
enum Source<'a> {
    Stdin,
    File { path: &'a str, pick: Pick<'a> },
}

/// Which one value of the file: a dotted JSON path (`a.b.c`; a digit word indexes a list) or a `NAME=value` line.
enum Pick<'a> {
    Json(&'a str),
    Env(&'a str),
}

impl Pick<'_> {
    fn text(&self) -> String {
        match self {
            Pick::Json(p) => format!("--json-path {p}"),
            Pick::Env(n) => format!("--env-key {n}"),
        }
    }
}

/// The words after REF: none (stdin), or `--from-file PATH` and exactly one of `--json-path P` / `--env-key NAME`, in
/// either order. Anything else is the usage refusal.
fn source_of<'a>(words: &[&'a str]) -> Option<Source<'a>> {
    if words.is_empty() {
        return Some(Source::Stdin);
    }
    if words.len() != 4 {
        return None;
    }
    let (mut path, mut pick) = (None, None);
    for pair in words.chunks(2) {
        match (pair[0], pair[1]) {
            ("--from-file", p) if path.is_none() && !p.is_empty() => path = Some(p),
            ("--json-path", p) if pick.is_none() && !p.is_empty() => pick = Some(Pick::Json(p)),
            ("--env-key", n) if pick.is_none() && !n.is_empty() => pick = Some(Pick::Env(n)),
            _ => return None,
        }
    }
    Some(Source::File { path: path?, pick: pick? })
}

/// One value read out of a file: the value, the canonical path it came from, and its fingerprint.
struct FromFile {
    value: String,
    path: String,
    fingerprint: String,
}

/// `*`, `?` and `[...]` per path segment: a glob never crosses a `/`, so `~/dev/*cred*` admits a file directly in
/// `~/dev` and nothing below it.
fn path_glob(path: &str, pattern: &str) -> bool {
    let (p, g): (Vec<&str>, Vec<&str>) = (path.split('/').collect(), pattern.split('/').collect());
    p.len() == g.len() && p.iter().zip(&g).all(|(seg, pat)| fleetd_seats::recipe::fnmatch_case(seg, pat))
}

/// Resolve the request, not the allow-list: the patterns name canonical destinations and do not follow aliases.
/// Refusals do not interpolate the resolved path or source contents.
fn read_source(conf: &Conf, path: &str, pick: &Pick) -> Result<FromFile, String> {
    if !Path::new(path).is_absolute() {
        return Err("the source is not an absolute path".into());
    }
    let canon = fs::canonicalize(path).map_err(|_| "the source path does not resolve")?;
    let canon_text = canon.to_str().ok_or("the resolved path is not UTF-8")?;
    let Value::Array(allow) = &conf.from_file_allow else {
        return Err(format!("{FROM_FILE_ALLOW_KEY} is not a list of path globs"));
    };
    let admitted = allow.iter().filter_map(Value::as_str).any(|word| {
        let pattern = fleetd_infra::fs::configwrite::expand_path(word, None);
        pattern.is_absolute() && pattern.to_str().is_some_and(|pattern| path_glob(canon_text, pattern))
    });
    if !admitted {
        return Err(format!("the source is outside {FROM_FILE_ALLOW_KEY}"));
    }
    let raw = read_owned(&canon, FROM_FILE_MAX_BYTES)?;
    let text = String::from_utf8(raw).map_err(|_| "the source is not UTF-8 text")?;
    let value = match pick {
        Pick::Json(dotted) => json_value(&text, dotted),
        Pick::Env(name) => env_value(&text, name),
    }?;
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err("the requested value is empty".into());
    }
    let fingerprint = fleetd_infra::crypto::sha256_hex(value.as_bytes())[..FINGERPRINT_HEX].to_string();
    Ok(FromFile { value, path: canon_text.to_owned(), fingerprint })
}

/// Walk the admitted path without following links, then validate and read the same open file.
fn read_owned(path: &Path, cap: usize) -> Result<Vec<u8>, &'static str> {
    let (parent, name, _) = HeldDirectory::open_parent_of(path).map_err(|_| "the source parent does not open")?;
    let file = parent.open_read(&name).map_err(|_| "the source does not open")?;
    let st = file.metadata().map_err(|_| "the source does not stat")?;
    if !st.is_file() {
        return Err("the source is not a regular file");
    }
    if st.uid() != euid() {
        return Err("the source is not this user's file");
    }
    if st.nlink() != 1 {
        return Err("the source does not have exactly one link");
    }
    const TOO_LARGE: &str = "the source is larger than the 65536-byte cap";
    if st.len() > cap as u64 {
        return Err(TOO_LARGE);
    }
    let mut raw = Vec::new();
    file.take((cap as u64).saturating_add(1)).read_to_end(&mut raw).map_err(|_| "the source does not read")?;
    if raw.len() > cap {
        return Err(TOO_LARGE);
    }
    Ok(raw)
}

/// `--json-path a.b.c`: the text at that path, without exposing document shape or data on failure.
fn json_value(text: &str, dotted: &str) -> Result<String, &'static str> {
    // serde's own error can quote the offending token, so it is never shown.
    let doc: Value = serde_json::from_str(text).map_err(|_| "the source does not parse as JSON")?;
    let mut at = &doc;
    for word in dotted.split('.') {
        at = match at {
            Value::Object(map) => map.get(word),
            Value::Array(items) => word.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        }
        .ok_or("the requested JSON path was not found")?;
    }
    at.as_str().map(str::to_owned).ok_or("the requested JSON value is not text")
}

/// A markdown escape of `_` (`\_`) undone: a credential noted in a .md file is stored with its underscores escaped.
fn md_unescape(s: &str) -> String {
    s.replace("\\_", "_")
}

/// `--env-key NAME`: the value of the `NAME=value` line (`export ` and surrounding backticks allowed, the value's
/// matching quotes dropped, markdown `\_` read as `_` in name and value).
fn env_value(text: &str, name: &str) -> Result<String, &'static str> {
    for line in text.lines() {
        let line = line.trim().trim_matches('`').trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = md_unescape(key.trim());
        if !is_env_name(&key) {
            continue;
        }
        if key == name {
            let value = value.trim();
            let value = [('"', '"'), ('\'', '\'')]
                .iter()
                .find_map(|(a, b)| value.strip_prefix(*a).and_then(|v| v.strip_suffix(*b)))
                .unwrap_or(value);
            let value = md_unescape(value);
            if value.contains('\\') {
                return Err("the requested value holds a backslash this reader does not unescape (only a markdown \\_ is read as _)");
            }
            return Ok(value);
        }
    }
    Err("the requested environment assignment was not found")
}

// ------------------------------------------------------------------ render-proxy

/// The ports a render with no `--port` (and no port in the folder's own config.yaml) chooses from.
const RENDER_PORT_FIRST: i64 = 8500;
const RENDER_PORT_SPAN: i64 = 200;
/// How long a render waits for another render's hold on the seats folder (its port choice and its write).
const RENDER_LOCK_WAIT: Duration = Duration::from_secs(30);

/// One `render-proxy` ask: the seat folder, provider, model, the vault reference and an optional port.
struct RenderAsk<'a> {
    dir: &'a str,
    provider: &'a str,
    model: &'a str,
    reference: &'a str,
    port: Option<&'a str>,
}

impl<'a> RenderAsk<'a> {
    /// `DIR --provider P --model M --upstream-key-ref REF [--port N]`, the flags in any order, each once.
    fn of(words: &[&'a str]) -> Option<RenderAsk<'a>> {
        let (dir, flags) = words.split_first()?;
        if flags.len() % 2 != 0 {
            return None;
        }
        let (mut provider, mut model, mut reference, mut port) = (None, None, None, None);
        for pair in flags.chunks(2) {
            let slot = match pair[0] {
                "--provider" => &mut provider,
                "--model" => &mut model,
                "--upstream-key-ref" => &mut reference,
                "--port" => &mut port,
                _ => return None,
            };
            if slot.is_some() || pair[1].is_empty() {
                return None;
            }
            *slot = Some(pair[1]);
        }
        Some(RenderAsk { dir, provider: provider?, model: model?, reference: reference?, port })
    }
}

/// A model id the render may name: `[A-Za-z0-9]` then `[A-Za-z0-9._:/@+-]`, at most 128.
fn is_model(text: &str) -> bool {
    let b = text.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-'))
}

/// Read only the port result from a held config. An absent config is not a reservation; an unreadable one is unknown.
fn config_port(dir: &HeldDirectory) -> Result<Option<i64>, &'static str> {
    use std::ffi::OsStr;
    use std::io::ErrorKind;
    // Same cap as duty 2's proxy config read on the launcher door.
    const CONFIG_MAX_BYTES: u64 = 1024 * 1024;
    let file = match dir.open_read(OsStr::new("config.yaml")) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("config.yaml could not be opened"),
    };
    if !file.metadata().is_ok_and(|st| st.is_file()) {
        return Err("config.yaml is not a regular file");
    }
    let mut raw = Vec::new();
    file.take(CONFIG_MAX_BYTES + 1).read_to_end(&mut raw).map_err(|_| "config.yaml could not be read")?;
    if raw.len() as u64 > CONFIG_MAX_BYTES {
        return Err("config.yaml exceeds the read limit");
    }
    let text = std::str::from_utf8(&raw).map_err(|_| "config.yaml is not UTF-8")?;
    let mut ports = text.lines().filter_map(|line| line.strip_prefix("port:"));
    let Some(port) = ports.next() else { return Ok(None) };
    if ports.next().is_some() {
        return Err("config.yaml has more than one port");
    }
    port.trim().trim_matches('"').parse().map(Some).map_err(|_| "config.yaml has an invalid port")
}

fn sibling_ports(seats: &HeldDirectory, own_name: &std::ffi::OsStr) -> Result<BTreeSet<i64>, &'static str> {
    let mut taken = BTreeSet::new();
    for entry in seats.read_dir().map_err(|_| "the seats folder could not be listed")? {
        let entry = entry.map_err(|_| "a seats folder entry could not be listed")?;
        let name = entry.file_name();
        if name == own_name || !name.to_str().is_some_and(fleetd_seats::record::valid_name) {
            continue;
        }
        let kind = entry.file_type().map_err(|_| "a sibling seat entry could not be inspected")?;
        if kind.is_symlink() {
            return Err("a sibling seat entry is a link; its port is unknown");
        }
        if kind.is_dir() {
            let dir = seats.open_dir_child(&name).map_err(|_| "a sibling seat folder could not be opened")?;
            if let Some(port) = config_port(&dir)? {
                taken.insert(port);
            }
        }
    }
    Ok(taken)
}

/// Something already listens on 127.0.0.1:`port`.
fn port_answers(port: i64) -> bool {
    let Ok(port) = u16::try_from(port) else { return false };
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(200)).is_ok()
}

/// `fleet secrets render-proxy`: renders one seat folder's proxy `config.yaml` with a stored reference as the provider's outbound key, and nothing else.
fn render_proxy(call: &Call, ask: &RenderAsk) -> CliAnswer {
    const OP: &str = "fleet secrets render-proxy";
    if !call.may(USE) {
        return refused(&format!("{OP}: this identity lacks {USE}, which reading a reference into a proxy config needs (a holder of {SECRET_GRANT} grants it); nothing written"), 1);
    }
    let row = |verdict: &str| {
        vec![("op", json!("render-proxy")), ("reference", json!(ask.reference)), ("dir", json!(ask.dir)), ("verdict", json!(verdict))]
    };
    let refuse = |why: String| {
        call.record(&row("refused"));
        refused(&format!("{OP}: {why}; nothing written"), 1)
    };
    if !is_reference(ask.reference) || !is_reference(ask.provider) || !is_model(ask.model) {
        return refuse("a reference and a provider are plain names and a model a model id".into());
    }
    let seats = call.ctx.global.join("seats");
    let dir = Path::new(ask.dir);
    let Some(seat) = dir.file_name().and_then(|n| n.to_str())
        .filter(|seat| dir.parent() == Some(seats.as_path()) && fleetd_seats::record::valid_name(seat))
    else {
        return refuse(format!("the folder must be {}/<seat>", seats.display()));
    };
    match fleetd_seats::duty::may_act_on_seat(&call.ctx.global, Some(call.caller), seat) {
        Ok(true) => {}
        Ok(false) => {
            let name = call.field("name");
            let actor = if name.is_empty() { "caller" } else { name };
            return refused(&format!("{OP}: {actor} may not act on {seat}: it holds no effective seats.manage; nothing written"), 1);
        }
        Err(err) => {
            let why = err.detail.unwrap_or_else(|| err.reason.to_owned());
            return refused(&format!("{OP}: {why}; nothing written"), 1);
        }
    }
    let name = std::ffi::OsStr::new(seat);
    let seats_dir = match HeldDirectory::open(&seats) {
        Ok(dir) => dir,
        Err(_) => return refuse("the seats folder could not be held without following a link".into()),
    };
    let _held = match LockGuard::dir_until(&seats, Instant::now() + RENDER_LOCK_WAIT, Duration::from_millis(20)) {
        Ok(held) if held.matches_directory(&seats_dir).unwrap_or(false) => held,
        _ => return refuse("the seats folder could not be fenced for rendering".into()),
    };
    let held_target = match seats_dir.open_dir_child(name) {
        Ok(target) if target.metadata().is_ok_and(|st| st.uid() == euid() && st.mode() & 0o077 == 0) => target,
        _ => return refuse(format!("{} is not a private directory of this user's, named without a link", dir.display())),
    };
    if !held_target.stat_child(std::ffi::OsStr::new("token")).is_ok_and(|st| st.kind() == "regular file") {
        return refuse(format!("{} holds no bearer token file", dir.display()));
    }
    let own = match config_port(&held_target) {
        Ok(port) => port,
        Err(why) => return refuse(format!("the target {why}")),
    };
    let taken = match sibling_ports(&seats_dir, name) {
        Ok(taken) => taken,
        Err(why) => return refuse(format!("sibling port inventory is unknown: {why}")),
    };
    let requested = match ask.port.map(str::parse::<i64>).transpose() {
        Ok(port) => port.or(own),
        Err(_) => return refuse("--port is not a number".into()),
    };
    let port = match requested {
        Some(p) if !(1024..=65535).contains(&p) => return refuse(format!("port {p} is not a port a proxy may hold")),
        Some(p) if taken.contains(&p) => return refuse(format!("port {p} is another seat folder's proxy port")),
        Some(p) if Some(p) != own && port_answers(p) => return refuse(format!("something already listens on 127.0.0.1:{p}")),
        Some(p) => p,
        None => {
            let last = RENDER_PORT_FIRST.saturating_add(RENDER_PORT_SPAN - 1).min(65535);
            match (RENDER_PORT_FIRST.max(1024)..=last).find(|p| !taken.contains(p) && !port_answers(*p)) {
                Some(p) => p,
                None => return refuse(format!("no free port in {RENDER_PORT_FIRST} .. +{RENDER_PORT_SPAN}")),
            }
        }
    };
    let key = match (Vault { conf: &call.conf }).read(ask.reference) {
        Ok(key) => key,
        Err(why) => return refuse(format!("{} reading {}", why.text(), ask.reference)),
    };
    let spec = fleetd_store::proxyconfig::ProxySpec { dir, provider: ask.provider, model: ask.model, port, key: &key };
    let detail = format!(
        "{}/config.yaml: port {port}, provider {}, model {}, outbound key from {} (sha256 {})",
        dir.display(),
        ask.provider,
        ask.model,
        ask.reference,
        &fleetd_infra::crypto::sha256_hex(key.as_bytes())[..FINGERPRINT_HEX]
    );
    match fleetd_store::proxyconfig::render_proxy_held(&spec, &call.ctx.global, &held_target) {
        Err(why) => refuse(why),
        Ok(fleetd_store::proxyconfig::Published::Unchanged) => {
            call.record(&row("unchanged"));
            CliAnswer { lines: vec!["unchanged, nothing written".into()], notes: vec![detail], rc: 0 }
        }
        Ok(fleetd_store::proxyconfig::Published::Written(synced)) => {
            call.record(&row("written"));
            let mut notes = vec![detail];
            if let Err(kind) = synced {
                notes.push(format!("the folder's sync after the write failed ({kind}): config.yaml is in place; a crash before the next sync could undo it"));
            }
            CliAnswer { lines: vec!["written".into()], notes, rc: 0 }
        }
    }
}

/// The change itself, under the vault lock: existence judged, then the file written or both backends' files swept.
fn change(vault: &Vault, verb: Verb, reference: &str, encoded: Option<&[u8]>) -> Result<(), Refuse> {
    let _held = vault.lock()?;
    let exists = vault.exists(reference)?;
    if verb == Verb::Put && exists {
        return Err(Refuse::new("secret_exists"));
    }
    // A remove also answers a reference only the other backend's format holds: it sweeps both.
    if verb != Verb::Put && !exists && !(verb == Verb::Remove && vault.exists_stale(reference)?) {
        return Err(Refuse::new("secret_missing"));
    }
    match encoded {
        Some(raw) => vault.write_raw(&vault.name(reference)?, raw),
        None => {
            vault.check_stored(reference)?;
            vault.sweep(reference)
        }
    }
}

fn bind(call: &Call, verb: Verb, words: &[&str]) -> CliAnswer {
    let op = verb.word();
    let mut words: Vec<&str> = words.to_vec();
    let mut output: Option<&str> = None;
    if verb == Verb::Bind && words.len() == 5 && words[3] == "--output" {
        output = Some(words[4]);
        words.truncate(3);
    }
    if words.len() != 3 || output.is_some_and(|o| !OUTPUT_MODES.contains(&o)) {
        return refused(USAGE, 2);
    }
    let (reference, tool) = (words[0], words[1]);
    if !is_reference(reference) || !tool.starts_with('/') {
        return refused(&format!("fleet secrets {op}: a reference is a plain name and a tool its absolute path"), 1);
    }
    if !call.may(SECRET_GRANT) {
        return refused(
            &format!("fleet secrets {op}: AUTH_DENIED (needs {SECRET_GRANT}): this identity lacks {SECRET_GRANT}"),
            1,
        );
    }
    call.record(&[("op", json!(op)), ("reference", json!(reference)), ("tool", json!(tool)), ("verdict", json!(BIND_UNSERVED))]);
    refused(&format!("fleet secrets {op}: {BIND_UNSERVED} ({BIND_UNSERVED_WHY})"), 1)
}

fn admin_grant_down(call: &Call) -> CliAnswer {
    // fail-open-allow: an unreadable admin key refuses below, the same outcome as a served refusal.
    let admin_key = fs::read_to_string(call.ctx.state_root.join(ADMIN_KEY_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|d| d.get("public_key_hex").and_then(Value::as_str).map(String::from));
    if admin_key.is_none() {
        return refused("fleet secrets admin-grant down: this resident names no admin key", 1);
    }
    refused(&format!("fleet secrets admin-grant down: {BIND_UNSERVED} (the identity store's revoke is not supported here; nothing was revoked)"), 1)
}

/// `_sealed`: an absolute tool is a root-owned regular file, and every directory to it root-owned and writable by
/// neither group nor other, through its own spelling and every symlink target.
pub fn sealed(path: &str) -> bool {
    if !path.starts_with('/') || !fs::metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let mut pending = vec![path.to_string()];
    let mut seen = BTreeSet::new();
    while let Some(node) = pending.pop() {
        if !seen.insert(node.clone()) {
            continue;
        }
        let Ok(st) = fs::symlink_metadata(&node) else {
            return false;
        };
        if st.uid() != 0 {
            return false;
        }
        if st.file_type().is_symlink() {
            let Ok(target) = fs::read_link(&node) else {
                return false;
            };
            let target = target.to_string_lossy().into_owned();
            pending.push(if target.starts_with('/') {
                target
            } else {
                let parent = dirname(&node);
                if parent.is_empty() || parent.ends_with('/') {
                    format!("{parent}{target}")
                } else {
                    format!("{parent}/{target}")
                }
            });
        } else if st.mode() & 0o022 != 0 {
            return false;
        }
        if node != "/" {
            pending.push(dirname(&node));
        }
    }
    true
}

/// `os.path.dirname`.
fn dirname(p: &str) -> String {
    let head = &p[..p.rfind('/').map_or(0, |i| i + 1)];
    if head.chars().any(|c| c != '/') {
        head.trim_end_matches('/').to_string()
    } else {
        head.to_string()
    }
}

fn run(call: &Call, args: &[&str]) -> CliAnswer {
    let Some(dash) = args.iter().position(|w| *w == "--") else {
        return refused(USAGE, 2);
    };
    let (head, tool_argv) = (&args[..dash], &args[dash + 1..]);
    let mut name = None;
    if head.len() == 3 && head[1] == "--env" {
        name = Some(head[2].to_string());
    } else if head.len() != 1 || tool_argv.is_empty() {
        return refused(USAGE, 2);
    }
    let reference = head[0];
    let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| env_name(reference));
    if tool_argv.is_empty() || !is_env_name(&name) {
        return refused(USAGE, 2);
    }
    let tool = tool_argv[0];
    if !call.may(USE) {
        return refused(&format!("fleet secrets run: secret_authority_denied ({reference} for {tool})"), 1);
    }
    let row = |verdict: &str| {
        vec![("op", json!("run")), ("reference", json!(reference)), ("tool", json!(tool)), ("verdict", json!(verdict))]
    };
    let unsafe_tool = || {
        call.record(&row("secret_tool_unsafe"));
        refused(
            &format!("fleet secrets run: secret_tool_unsafe ({tool} is not an absolute path to a root-owned program no one else can write)"),
            1,
        )
    };
    if !tool.starts_with('/') || !sealed(tool) || fs::canonicalize(tool).is_err() {
        return unsafe_tool();
    }
    if !call.ctx.cwd.as_ref().is_some_and(|c| c.is_absolute() && c.is_dir()) {
        return refused("fleet secrets run: secret_cwd_invalid (run it from a directory fleetd can see)", 1);
    }
    for key in ["team_id", "project_id", "repo_id", "principal_id"] {
        if call.field(key).is_empty() {
            call.record(&row("secret_scope_denied"));
            return refused(&format!("fleet secrets run: secret_scope_denied ({reference} for {tool})"), 1);
        }
    }
    call.record(&row(BIND_UNSERVED));
    refused(&format!("fleet secrets run: {BIND_UNSERVED} ({reference} for {tool}); {BIND_UNSERVED_WHY}"), 1)
}

/// `fleet secrets list`: each stored reference, never a value; no binding is served (module doc), so each is unbound;
/// files the other backend's format left are named.
fn list(call: &Call) -> CliAnswer {
    let vault = Vault { conf: &call.conf };
    let mut lines: Vec<String> =
        vault.references().into_iter().map(|r| format!("{r}  no binding: nothing can use it")).collect();
    let foreign = vault.foreign();
    if !foreign.is_empty() {
        lines.push(format!(
            "warning: {} file(s) in the vault are the other backend's format, unreachable since the {BACKEND_KEY} switch (`fleet secrets remove REF` sweeps each): {}",
            foreign.len(),
            foreign.join(", ")
        ));
    }
    if lines.is_empty() {
        lines.push("no secrets stored (fleet secrets put REF)".to_string());
    }
    CliAnswer::out(0, lines)
}

/// `fleet secrets log` (`Verb._audit_log`): the newest `LOG_LINES` (200) rows for the caller's project (all rows
/// for a caller with none), read from at most the file's last 4 MiB.
fn audit_log(call: &Call) -> CliAnswer {
    let count = LOG_LINES;
    let project = call.field("project_id");
    let read = || -> std::io::Result<Vec<String>> {
        let (raw, skip) = fleetd_infra::fs::read_no_follow(&call.conf.log, LOG_TAIL_BYTES, true)?;
        let text = String::from_utf8_lossy(&raw).replace("\r\n", "\n").replace('\r', "\n");
        let mut text = text.as_str();
        if skip {
            text = text.find('\n').map_or("", |i| &text[i + 1..]);
        }
        let mut lines: Vec<String> = text.split_inclusive('\n').map(|l| l.trim_end_matches('\n').to_string()).collect();
        if !project.is_empty() {
            lines.retain(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .is_some_and(|doc| doc.get("project_id").and_then(Value::as_str) == Some(project))
            });
        }
        let from = lines.len().saturating_sub(count);
        Ok(lines.split_off(from))
    };
    // An absent log is genuinely empty; any other failure to read it is said, never answered as "no rows".
    let rows = match read() {
        Ok(rows) => rows,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return refused(&format!("fleet secrets log: the audit log could not be read ({})", e.kind()), 1),
    };
    CliAnswer::out(0, if rows.is_empty() { vec!["no audit rows yet".to_string()] } else { rows })
}

/// `fleet secrets id [--mint]` (`Verb._node_id`): this node's age public key, read-only unless `--mint`.
fn node_id(call: &Call, mint: bool) -> CliAnswer {
    let vault = Vault { conf: &call.conf };
    match vault.backend() {
        Err(why) => return refused(&format!("fleet secrets id: {}", why.text()), 1),
        Ok("age") => {}
        Ok(_) => return refused(&format!("fleet secrets id: {BACKEND_KEY} is 'file': this node has no age identity"), 1),
    }
    match vault.node_public(mint) {
        Ok((public, path)) => CliAnswer {
            lines: vec![public.clone()],
            notes: vec![format!(
                "this node's age identity is {path}; a peer names {public} in its {RECIPIENTS_KEY} so this node reads its references"
            )],
            rc: 0,
        },
        Err(why) => refused(&format!("fleet secrets id: {}", why.text()), 1),
    }
}
