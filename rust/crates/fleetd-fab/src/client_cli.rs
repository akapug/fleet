//! Native Gen5 `fabd admin` and `fabd client-init` subcommands (porting Gen3 `fabd/client.py`
//! `cmd_admin`, `cmd_client_init`, and `fabd/seatkey.py`).

use crate::wire::{read_frame, write_frame, HelloRequest};
use crate::{base64_encode, DEFAULT_MAX_FRAME_BYTES, DEFAULT_PROTO_VERSION};
use fleetd_infra::crypto::{
    dregg_seed_key, ed25519_public_key, hex_decode_lower, hex_encode, SDK_KEY_PATH,
};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const SSH_ED25519_KIND: &[u8] = b"ssh-ed25519";
const OPENSSH_KEY_MAGIC: &[u8] = b"openssh-key-v1\0";
const OPENSSH_PEM_LABEL: &str = "OPENSSH PRIVATE KEY";
const DEFAULT_KEY_COMMENT: &[u8] = b"fleet-seat";
const ADMIN_CLIENT_NAME: &str = "fabd/gen5-admin";
const ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(120);

fn ssh_string(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// Encode an unencrypted `openssh-key-v1` Ed25519 private key matching Gen3 `fabd/seatkey.py`.
pub fn openssh_private(seed: &[u8; 32], public: &[u8; 32], comment: &[u8]) -> String {
    let mut public_blob = Vec::new();
    public_blob.extend_from_slice(&ssh_string(SSH_ED25519_KIND));
    public_blob.extend_from_slice(&ssh_string(public));

    let check = u32::from_be_bytes([public[0], public[1], public[2], public[3]]).to_be_bytes();
    let mut keypair = Vec::with_capacity(64);
    keypair.extend_from_slice(seed);
    keypair.extend_from_slice(public);

    let mut section = Vec::new();
    section.extend_from_slice(&check);
    section.extend_from_slice(&check);
    section.extend_from_slice(&ssh_string(SSH_ED25519_KIND));
    section.extend_from_slice(&ssh_string(public));
    section.extend_from_slice(&ssh_string(&keypair));
    section.extend_from_slice(&ssh_string(comment));
    let rem = section.len() % 8;
    if rem != 0 {
        for pad in 1..=(8 - rem) {
            section.push(pad as u8);
        }
    }

    let mut body = Vec::new();
    body.extend_from_slice(OPENSSH_KEY_MAGIC);
    body.extend_from_slice(&ssh_string(b"none"));
    body.extend_from_slice(&ssh_string(b"none"));
    body.extend_from_slice(&ssh_string(b""));
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&ssh_string(&public_blob));
    body.extend_from_slice(&ssh_string(&section));

    let encoded = base64_encode(&body);
    let mut out = format!("-----BEGIN {OPENSSH_PEM_LABEL}-----\n");
    for chunk in encoded.as_bytes().chunks(70) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {OPENSSH_PEM_LABEL}-----\n"));
    out
}

/// Format an Ed25519 public key in OpenSSH `ssh-ed25519 <base64>` form (`fabd/seatkey.py`).
pub fn public_line(public: &[u8; 32]) -> String {
    let mut blob = Vec::new();
    blob.extend_from_slice(&ssh_string(SSH_ED25519_KIND));
    blob.extend_from_slice(&ssh_string(public));
    format!("ssh-ed25519 {}", base64_encode(&blob))
}

/// Write `identity` (`0600`) and `identity.pub` from a fleet `<seat>.json` key file.
pub fn write_from_seat(seat_file: &Path, identity: &Path) -> Result<String, String> {
    let raw = fleetd_infra::fs::read_regular(seat_file)
        .map_err(|e| format!("fab: read {}: {e}", seat_file.display()))?;
    let doc: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("fab: parse {}: {e}", seat_file.display()))?;
    let seed_hex = doc
        .get("seed_hex")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("fab: {}: missing seed_hex", seat_file.display()))?;
    let recorded_pub = doc
        .get("public_key_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let master_vec = hex_decode_lower(&seed_hex.to_ascii_lowercase())
        .ok_or_else(|| format!("fab: {}: invalid seed_hex", seat_file.display()))?;
    let master: [u8; 64] = master_vec
        .try_into()
        .map_err(|_| format!("fab: {}: seed_hex must be 64 bytes", seat_file.display()))?;
    let seed = dregg_seed_key(&master, SDK_KEY_PATH);
    let public = ed25519_public_key(&seed);
    if hex_encode(&public) != recorded_pub {
        return Err(format!(
            "fab: {}: the seed does not derive the recorded public key",
            seat_file.display()
        ));
    }
    let priv_pem = openssh_private(&seed, &public, DEFAULT_KEY_COMMENT);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600);
    let mut fh = fleetd_infra::fs::open_no_follow(identity, &mut opts, false)
        .map_err(|e| format!("fab: write {}: {e}", identity.display()))?;
    fh.write_all(priv_pem.as_bytes())
        .map_err(|e| format!("fab: write {}: {e}", identity.display()))?;
    let pub_text = public_line(&public);
    let pub_path = PathBuf::from(format!("{}.pub", identity.display()));
    fleetd_infra::fs::replace_atomic(
        &pub_path,
        format!("{pub_text}\n").as_bytes(),
        fleetd_infra::fs::ReplaceOptions { mode: 0o644 },
    )
    .map_err(|e| format!("fab: write {}: {e}", pub_path.display()))?;
    Ok(pub_text)
}

