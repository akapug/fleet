//! `u32` BE wire framing, flat Gen3 `hello` negotiation, `DRAINING` hello refusal,
//! resend-safety classification, raw trailing byte streams, and `fabd-socket/1` auth
//! (`ssh-keygen -Y verify` SSHSIG or Ed25519 hex, plus `hello` bearer tokens).

use crate::{
    ErrorCode, FabError, DEFAULT_DRAIN_WAIT_S, DEFAULT_MAX_FRAME_BYTES,
    DEFAULT_MAX_RAW_STREAM_BYTES, DEFAULT_PROTO_VERSION, DEFAULT_SCHEMA_VERSION,
    DEFAULT_STREAM_CHUNK_BYTES,
};
use fleetd_infra::crypto::{
    ed25519_sign, ed25519_verify, hex_decode_lower, hex_encode, random_bytes,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const SSHSIG_VERIFY_TIMEOUT: Duration = Duration::from_secs(2);
const SSHSIG_VERIFY_MAX_BYTES: usize = 64 << 10;

pub const SOCKET_AUTH_DOMAIN: &str = "fabd-socket/1";
pub const SERVER_BANNER: &str = "fabd/gen5";

#[derive(Debug, Clone)]
pub struct WireConfig {
    pub proto_version: u32,
    pub max_frame_bytes: usize,
    pub stream_chunk_bytes: usize,
    pub max_raw_stream_bytes: usize,
    pub drain_wait_s: u64,
    pub schema_version: u32,
    pub domain_id: String,
}

impl Default for WireConfig {
    fn default() -> Self {
        Self {
            proto_version: DEFAULT_PROTO_VERSION,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            stream_chunk_bytes: DEFAULT_STREAM_CHUNK_BYTES,
            max_raw_stream_bytes: DEFAULT_MAX_RAW_STREAM_BYTES,
            drain_wait_s: DEFAULT_DRAIN_WAIT_S,
            schema_version: DEFAULT_SCHEMA_VERSION,
            domain_id: crate::DEFAULT_DOMAIN_ID.to_owned(),
        }
    }
}

/// The frame is fleetd-infra's (one copy with the chat room relay's fabd client).
pub use fleetd_infra::frame::{read_frame, write_frame, WireFrameError};

// ---------------------------------------------------------------------------
// Chunked raw byte stream helpers (kept for internal streaming utilities)
// ---------------------------------------------------------------------------

/// Write raw bytes as `u32` BE length-prefixed chunks terminated by a `0u32` EOF sentinel.
pub fn write_raw_stream<W: Write>(
    writer: &mut W,
    data: &[u8],
    chunk_bytes: usize,
    max_frame_bytes: usize,
) -> Result<(), WireFrameError> {
    let effective_chunk = chunk_bytes.clamp(1, max_frame_bytes);
    for chunk in data.chunks(effective_chunk) {
        let len_be = (chunk.len() as u32).to_be_bytes();
        writer.write_all(&len_be)?;
        writer.write_all(chunk)?;
    }
    writer.write_all(&0u32.to_be_bytes())?;
    writer.flush()?;
    Ok(())
}

/// Read raw bytes from `u32` BE length-prefixed chunks until the `0u32` EOF sentinel.
pub fn read_raw_stream<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
    max_total_bytes: usize,
) -> Result<Vec<u8>, WireFrameError> {
    let mut out = Vec::new();
    loop {
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 {
            break;
        }
        if len > max_frame_bytes {
            return Err(WireFrameError::FrameTooLarge {
                len,
                max: max_frame_bytes,
            });
        }
        if out.len().saturating_add(len) > max_total_bytes {
            return Err(WireFrameError::FrameTooLarge {
                len: out.len().saturating_add(len),
                max: max_total_bytes,
            });
        }
        let start = out.len();
        out.resize(start + len, 0);
        reader.read_exact(&mut out[start..])?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Hello negotiation & flat Gen3 RPC envelopes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloRequest {
    #[serde(default = "default_hello_op")]
    pub op: String,
    pub proto: u32,
    #[serde(default)]
    pub client: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

fn default_hello_op() -> String {
    "hello".to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResponse {
    pub ok: bool,
    pub proto: u32,
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub min_proto: u32,
    #[serde(default)]
    pub max_proto: u32,
    pub domain_id: String,
    pub writer_epoch: u64,
    pub draining: bool,
    pub challenge: String,
    #[serde(default)]
    pub schema_version: u32,
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SocketAuth {
    pub public_key: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
}

/// Resend-safety classification for ops when a connection drops or hits `DRAINING`.
pub fn is_resend_safe(op: &str, has_idempotency_key: bool) -> bool {
    match op {
        "ping" | "whoami" | "config.get" | "records.list" | "source.check" | "input.have"
        | "input.check" | "job.get" | "job.wait" | "job.list" | "job.log" | "job.top"
        | "job.artifacts" | "status.read" | "capacity.read" | "node.list" | "node.holds"
        | "disk.status" | "admin.stats" | "room.pull" | "witness.heads" | "land.log"
        | "land.status" | "modules.list" | "select.inspect" | "patch.preview" | "worktree.peek" => {
            true
        }
        // Explicitly non-resend-safe without idempotency key (stream / destructive GC):
        "source.put" | "node.gc" | "disk.run" => has_idempotency_key,
        _ => has_idempotency_key,
    }
}

/// Returns true if `op` may carry raw trailing bytes immediately after its JSON request frame.
fn is_raw_upload_op(op: &str) -> bool {
    matches!(
        op,
        "source.put" | "input.put" | "input.blobs" | "input.manifest"
    )
}

/// Compute the declared raw trailing byte count for a streaming upload frame.
/// `input.blobs` declares `length` (ranged) or sums `[sha256, size]` pairs in `blobs` (batch);
/// `input.put` streams `length` bytes when chunked, else `size`; `source.put`/`input.manifest` use `size`.
fn raw_upload_len(op: &str, obj: &serde_json::Map<String, Value>) -> Result<Option<u64>, FabError> {
    if let Some(len_val) = obj.get("length").filter(|_| matches!(op, "input.blobs" | "input.put")) {
        return len_val.as_u64().map(Some).ok_or_else(|| {
            FabError::bad_request(format!("{op} length must be a non-negative integer"))
        });
    }
    if let Some(arr) = obj.get("blobs").filter(|_| op == "input.blobs").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        let mut total: u64 = 0;
        for item in arr {
            let Some(sz) = item.as_array().filter(|p| p.len() == 2).and_then(|p| p[1].as_u64()) else {
                return Ok(None);
            };
            total = total
                .checked_add(sz)
                .ok_or_else(|| FabError::bad_request("input.blobs total size overflow"))?;
        }
        return Ok(Some(total));
    }
    Ok(obj.get("size").and_then(Value::as_u64))
}

fn fail_frame<S: Write>(stream: &mut S, max_frame_bytes: usize, err: FabError) -> Result<(), FabError> {
    write_frame(stream, &err.to_wire_json(), max_frame_bytes)?;
    Err(err)
}

fn fail_hello<S: Write>(
    stream: &mut S,
    cfg: &WireConfig,
    code: &str,
    detail: &str,
    err: FabError,
) -> Result<(), FabError> {
    let refusal = json!({
        "ok": false,
        "error": code,
        "detail": detail,
        "proto": cfg.proto_version,
        "min_proto": cfg.proto_version,
        "max_proto": cfg.proto_version,
    });
    write_frame(stream, &refusal, cfg.max_frame_bytes)?;
    Err(err)
}

/// Run the 1-hello + 1-op Gen3 flat wire protocol exchange over any `Read + Write` stream.
///
/// - `DRAINING` is returned as a `hello` refusal (`{"ok": false, "error": "DRAINING", "wait_s": N, "detail": "..."}`).
/// - Requests are flat JSON objects `{"op": "...", <fields>...}` with optional `auth: {"public_key", "signature"}`.
/// - Replies are flat JSON objects `{"ok": true, <fields>...}` or `{"ok": false, "error": "CODE", "detail": "..."}`.
/// - Streaming upload ops (`source.put`, `input.put`, `input.blobs`, `input.manifest`) with integer `size`
///   and no inline payload fields carry `size` raw bytes immediately following the JSON request frame.
/// - `job.artifacts` may stream raw trailing bytes after its `{"ok": true, ...}` reply frame.
pub fn handle_connection<S: Read + Write, FH, FD, FU>(
    stream: &mut S, cfg: &WireConfig, on_hello: FH, on_dispatch: FD, on_mux: FU,
) -> Result<(), FabError>
where
    FH: FnOnce(&HelloRequest, &str) -> Result<HelloResponse, FabError>,
    FD: FnOnce(Option<&str>, Option<&str>, Option<&str>, &str, Value, Option<Vec<u8>>) -> Result<(Value, Option<Vec<u8>>), FabError>,
    FU: FnOnce(&mut S, Option<&str>, Option<&str>, Option<&str>, Value) -> Result<(), FabError>,
{
    let hello_req: HelloRequest = read_frame(stream, cfg.max_frame_bytes)?;
    if !hello_req.op.is_empty() && hello_req.op != "hello" {
        return fail_hello(stream, cfg, "HELLO_REQUIRED", "first frame must be hello", FabError::bad_request("first frame must be hello"));
    }
    if hello_req.proto != cfg.proto_version {
        return fail_hello(
            stream,
            cfg,
            "PROTO_FLOOR",
            &format!("client v{} outside [{},{}]", hello_req.proto, cfg.proto_version, cfg.proto_version),
            FabError::bad_request(format!("unsupported proto version {}; expected {}", hello_req.proto, cfg.proto_version)),
        );
    }

    let challenge = hex_encode(&random_bytes::<32>()?);
    let hello_resp = match on_hello(&hello_req, &challenge) {
        Ok(resp) => resp,
        Err(err) => {
            write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes)?;
            return if err.code == ErrorCode::Draining { Ok(()) } else { Err(err) };
        }
    };

    if hello_resp.draining {
        let refusal = json!({
            "ok": false,
            "error": "DRAINING",
            "wait_s": cfg.drain_wait_s,
            "detail": "fabd is stopping and takes no new call; nothing was asked, dial again",
        });
        write_frame(stream, &refusal, cfg.max_frame_bytes)?;
        return Ok(());
    }

    let hello_principal = hello_resp.principal.clone();
    write_frame(stream, &hello_resp, cfg.max_frame_bytes)?;

    let raw_req: Value = match read_frame(stream, cfg.max_frame_bytes) {
        Ok(req) => req,
        Err(WireFrameError::UnexpectedEof) => return Ok(()),
        Err(e) => {
            let err = FabError::from(e);
            let _ = write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes);
            return Err(err);
        }
    };

    let Value::Object(mut obj) = raw_req else {
        return fail_frame(stream, cfg.max_frame_bytes, FabError::bad_request("request frame must be a JSON object"));
    };

    let Some(op) = obj.remove("op").and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()) else {
        return fail_frame(stream, cfg.max_frame_bytes, FabError::bad_request("request frame missing string 'op'"));
    };

    // Capture any caller-supplied actor claim so dispatch can refuse a claim that
    // disagrees with the proved principal rather than silently ignoring it.
    let top_actor_claim = obj
        .remove("actor")
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|s| !s.is_empty());

    // Verify optional `auth: { public_key, signature }` over this connection's challenge.
    let (proved_key, auth_principal_claim) = if let Some(auth_val) = obj.remove("auth") {
        let Ok(auth) = serde_json::from_value::<SocketAuth>(auth_val) else {
            return fail_frame(stream, cfg.max_frame_bytes, FabError::unauthorized("auth must name public_key and signature"));
        };
        let verified = if auth.signature.contains("-----BEGIN SSH SIGNATURE-----") {
            verify_ssh_signature(&cfg.domain_id, &challenge, &auth.public_key, &auth.signature)
        } else {
            verify_socket_challenge(&cfg.domain_id, &challenge, &auth.public_key, &auth.signature)
        };
        if !verified {
            return fail_frame(
                stream,
                cfg.max_frame_bytes,
                FabError::new(ErrorCode::Unauthorized, "invalid fabd-socket/1 challenge signature"),
            );
        }
        (Some(auth.public_key), auth.principal.filter(|s| !s.is_empty()))
    } else {
        (None, None)
    };

    if let (Some(a), Some(p)) = (&top_actor_claim, &auth_principal_claim) {
        if a != p {
            return fail_frame(
                stream,
                cfg.max_frame_bytes,
                FabError::unauthorized(format!("claimed actor '{a}' disagrees with auth.principal '{p}'")),
            );
        }
    }
    let claimed_actor = top_actor_claim.or(auth_principal_claim);

    // Read raw trailing bytes for streaming upload ops when declared and no inline data is present.
    let raw_bytes = if is_raw_upload_op(&op)
        && !obj.contains_key("data_hex")
        && !obj.contains_key("data_utf8")
        && !obj.contains_key("manifest")
    {
        let declared_size = match raw_upload_len(&op, &obj) {
            Ok(v) => v,
            Err(err) => {
                write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes)?;
                return Ok(());
            }
        };
        if let Some(size_u64) = declared_size {
            let size = usize::try_from(size_u64).unwrap_or(usize::MAX);
            if size > cfg.max_raw_stream_bytes {
                return fail_frame(
                    stream,
                    cfg.max_frame_bytes,
                    FabError::bad_request(format!(
                        "raw stream size {size_u64} exceeds max {} (policy {})",
                        cfg.max_raw_stream_bytes,
                        crate::RAW_STREAM_CAP_KEY
                    )),
                );
            }
            let mut buf = vec![0u8; size];
            if size > 0 {
                if let Err(e) = stream.read_exact(&mut buf) {
                    let err = FabError::from(WireFrameError::from(e));
                    let _ = write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes);
                    return Err(err);
                }
            }
            Some(buf)
        } else {
            None
        }
    } else {
        None
    };

    if op == crate::WAIT_MUX_OP {
        if let Err(err) = on_mux(stream, proved_key.as_deref(), hello_principal.as_deref(), claimed_actor.as_deref(), Value::Object(obj)) {
            let _ = write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes);
        }
        return Ok(());
    }

    match on_dispatch(
        proved_key.as_deref(),
        hello_principal.as_deref(),
        claimed_actor.as_deref(),
        &op,
        Value::Object(obj),
        raw_bytes,
    ) {
        Ok((data, trailing_out)) => {
            let reply = match data {
                Value::Object(mut map) => {
                    map.insert("ok".to_owned(), Value::Bool(true));
                    Value::Object(map)
                }
                other => json!({ "ok": true, "value": other }),
            };
            // A reply past the frame is answered in words, never by closing the channel silently (12-14: an unscoped
            // `fab job list` reply over 16 MiB read "the fabd door ... ended the channel ... and said nothing").
            // write_frame measures before it writes, so nothing of the reply is on the stream yet.
            match write_frame(stream, &reply, cfg.max_frame_bytes) {
                Err(WireFrameError::FrameTooLarge { len, max }) => {
                    let err = FabError::new(
                        ErrorCode::TooLarge,
                        format!("the {op} reply is {len} bytes, past the {max}-byte frame, so fabd sent none of it; ask for less (--limit N, or a narrower --project or filter)"),
                    );
                    write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes)?;
                    return Ok(());
                }
                other => other?,
            }
            if let Some(bytes) = trailing_out {
                stream.write_all(&bytes)?;
                stream.flush()?;
            }
            Ok(())
        }
        Err(err) => {
            write_frame(stream, &err.to_wire_json(), cfg.max_frame_bytes)?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// `fabd-socket/1` challenge signing & verification
// ---------------------------------------------------------------------------

pub fn socket_challenge_message(domain_id: &str, challenge: &str, public_key_hex: &str) -> Vec<u8> {
    format!("{SOCKET_AUTH_DOMAIN}\0{domain_id}\0{challenge}\0{public_key_hex}").into_bytes()
}

pub fn sign_socket_challenge(
    seed: &[u8; 32],
    domain_id: &str,
    challenge: &str,
    public_key_hex: &str,
) -> String {
    let msg = socket_challenge_message(domain_id, challenge, public_key_hex);
    let sig = ed25519_sign(seed, &msg);
    hex_encode(&sig)
}

pub fn verify_socket_challenge(
    domain_id: &str,
    challenge: &str,
    public_key_hex: &str,
    signature_hex: &str,
) -> bool {
    let (Some(pk_vec), Some(sig_vec)) = (hex_decode_lower(public_key_hex), hex_decode_lower(signature_hex)) else {
        return false;
    };
    let (Ok(pk), Ok(sig)) = (<[u8; 32]>::try_from(pk_vec), <[u8; 64]>::try_from(sig_vec)) else {
        return false;
    };
    let msg = socket_challenge_message(domain_id, challenge, public_key_hex);
    ed25519_verify(&pk, &msg, &sig)
}

/// Verify an OpenSSH `ssh-keygen -Y sign -n fabd-socket/1` signature over
/// `domain_id + "\0" + challenge + "\0" + public_key`, matching Gen3 `fabc` (`proof.go`).
pub fn verify_ssh_signature(
    domain_id: &str,
    challenge: &str,
    public_key: &str,
    signature: &str,
) -> bool {
    verify_ssh_signature_with(Path::new("ssh-keygen"), domain_id, challenge, public_key, signature)
}

/// Like [`verify_ssh_signature`], invoking an explicit `ssh_keygen` binary path.
pub fn verify_ssh_signature_with(
    ssh_keygen: &Path,
    domain_id: &str,
    challenge: &str,
    public_key: &str,
    signature: &str,
) -> bool {
    if [domain_id, challenge, public_key].iter().any(|s| s.is_empty() || s.contains('\0'))
        || public_key.contains(['\n', '\r'])
    {
        return false;
    }
    let Ok(nonce) = random_bytes::<8>() else { return false };
    let dir = std::env::temp_dir().join(format!("fabd-sshsig-{}", hex_encode(&nonce)));
    if fs::create_dir_all(&dir).is_err() { return false; }
    let (allowed, sig_file) = (dir.join("allowed_signers"), dir.join("sig"));
    let result = (|| -> bool {
        if fs::write(&allowed, format!("caller {public_key}\n")).is_err() || fs::write(&sig_file, signature).is_err() {
            return false;
        }
        let mut cmd = Command::new(ssh_keygen);
        cmd.args(["-Y", "verify", "-f", &allowed.to_string_lossy(), "-I", "caller", "-n", SOCKET_AUTH_DOMAIN, "-s", &sig_file.to_string_lossy()]);
        let payload = format!("{domain_id}\0{challenge}\0{public_key}");
        fleetd_infra::child::capped(&mut cmd, Some(payload.as_bytes()), SSHSIG_VERIFY_TIMEOUT, SSHSIG_VERIFY_MAX_BYTES)
            .is_ok_and(|got| got.ok())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}
