//! Zero new crate dependencies: speaks the 2-frame `fleetd-front` wire protocol (`hello`, then
//! `refusal.notice`) via `fleetd_infra::frame` with a short bounded timeout, failing open if
//! `fleetd.sock` is absent or unavailable so a fabd answer is never delayed or lost.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_infra::frame::{read_frame, write_frame};
use serde_json::{json, Value};

use crate::FabConfig;

const NOTICE_IO_TIMEOUT: Duration = Duration::from_millis(250);
const NOTICE_MAX_FRAME_BYTES: usize = 64 * 1024;
const FRONT_SOCKET_NAME: &str = "fleetd.sock";
const ASK_AT_MARKER: &str = " \u{2014} ask @";
const EXPLICIT_APPROVAL_MARKER: &str = "(explicit approval required)";

fn front_socket_path(cfg: &FabConfig) -> Option<PathBuf> {
    if let Some(ref sock) = cfg.refusal_notice_sock {
        return Some(sock.clone());
    }
    let settings_path = cfg.fleet_settings.as_deref()?;
    if let Some(env_sock) = std::env::var_os("FLEETD_SOCK").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(env_sock));
    }
    if let Ok(Some(dir)) = fleetd_infra::os_user::socket_dir_for_settings_file(settings_path) {
        return Some(dir.join(FRONT_SOCKET_NAME));
    }
    settings_path
        .parent()
        .map(|global| global.join("fleetd-front").join("run").join(FRONT_SOCKET_NAME))
}

fn send_front_notice(sock: &Path, payload: &Value) {
    let Ok(mut stream) = UnixStream::connect(sock) else { return };
    let _ = stream.set_read_timeout(Some(NOTICE_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(NOTICE_IO_TIMEOUT));
    let hello = json!({"op": "hello", "proto": 1, "client": "fabd"});
    if write_frame(&mut stream, &hello, NOTICE_MAX_FRAME_BYTES).is_err() {
        return;
    }
    let Ok(ack) = read_frame::<_, Value>(&mut stream, NOTICE_MAX_FRAME_BYTES) else { return };
    if ack.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    if write_frame(&mut stream, payload, NOTICE_MAX_FRAME_BYTES).is_err() {
        return;
    }
    let _ = read_frame::<_, Value>(&mut stream, NOTICE_MAX_FRAME_BYTES);
}

/// Forward a `Forbidden` refusal carrying a concrete `@granter` `grant_hint` to `fleetd-front`.
pub(crate) fn notify_refusal(cfg: &FabConfig, caller: &str, op: &str, detail: &str) {
    if caller.is_empty()
        || !detail.contains(ASK_AT_MARKER)
        || detail.contains(EXPLICIT_APPROVAL_MARKER)
    {
        return;
    }
    let Some(sock) = front_socket_path(cfg) else { return };
    let payload = json!({
        "op": "refusal.notice",
        "caller": caller,
        "refused_op": op,
        "detail": detail,
    });
    send_front_notice(&sock, &payload);
}

/// Ask `fleetd-front` to auto-close open refusal notices after `admin.grant.add` succeeds.
pub(crate) fn notify_grant_added(cfg: &FabConfig, caller: &str, granter: &str) {
    if caller.is_empty() {
        return;
    }
    let Some(sock) = front_socket_path(cfg) else { return };
    let payload = json!({
        "op": "refusal.notice",
        "close": true,
        "caller": caller,
        "granter": granter,
        "detail": "fab grant added",
    });
    send_front_notice(&sock, &payload);
}