fn take_opt(args: &[String], name: &str) -> Result<(Option<String>, Vec<String>), String> {
    let (mut out, mut val, mut i) = (Vec::with_capacity(args.len()), None, 0);
    while i < args.len() {
        if args[i] == name {
            if i + 1 >= args.len() { return Err(format!("fab: {name} needs a value")); }
            val = Some(args[i + 1].clone()); i += 2; continue;
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{name}=")) { val = Some(rest.to_owned()); i += 1; continue; }
        out.push(args[i].clone()); i += 1;
    }
    Ok((val, out))
}

/// Take a bare `--fabd-place` flag (gen3 `client.py` `_flag`): present is true, absent is false, and any value-looking
/// spelling is left in the words so the caller refuses it as an unknown argument.
fn take_place_flag(args: &[String]) -> (bool, Vec<String>) {
    let mut places = false;
    let rest = args.iter().filter(|a| {
        if a.as_str() == "--fabd-place" { places = true; false } else { true }
    }).cloned().collect();
    (places, rest)
}

/// `client-init ROOT --fabd-place` on a root already bound to a gateway: rewrite only the address fields, in place and
/// atomically; the key, the pinned host key and every other field stay (gen3 `_rewrite_door`). Drops any `host`, `hosts`
/// and `port` the old address carried and writes the mark; keeps the file's own mode.
fn rewrite_door_place(root: &Path) -> Result<String, String> {
    let path = root.join("fabd-client.json");
    if !path.exists() {
        return Err(format!(
            "fab: client-init --fabd-place: {} binds no gateway yet (init it with --socket first)",
            path.display()
        ));
    }
    let raw = fleetd_infra::fs::read_regular(&path)
        .map_err(|e| format!("fab: client-init --fabd-place: {}: {e}", path.display()))?;
    let mut conf: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("fab: client-init --fabd-place: {}: {e}", path.display()))?;
    let Some(conf_obj) = conf.as_object_mut() else {
        return Err(format!("fab: client-init --fabd-place: {}: not a JSON object", path.display()));
    };
    let Some(door) = conf_obj.get_mut("gateway").and_then(Value::as_object_mut) else {
        return Err(format!(
            "fab: client-init --fabd-place: {} binds no gateway (a local socket has no addresses)",
            path.display()
        ));
    };
    for name in ["host", "hosts", "port"] {
        door.remove(name);
    }
    door.insert("fabd_place".into(), json!(true));
    let mode = fs::metadata(&path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
    write_door_atomic(&path, &conf, mode)?;
    Ok("gateway at fabd's place (fabd_node.front_host else fabd_node.host, on fabd_node.gateway_port, read at each bind)".to_owned())
}

/// Write a `fabd-client.json` in place and atomically at `mode` (gen3 `os.replace` after writing a pid scratch; the fleet's
/// atomic writer publishes and syncs the parent). The prior file is replaced, never followed.
fn write_door_atomic(path: &Path, conf: &Value, mode: u32) -> Result<(), String> {
    let encoded = serde_json::to_vec_pretty(conf).map_err(|e| format!("fab: encode fabd-client.json: {e}"))?;
    fleetd_infra::fs::replace_atomic(path, &encoded, fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|e| format!("fab: write {}: {e}", path.display()))
}

fn resolve_admin_binding(client_root: Option<&str>) -> Result<(PathBuf, Option<String>), String> {
    let env_sock = std::env::var("FABD_SOCKET").ok().filter(|s| !s.is_empty());
    let env_tok_file = std::env::var("FABD_TOKEN_FILE")
        .ok()
        .filter(|s| !s.is_empty());
    let env_root = client_root
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("FABD_CLIENT_ROOT")
                .ok()
                .filter(|s| !s.is_empty())
        });

    let mut socket = env_sock.map(PathBuf::from);
    let mut token_file = env_tok_file.map(PathBuf::from);

    if socket.is_none() {
        if let Some(root) = env_root {
            let conf_path = PathBuf::from(&root).join("fabd-client.json");
            let raw = fleetd_infra::fs::read_regular(&conf_path)
                .map_err(|e| format!("fab: read {}: {e}", conf_path.display()))?;
            let doc: Value = serde_json::from_slice(&raw)
                .map_err(|e| format!("fab: parse {}: {e}", conf_path.display()))?;
            if let Some(s) = doc.get("socket").and_then(Value::as_str) {
                socket = Some(PathBuf::from(s));
            }
            if token_file.is_none() {
                if let Some(t) = doc.get("token_file").and_then(Value::as_str) {
                    let p = PathBuf::from(t);
                    token_file = Some(if p.is_absolute() {
                        p
                    } else {
                        PathBuf::from(&root).join(p)
                    });
                }
            }
        }
    }

    let socket = socket
        .ok_or_else(|| "fab: no FABD_SOCKET or FABD_CLIENT_ROOT bound for admin call".to_owned())?;
    let token = match token_file {
        Some(path) => {
            let bytes = fleetd_infra::fs::read_regular(&path)
                .map_err(|e| format!("fab: read token {}: {e}", path.display()))?;
            let raw = String::from_utf8(bytes)
                .map_err(|e| format!("fab: read token {}: {e}", path.display()))?;
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };
    Ok((socket, token))
}

/// `fabd admin [--client-root DIR] OP ['{json}']` — one operator RPC over Unix socket.
pub fn cmd_admin(args: &[String]) -> i32 {
    let (client_root, rest) = match take_opt(args, "--client-root") {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    if rest.is_empty() {
        eprintln!("usage: fabd admin [--client-root DIR] OP ['{{json}}']");
        return 2;
    }
    let op = &rest[0];
    let body: Map<String, Value> = if rest.len() > 1 {
        match serde_json::from_str::<Value>(&rest[1]) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                eprintln!("fab: admin body must be a JSON object");
                return 1;
            }
            Err(e) => {
                eprintln!("fab: admin body is not valid JSON: {e}");
                return 1;
            }
        }
    } else {
        Map::new()
    };

    let (socket, token) = match resolve_admin_binding(client_root.as_deref()) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    match admin_rpc(&socket, token, op, body) {
        Ok(reply) => {
            println!("{reply}");
            0
        }
        Err(refused) => {
            eprintln!("{}", refused.said);
            refused.exit
        }
    }
}

/// Why one domain-admin RPC did not answer ok: `exit` is `fabd admin`'s exit (94 the socket did not carry it, 2 fabd
/// refused it), `code` fabd's error code when it refused (`CONFLICT`, `DRAINING`, ...), `said` the line `fabd admin` prints.
#[derive(Debug)]
pub struct AdminRefusal {
    pub exit: i32,
    pub code: Option<String>,
    pub said: String,
}

/// One domain-admin RPC over fabd's Unix socket: `hello` with the token, then `op` (`admin.` added when it lacks it)
/// carrying `body`. `fabd admin` and the fabd-node pass's drain (fabd_node.rs, admin.dispatch) both call it.
pub fn admin_rpc(socket: &Path, token: Option<String>, op: &str, mut body: Map<String, Value>) -> Result<Value, AdminRefusal> {
    let lost = |said: String| AdminRefusal { exit: 94, code: None, said };
    let refused = |doc: &Value| {
        let code = doc.get("error").and_then(Value::as_str).unwrap_or("ERROR");
        let detail = doc.get("detail").and_then(Value::as_str).unwrap_or("");
        AdminRefusal { exit: 2, code: Some(code.to_owned()), said: format!("fab: REFUSED {code}: {detail}") }
    };
    let mut stream = fleetd_infra::accept::connect(socket).map_err(|e| lost(format!("fab: connect {}: {e}", socket.display())))?;
    let _ = stream.set_read_timeout(Some(ADMIN_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ADMIN_IO_TIMEOUT));

    let hello = HelloRequest {
        op: "hello".to_owned(),
        proto: DEFAULT_PROTO_VERSION,
        client: ADMIN_CLIENT_NAME.to_owned(),
        token,
        features: Vec::new(),
        requires: Vec::new(),
        extra: Default::default(),
    };
    write_frame(&mut stream, &hello, DEFAULT_MAX_FRAME_BYTES).map_err(|e| lost(format!("fab: hello write: {e}")))?;
    let ack: Value = read_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES).map_err(|e| lost(format!("fab: hello read: {e}")))?;
    if ack.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(refused(&ack));
    }
    let full_op = if op.starts_with("admin.") { op.to_owned() } else { format!("admin.{op}") };
    body.insert("op".to_owned(), Value::String(full_op));
    write_frame(&mut stream, &Value::Object(body), DEFAULT_MAX_FRAME_BYTES).map_err(|e| lost(format!("fab: request write: {e}")))?;
    let reply: Value = read_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES).map_err(|e| lost(format!("fab: reply read: {e}")))?;
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(refused(&reply));
    }
    Ok(reply)
}

/// `fabd client-init DIR --socket PATH --project P --repo R [--seat-key FILE]`
/// `fabd client-init DIR --fabd-place` (a root already bound to a gateway: rewrite only its address)
pub fn cmd_client_init(args: &[String]) -> i32 {
    let run = || -> Result<String, String> {
        let (local, rest) = take_opt(args, "--socket")?;
        let (project, rest) = take_opt(&rest, "--project")?;
        let (repo, rest) = take_opt(&rest, "--repo")?;
        let (seat_key, rest) = take_opt(&rest, "--seat-key")?;
        let (host, rest) = take_opt(&rest, "--host")?;
        let (gateway_json, rest) = take_opt(&rest, "--gateway-json")?;
        let (place, rest) = take_place_flag(&rest);
        if rest.len() != 1 {
            return Err(
                "usage: fabd client-init DIR --socket PATH --project P --repo R [--seat-key FILE] | \
                 client-init DIR --fabd-place (a gateway-bound root)"
                    .to_owned(),
            );
        }
        let dir = PathBuf::from(&rest[0]);
        let root = if dir.is_absolute() {
            dir
        } else {
            std::env::current_dir()
                .map_err(|e| format!("fab: cwd: {e}"))?
                .join(dir)
        };
        // `--fabd-place` names no address: each bind reads host and port from the fleet settings (go/fabclient place.go,
        // fabd/transport.py place_door), so a fabd that moves takes the door with it. It rewrites an already-bound gateway
        // root's address only; with any other binding option it is a refusal, never a silent pick between the two.
        if place {
            if host.is_some() || local.is_some() || gateway_json.is_some() || project.is_some() || repo.is_some() || seat_key.is_some() {
                return Err("fab: client-init --fabd-place names no address and takes no other binding option".to_owned());
            }
            return rewrite_door_place(&root);
        }
        if !root.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&root)
                .map_err(|e| format!("fab: mkdir {}: {e}", root.display()))?;
        }
        let identity = root.join("id_ed25519");
        if let Some(seat_path) = seat_key {
            if !identity.exists() {
                write_from_seat(Path::new(&seat_path), &identity)?;
            }
        }
        if !identity.exists() {
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "fabd-client", "-f"])
                .arg(&identity)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| format!("fab: ssh-keygen: {e}"))?;
            if !status.success() {
                return Err("fab: ssh-keygen failed".to_owned());
            }
        }
        if let Some(sock) = local {
            let conf = json!({
                "socket": sock,
                "identity": "id_ed25519",
                "project": project,
                "repo": repo,
            });
            let encoded = serde_json::to_vec_pretty(&conf)
                .map_err(|e| format!("fab: encode fabd-client.json: {e}"))?;
            fleetd_infra::fs::replace_atomic(
                &root.join("fabd-client.json"),
                &encoded,
                fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
            )
            .map_err(|e| format!("fab: write fabd-client.json: {e}"))?;
        } else if gateway_json.is_some() || host.is_some() {
            return Err("fab: client-init gateway mode requires --socket in local staging".to_owned());
        }
        let pub_path = PathBuf::from(format!("{}.pub", identity.display()));
        let pub_bytes = fleetd_infra::fs::read_regular(&pub_path)
            .map_err(|e| format!("fab: read {}: {e}", pub_path.display()))?;
        let pub_raw = String::from_utf8(pub_bytes)
            .map_err(|e| format!("fab: read {}: {e}", pub_path.display()))?;
        let parts: Vec<&str> = pub_raw.split_whitespace().take(2).collect();
        if parts.len() < 2 {
            return Err(format!("fab: malformed public key in {}", pub_path.display()));
        }
        Ok(parts.join(" "))
    };
    match run() {
        Ok(pub_key) => {
            println!("{pub_key}");
            0
        }
        Err(msg) => {
            eprintln!("{msg}");
            1
        }
    }
}

/// `fabd follow --socket PATH --project P --job J [--token T] [--timeout-ms N]` (`6fc186f1a2fa`, `302c356e231b`).
pub fn cmd_follow(args: &[String]) -> i32 {
    let run = || -> Result<Value, String> {
        let (sock_opt, rest) = take_opt(args, "--socket")?;
        let (proj_opt, rest) = take_opt(&rest, "--project")?;
        let (job_opt, rest) = take_opt(&rest, "--job")?;
        let (token, rest) = take_opt(&rest, "--token")?;
        let (timeout_opt, rest) = take_opt(&rest, "--timeout-ms")?;
        if !rest.is_empty() { return Err(format!("fab: unexpected follow arg '{}'", rest[0])); }
        let (sock, project, job) = (sock_opt.ok_or("fab: follow requires --socket")?, proj_opt.ok_or("fab: follow requires --project")?, job_opt.ok_or("fab: follow requires --job")?);
        let timeout_ms: u64 = timeout_opt.as_deref().and_then(|s| s.parse().ok()).unwrap_or(crate::DEFAULT_JOB_WAIT_MAX_MS);
        let dial = |tok: &Option<String>| -> Result<(UnixStream, Vec<String>), String> {
            let mut s = fleetd_infra::accept::connect(Path::new(&sock)).map_err(|e| format!("fab: connect {sock}: {e}"))?;
            let _ = s.set_read_timeout(Some(ADMIN_IO_TIMEOUT)); let _ = s.set_write_timeout(Some(ADMIN_IO_TIMEOUT));
            write_frame(&mut s, &HelloRequest { op: "hello".into(), proto: DEFAULT_PROTO_VERSION, client: ADMIN_CLIENT_NAME.into(), token: tok.clone(), features: Vec::new(), requires: Vec::new(), extra: Default::default() }, DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: hello write: {e}"))?;
            let ack: Value = read_frame(&mut s, DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: hello read: {e}"))?;
            if ack.get("ok").and_then(Value::as_bool) != Some(true) { return Err(format!("fab: hello refused: {ack}")); }
            Ok((s, ack.get("features").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()))
        };
        let (mut stream, feats) = dial(&token)?;
        let mut seen = Value::Null;
        if feats.iter().any(|f| f == crate::WAIT_MUX_FEATURE) && feats.iter().any(|f| f == crate::WAIT_MUX_FOLLOW_FEATURE) {
            write_frame(&mut stream, &json!({"op": crate::WAIT_MUX_OP, "project": project}), DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: mux open: {e}"))?;
            let open: Value = read_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: mux open read: {e}"))?;
            if open.get("ok").and_then(Value::as_bool) != Some(true) { return Err(format!("fab: mux open refused: {open}")); }
            for id in 1u64.. {
                write_frame(&mut stream, &json!({"op": "wait", "id": id, "job": &job, "seen_revision": &seen, "timeout_ms": timeout_ms}), DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: mux wait: {e}"))?;
                let reply: Value = read_frame(&mut stream, DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: mux reply: {e}"))?;
                if reply.get("ok").and_then(Value::as_bool) != Some(true) { return Err(format!("fab: mux wait refused: {reply}")); }
                if reply["job"]["terminal"] == json!(true) { return Ok(reply); }
                seen = reply["job"]["revision"].clone();
            }
        }
        let mut first = Some(stream);
        loop {
            let mut s = match first.take() { Some(s) => s, None => dial(&token)?.0 };
            write_frame(&mut s, &json!({"op": "job.wait", "project": &project, "job": &job, "seen_revision": &seen, "timeout_ms": timeout_ms}), DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: wait write: {e}"))?;
            let reply: Value = read_frame(&mut s, DEFAULT_MAX_FRAME_BYTES).map_err(|e| format!("fab: wait read: {e}"))?;
            if reply.get("ok").and_then(Value::as_bool) != Some(true) { return Err(format!("fab: wait refused: {reply}")); }
            if reply["job"]["terminal"] == json!(true) { return Ok(reply); }
            seen = reply["job"]["revision"].clone();
        }
    };
    match run() { Ok(doc) => { println!("{doc}"); 0 } Err(msg) => { eprintln!("{msg}"); 1 } }
}

/// Gen3 ecefd58c3618 + 6efc8294ea71 (`fabd/client.py` `fold_modules`, `client/cmd/fabc/foldmodules.go`):
/// fold a `-m tests` module list past `bound` (`operation.max_argv_items`) into one `--modules WORD`.
pub fn fold_modules(command: &[String], bound: usize) -> Vec<String> {
    if command.len() <= bound || command.len() < 3 || command[1] != "-m" || command[2] != "tests" {
        return command.to_vec();
    }
    let is_mod_word = |w: &str| {
        !w.is_empty() && w.split('.').all(|seg| {
            let mut cs = seg.chars();
            cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let names = &command[3..];
    if !names.is_empty() && names.iter().all(|n| is_mod_word(n)) {
        return vec![command[0].clone(), command[1].clone(), command[2].clone(), "--modules".to_owned(), names.join(" ")];
    }
    command.to_vec()
}

/// Fold `-m tests` argv against policy's `operation.max_argv_items` (gen3 6efc8294ea71).
pub fn fold_modules_with_policy(command: &[String], cfg: &crate::FabConfig) -> Vec<String> {
    fold_modules(command, cfg.max_argv_items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FabConfig, FabService};
    use fleetd_infra::crypto::random_bytes;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A service on a fresh gen3 database under `dir`, the daemon's own store (`fabd init`, then `FabService::open`).
    fn fresh_service(dir: &std::path::Path) -> FabService {
        crate::sqlite_store::SqliteStore::initialize(dir, "fab").expect("fabd init");
        FabService::open(FabConfig::for_dir(dir)).expect("open")
    }

    fn tmp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fabd-cli-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    #[test]
    fn write_from_seat_derives_valid_openssh_keypair_and_rejects_mismatch() {
        let dir = tmp_dir("seatkey");
        let master: [u8; 64] = random_bytes().expect("rng");
        let seed = dregg_seed_key(&master, SDK_KEY_PATH);
        let pub_bytes = ed25519_public_key(&seed);
        let seat_json = dir.join("seat-a.json");
        fs::write(
            &seat_json,
            serde_json::to_vec(&json!({
                "seed_hex": hex_encode(&master),
                "public_key_hex": hex_encode(&pub_bytes),
            }))
            .expect("json"),
        )
        .expect("write seat json");

        let id_path = dir.join("id_ed25519");
        let pub_out = write_from_seat(&seat_json, &id_path).expect("write_from_seat");
        assert!(pub_out.starts_with("ssh-ed25519 "));
        let priv_text = fs::read_to_string(&id_path).expect("read priv");
        let begin_hdr = format!("-----BEGIN {OPENSSH_PEM_LABEL}-----\n");
        let end_ftr = format!("-----END {OPENSSH_PEM_LABEL}-----\n");
        assert!(priv_text.starts_with(&begin_hdr));
        assert!(priv_text.ends_with(&end_ftr));

        // Mismatched public_key_hex must be refused.
        let bad_json = dir.join("bad.json");
        fs::write(
            &bad_json,
            serde_json::to_vec(&json!({
                "seed_hex": hex_encode(&master),
                "public_key_hex": "00".repeat(32),
            }))
            .expect("json"),
        )
        .expect("write bad json");
        let err = write_from_seat(&bad_json, &dir.join("id_bad")).expect_err("must reject");
        assert!(err.contains("does not derive"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wildcard_grant_and_whoami_fleet_and_repos_work() {
        let dir = tmp_dir("wildcard");
        let svc = Arc::new(fresh_service(&dir));
        // gen3's schema holds a grant to its project and repo (foreign keys), so both exist first.
        svc.dispatch("root", "admin.project.add", json!({ "name": "staging" })).expect("project");
        svc.dispatch("root", "admin.repo.add", json!({ "project": "staging", "name": "sample" })).expect("repo");
        let added = svc
            .dispatch(
                "root",
                "admin.principal.add",
                json!({ "fleet": "staging", "name": "seat-a" }),
            )
            .expect("principal.add");
        assert_eq!(added["principal"], json!("seat-a"));
        assert_eq!(added["fleet"], json!("staging"));

        svc.dispatch("root", "admin.grant.add", json!({"principal": "seat-a", "project": "staging", "capabilities": ["*"], "repos": ["sample"]}),) .expect("grant.add");

        let who = svc
            .dispatch("seat-a", "whoami", json!({}))
            .expect("whoami");
        assert_eq!(who["name"], json!("seat-a"));
        assert_eq!(who["fleet"], json!("staging"));
        assert_eq!(who["principal"], json!("seat-a"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tip_bound_job_checks_out_exact_commit_and_refuses_missing_source_without_spawning() {
        let dir = tmp_dir("tip-checkout");
        let svc = Arc::new(fresh_service(&dir));
        svc.dispatch("root", "admin.project.add", json!({ "name": "p" }))
            .expect("project");
        svc.dispatch(
            "root",
            "admin.repo.add",
            json!({ "project": "p", "name": "r" }),
        )
        .expect("repo");
        svc.dispatch("root", "admin.grant.add", json!({"principal": "root", "project": "p", "repo": "r", "capability": "*"}),) .expect("grant");
        svc.dispatch(
            "root",
            "node.register",
            json!({ "host": "local", "total_cores": 4 }),
        )
        .expect("node");

        // 1. Missing-source control: tip-bound submit with absent bare repo must refuse BEFORE spawning.
        let sentinel = dir.join("must-not-exist");
        let err = svc
            .dispatch(
                "root",
                "job.submit",
                json!({
                    "project": "p",
                    "repo": "r",
                    "tip": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                    "argv": ["sh", "-c", format!("echo ran > {}", sentinel.display())],
                }),
            )
            .expect_err("missing source must refuse before spawning");
        assert_eq!(err.code, crate::ErrorCode::NotFound);
        assert!(
            !sentinel.exists(),
            "child must NEVER spawn when requested source is absent"
        );

        // 2. Positive exact-commit checkout: create 2 commits, upload bundle, run job pinned to commit 1.
        let src_repo = dir.join("src");
        fs::create_dir_all(&src_repo).expect("mkdir src");
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&src_repo)
                .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        fs::write(src_repo.join("marker.txt"), "commit-one-exact\n").expect("write 1");
        git(&["add", "marker.txt"]);
        git(&["commit", "-q", "-m", "one"]);
        let tip1 = git(&["rev-parse", "HEAD"]);

        fs::write(src_repo.join("marker.txt"), "commit-two-later\n").expect("write 2");
        git(&["add", "marker.txt"]);
        git(&["commit", "-q", "-m", "two"]);
        let bundle = dir.join("src.bundle");
        git(&["bundle", "create", &bundle.to_string_lossy(), "main"]);
        let bundle_bytes = fs::read(&bundle).expect("read bundle");
        svc.sources()
            .source_put("p", "r", &tip1, &bundle_bytes)
            .expect("source_put");

        let sub = svc
            .dispatch(
                "root",
                "job.submit",
                json!({
                    "project": "p",
                    "repo": "r",
                    "tip": tip1,
                    "argv": ["cat", "marker.txt"],
                }),
            )
            .expect("submit tip1");
        let jid = sub["job"].as_str().unwrap();
        // gen3's follower: each job.wait passes back the revision it saw, until the job ends.
        let (mut seen, mut done) = (Value::Null, Value::Null);
        for _ in 0..6 {
            done = svc
                .dispatch(
                    "root",
                    "job.wait",
                    json!({ "project": "p", "job": jid, "seen_revision": seen, "timeout_ms": crate::DEFAULT_JOB_WAIT_MAX_MS }),
                )
                .expect("wait");
            if done["job"]["terminal"] == json!(true) {
                break;
            }
            seen = done["job"]["revision"].clone();
        }
        assert_eq!(done["job"]["state"], json!("SUCCEEDED"));
        let log = svc
            .dispatch("root", "job.log", json!({ "project": "p", "job": jid }))
            .expect("log")["log"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        assert_eq!(
            log.trim(),
            "commit-one-exact",
            "tip-bound job must run in exact requested commit worktree, got: {log:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A bound client root with a gateway and the fixture's key files, at mode 0o640 (gen3's Rewrite fixture).
    fn place_root(label: &str) -> PathBuf {
        let root = tmp_dir(label);
        for name in ["id_ed25519", "id_ed25519.pub"] {
            fs::write(root.join(name), "x\n").expect("write key file");
        }
        fs::write(root.join("known_hosts"), "kh\n").expect("write known_hosts");
        let conf = json!({
            "gateway": {"host": "192.0.2.13", "hosts": ["192.0.2.13", "10.0.0.9"], "port": 8724,
                        "user": "u", "identity": "id_ed25519", "known_hosts": "known_hosts", "follow_patience_s": 7},
            "project": "notary", "repo": "seats",
        });
        fs::write(root.join("fabd-client.json"), serde_json::to_vec(&conf).unwrap()).expect("write conf");
        fs::set_permissions(root.join("fabd-client.json"), fs::Permissions::from_mode(0o640)).expect("chmod");
        root
    }

    /// `client-init ROOT --fabd-place` alone rewrites ONLY the address: the mark in, host/hosts/port out, every other
    /// field and the file's mode kept (gen3 test_fabd_place_door.Rewrite).
    #[test]
    fn fabd_place_alone_rewrites_only_the_address() {
        let root = place_root("place-rewrite");
        let args: Vec<String> = [root.to_str().unwrap(), "--fabd-place"].iter().map(|s| s.to_string()).collect();
        assert_eq!(cmd_client_init(&args), 0);
        let conf: Value = serde_json::from_slice(&fs::read(root.join("fabd-client.json")).unwrap()).unwrap();
        let door = &conf["gateway"];
        assert_eq!(door["fabd_place"], json!(true), "the mark is written");
        for name in ["host", "hosts", "port"] {
            assert!(door.get(name).is_none(), "{name} must be dropped: {door}");
        }
        assert_eq!(door["user"], json!("u"));
        assert_eq!(door["identity"], json!("id_ed25519"));
        assert_eq!(door["known_hosts"], json!("known_hosts"));
        assert_eq!(door["follow_patience_s"], json!(7));
        assert_eq!(conf["project"], json!("notary"), "project stays");
        assert_eq!(conf["repo"], json!("seats"), "repo stays");
        let mode = fs::metadata(root.join("fabd-client.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "the bound file's mode is kept");
        let _ = fs::remove_dir_all(&root);
    }

    /// `--fabd-place` on a root that binds no gateway refuses: a place rewrite needs an address to replace.
    #[test]
    fn fabd_place_without_a_bound_gateway_refuses() {
        let empty = tmp_dir("place-nogw");
        let args: Vec<String> = [empty.to_str().unwrap(), "--fabd-place"].iter().map(|s| s.to_string()).collect();
        assert_eq!(cmd_client_init(&args), 1, "a root with no fabd-client.json refuses");
        let socket_only = tmp_dir("place-socket");
        fs::write(socket_only.join("fabd-client.json"), r#"{"socket":"/tmp/fabd.sock"}"#).expect("write conf");
        let args: Vec<String> = [socket_only.to_str().unwrap(), "--fabd-place"].iter().map(|s| s.to_string()).collect();
        assert_eq!(cmd_client_init(&args), 1, "a local-socket root has no address to rewrite");
        let _ = fs::remove_dir_all(&empty);
        let _ = fs::remove_dir_all(&socket_only);
    }

    #[test]
    fn persistence_audit11_teeth_write_from_seat_does_not_overwrite_symlinked_pub() {
        use std::os::unix::fs::symlink;
        let dir = tmp_dir("audit11-pub-symlink");
        let master = [0x42u8; 64];
        let seed = dregg_seed_key(&master, SDK_KEY_PATH);
        let pub_hex = hex_encode(&ed25519_public_key(&seed));
        let seat_file = dir.join("seat.json");
        fs::write(
            &seat_file,
            json!({"seed_hex": hex_encode(&master), "public_key_hex": pub_hex}).to_string(),
        )
        .unwrap();
        let identity = dir.join("id_ed25519");
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SENTINEL").unwrap();
        symlink(&victim, dir.join("id_ed25519.pub")).unwrap();

        write_from_seat(&seat_file, &identity).unwrap();
        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "SENTINEL",
            "write_from_seat must atomically replace .pub instead of following symlink via fs::write"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod failopen_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fo-fab-cli-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    #[test]
    fn write_from_seat_refuses_symlinked_seat_file() {
        let dir = scratch("seat-link");
        let master = [0x55u8; 64];
        let seed = dregg_seed_key(&master, SDK_KEY_PATH);
        let pub_hex = hex_encode(&ed25519_public_key(&seed));
        let real = dir.join("real-seat.json");
        fs::write(
            &real,
            json!({"seed_hex": hex_encode(&master), "public_key_hex": pub_hex}).to_string(),
        )
        .expect("write real seat");
        let link = dir.join("seat-link.json");
        symlink(real, &link).expect("symlink seat");
        let identity = dir.join("id_ed25519");

        let err = write_from_seat(&link, &identity)
            .expect_err("write_from_seat must refuse symlinked seat key file");
        assert!(
            err.contains("read"),
            "expected read refusal for symlinked seat key, got: {err}"
        );
        assert!(
            !identity.exists(),
            "identity must not be created when seat file is a symlink"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmd_client_init_refuses_symlinked_pub_file() {
        let dir = scratch("pub-link");
        let root = dir.join("client");
        fs::create_dir_all(&root).expect("mkdir client");
        fs::write(root.join("id_ed25519"), "dummy-key\n").expect("write identity");
        let real_pub = dir.join("real.pub");
        fs::write(&real_pub, "ssh-ed25519 AAAA_TEST_KEY fleet-seat\n")
            .expect("write real pub");
        symlink(real_pub, root.join("id_ed25519.pub")).expect("symlink pub");
        let sock = dir.join("fabd.sock");
        let args = [
            root.display().to_string(),
            "--socket".to_owned(),
            sock.display().to_string(),
            "--project".to_owned(),
            "p".to_owned(),
            "--repo".to_owned(),
            "r".to_owned(),
        ];

        assert_eq!(
            cmd_client_init(&args),
            1,
            "cmd_client_init must refuse symlinked id_ed25519.pub"
        );
        let _ = fs::remove_dir_all(dir);
    }
}
