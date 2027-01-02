
use fleetd_infra::child::{capped, QUIET_GIT};
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::fs::plain_file_name as is_single_component;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use fleetd_infra::json::truthy;
use fleetd_infra::release_same::same_release;

const MAX_JSON_BYTES: u64 = 4 << 20;

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    crate::backing::read_json_document(path, MAX_JSON_BYTES as usize).ok().and_then(|(doc, _)| doc.as_object().cloned())
}

fn is_readonly_err(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(1 | 13 | 30))
}

fn release_roots(estate: &Path) -> Vec<PathBuf> {
    let Ok(estate_canon) = std::fs::canonicalize(estate) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    // The channel folder may be a link to a folder beside it; one that leads out of the estate is refused.
    if let Ok(channel) = std::fs::canonicalize(estate.join("runtime")) {
        if let Ok(releases) = std::fs::canonicalize(channel.join("releases")) {
            if channel.parent() == Some(estate_canon.as_path()) && releases.is_dir() && releases.parent() == Some(channel.as_path()) {
                roots.push(releases);
            }
        }
    }
    if let Ok(releases) = std::fs::canonicalize(estate.join("releases")) {
        if releases.is_dir() && releases.parent() == Some(estate_canon.as_path()) {
            roots.push(releases);
        }
    }
    roots
}

pub fn live_release_dir(estate: &Path) -> Option<PathBuf> {
    let roots = release_roots(estate);
    if roots.is_empty() {
        return None;
    }
    for name in ["front", "current", "runtime/live"] {
        let Ok(resolved) = std::fs::canonicalize(estate.join(name)) else { continue };
        if resolved.is_dir()
            && resolved.parent().is_some_and(|p| roots.iter().any(|r| r.as_path() == p))
            && resolved.file_name().and_then(|s| s.to_str()).is_some_and(is_single_component)
        {
            return Some(resolved);
        }
    }
    None
}

pub fn live_release(estate: &Path) -> Option<String> {
    live_release_dir(estate)?
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn release_dir(estate: &Path, live: &str) -> Option<PathBuf> {
    if !is_single_component(live) {
        return None;
    }
    if let Some(dir) = live_release_dir(estate) {
        if dir.file_name().and_then(|s| s.to_str()) == Some(live) {
            return Some(dir);
        }
    }
    for root in release_roots(estate) {
        let Ok(dir) = std::fs::canonicalize(root.join(live)) else { continue };
        if dir.is_dir() && dir.parent() == Some(root.as_path()) {
            return Some(dir);
        }
    }
    None
}

pub fn home_repo(estate: &Path, live: &str) -> Option<String> {
    let dir = release_dir(estate, live)?;
    read_json_object(&dir.join("artifact-manifest.json"))?
        .get("home_repo")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn live_fleetd_bin(estate: &Path, live: &str) -> Option<PathBuf> {
    if let Some(dir) = release_dir(estate, live) {
        if let Ok(canon) = std::fs::canonicalize(dir.join("bin").join("fleetd")) {
            if canon.is_file() {
                return Some(canon);
            }
        }
    }
    fleetd_infra::proc::own_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .filter(|p| p.is_file())
}

/// Browser build lists reported by `fab nodes --json` for up nodes, or `None` when unread.
pub fn node_browsers() -> Option<Vec<Vec<String>>> {
    let mut cmd = Command::new("fab");
    cmd.args(["nodes", "--json"]);
    let got = capped(&mut cmd, None, Duration::from_secs(30), 4 << 20).ok()?;
    if !got.ok() {
        return None;
    }
    let rows: Vec<Value> = serde_json::from_slice(&got.out).ok()?;
    Some(
        rows.into_iter()
            .filter(|r| r.get("up").and_then(Value::as_bool) == Some(true))
            .map(|r| {
                let mut out: Vec<String> = Vec::new();
                let mut push_val = |v: &Value| {
                    match v {
                        Value::Array(a) => {
                            for item in a {
                                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                                    if !out.iter().any(|x| x == s) {
                                        out.push(s.to_string());
                                    }
                                }
                            }
                        }
                        Value::String(s) if !s.is_empty() && !out.iter().any(|x| x == s) => {
                            out.push(s.to_string());
                        }
                        _ => {}
                    }
                };
                if let Some(b) = r.get("browsers") {
                    push_val(b);
                }
                if let Some(b) = r.get("capabilities").and_then(|c| c.get("browser")) {
                    push_val(b);
                }
                out
            })
            .collect(),
    )
}

/// True when `path` is part of the console surface rendered by the browser walk
/// (`fleetd-console` source, `console.css` / JS assets, page registry, crate manifest).
pub fn is_console_render_path(path: &str) -> bool {
    let p = path.trim().trim_start_matches("./").trim_start_matches('/');
    p.starts_with("rust/crates/fleetd-console/src/")
        || p.starts_with("rust/crates/fleetd-console/assets/")
        || p == "rust/crates/fleetd-console/Cargo.toml"
}

fn is_valid_git_sha(s: &str) -> bool {
    let s = s.trim();
    (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Fail-closed check whether `git diff <old_release>..<new_release>` in `repo` touches any
/// console-rendered file (`is_console_render_path`). Any git, repo, or SHA error returns `Err`
/// so callers treat the surface as changed and never carry a stale browser leg forward.
pub fn console_surface_changed(repo: &str, old_release: &str, new_release: &str) -> Result<bool, String> {
    let repo = repo.trim();
    if repo.is_empty() || !Path::new(repo).is_dir() {
        return Err(format!("console surface diff: repo unavailable ({repo:?})"));
    }
    let (old_sha, new_sha) = (old_release.trim(), new_release.trim());
    if !is_valid_git_sha(old_sha) || !is_valid_git_sha(new_sha) {
        return Err(format!("console surface diff: invalid git sha ({old_sha:?}..{new_sha:?})"));
    }
    let range = format!("{old_sha}..{new_sha}");
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT)
        .arg("-C")
        .arg(repo)
        .args(["diff", "--name-only", "-z", &range, "--"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = capped(&mut cmd, None, Duration::from_secs(15), 4 << 20)
        .map_err(|e| format!("console surface diff spawn failed: {e}"))?;
    if !got.ok() {
        let err = String::from_utf8_lossy(&got.err);
        return Err(format!("git diff {range} failed: {}", err.trim()));
    }
    for raw in got.out.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(raw)
            .map_err(|_| format!("git diff {range} emitted non-utf8 path"))?;
        if is_console_render_path(path) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Run one walk command bounded by `timeout_s`, appending command and output to `log`.
pub fn run_walk(argv: &[String], log: &Path, artifact_dir: &Path, work: &Path, timeout_s: u64) -> Option<i32> {
    let copy = std::env::var_os("XDG_RUNTIME_DIR").and_then(|ram| stripped_input(argv, Path::new(&ram), "strip"));
    let argv = copy.as_ref().map_or(argv, |(argv, _)| argv);
    let code = run_step(argv, log, artifact_dir, work, timeout_s);
    if let Some((_, dir)) = &copy {
        let _ = std::fs::remove_dir_all(dir);
    }
    code
}

const WALK_COPY: &str = "fleet-walk-input-";

/// `argv` with its `--input` program swapped for a copy without symbols, and the folder to remove after the job. A fifth
/// of fleetd is names that nothing on the node reads (a panic keeps file:line). The copy stands in `ram` (a tmpfs): on a
/// drive it would write more than it saves. The same program strips to the same bytes, so fabd's input store still keeps
/// one copy of a release. None, and the walk sends the program as it is, when there is no input or `strip` fails.
fn stripped_input(argv: &[String], ram: &Path, strip: &str) -> Option<(Vec<String>, PathBuf)> {
    let at = argv.iter().position(|a| a == "--input")? + 1;
    let from = Path::new(argv.get(at)?);
    // A walk killed midway leaves its copy behind: the next one takes it away.
    for left in std::fs::read_dir(ram).into_iter().flatten().flatten() {
        let gone = left.file_name().to_str().and_then(|n| n.strip_prefix(WALK_COPY)).is_some_and(|pid| !Path::new("/proc").join(pid).exists());
        if gone {
            let _ = std::fs::remove_dir_all(left.path());
        }
    }
    let dir = ram.join(format!("{WALK_COPY}{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    // The job finds the program by its file name.
    let to = dir.join(from.file_name()?);
    let mut cmd = Command::new(strip);
    cmd.arg("-s").arg("-o").arg(&to).arg(from);
    if !capped(&mut cmd, None, Duration::from_secs(60), 1 << 16).is_ok_and(|got| got.finished() && got.code() == Some(0)) {
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }
    let mut argv = argv.to_vec();
    argv[at] = to.to_string_lossy().into_owned();
    Some((argv, dir))
}

fn run_step(argv: &[String], log: &Path, artifact_dir: &Path, work: &Path, timeout_s: u64) -> Option<i32> {
    let (prog, rest) = argv.split_first()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    let mut fh = open_no_follow(log, &mut opts, true).ok()?;
    if !fh.metadata().ok()?.is_file() {
        return None;
    }
    let header = format!("\n$ {}\n", argv.join(" "));
    let _ = fh.write_all(header.as_bytes());
    let _ = fh.flush();
    let mut cmd = Command::new(prog);
    cmd.args(rest).current_dir(work).env("FAB_ARTIFACT_DIR", artifact_dir);
    match capped(&mut cmd, None, Duration::from_secs(timeout_s.max(1)), 16 << 20) {
        Ok(got) if got.finished() => {
            let _ = fh.write_all(&got.out);
            let _ = fh.write_all(&got.err);
            got.code()
        }
        Ok(_) => {
            let note = format!("console follow step failed to run: timed out after {timeout_s}s\n");
            let _ = fh.write_all(note.as_bytes());
            None
        }
        Err(exc) => {
            let note = format!("console follow step failed to run: {exc}\n");
            let _ = fh.write_all(note.as_bytes());
            None
        }
    }
}

fn build_receipt(
    findings: &[Value],
    detail: &Map<String, Value>,
    tracked: Option<&Map<String, Value>>,
    old: Option<&Map<String, Value>>,
    today: &str,
) -> Value {
    let mut tracked_findings: Vec<Value> = findings.to_vec();
    let mut unowned: Vec<Value> = Vec::new();
    let mut majors_open = 0usize;
    let mark = |f: &mut Value, unowned: &mut Option<&mut Vec<Value>>| {
        if f.get("severity").and_then(Value::as_str) != Some("major") {
            return false;
        }
        let page = f.get("page").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(t) = tracked.and_then(|m| m.get(&page)).filter(|v| truthy(v)) {
            let label = t.as_str().map(str::to_string).unwrap_or_else(|| t.to_string());
            if let Some(obj) = f.as_object_mut() {
                obj.insert("tracked".into(), Value::String(label));
            }
        } else if let Some(u) = unowned.as_deref_mut() {
            if !u.iter().any(|x| x.as_str() == Some(page.as_str())) {
                u.push(Value::String(page));
            }
        }
        true
    };
    for f in &mut tracked_findings {
        if mark(f, &mut Some(&mut unowned)) {
            majors_open += 1;
        }
    }
    let mut detail_out = detail.clone();
    if let Some(arr) = detail_out.get_mut("findings").and_then(Value::as_array_mut) {
        for f in arr {
            mark(f, &mut None);
        }
    }
    detail_out.insert("majors_untracked".into(), Value::Array(unowned));
    let mut doc = Map::new();
    doc.insert(
        "agent".into(),
        json!({"date": today, "findings": tracked_findings.len(), "majors_open": majors_open,
            "experimental": findings.iter().filter(|f| f["severity"] == EXPERIMENTAL_FINDING).count()}),
    );
    if let Some(owner) = old
        .and_then(|o| o.get("owner"))
        .filter(|o| o.as_object().and_then(|m| m.get("date")).is_some_and(truthy))
    {
        doc.insert("owner".into(), owner.clone());
    }
    doc.insert("detail".into(), Value::Object(detail_out));
    Value::Object(doc)
}

fn preserves_same_release_browser(
    old: Option<&Map<String, Value>>,
    detail: &Map<String, Value>,
    candidate: &str,
) -> bool {
    let new_walked = detail.get("walked").and_then(Value::as_object);
    if new_walked.and_then(|w| w.get("browser")).is_some_and(Value::is_object) {
        return false;
    }
    let Some(new_release) = new_walked
        .and_then(|w| w.get("release"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let c = candidate.trim();
            (!c.is_empty()).then_some(c)
        })
    else {
        return false;
    };
    let Some(old_walked) = old
        .and_then(|o| o.get("detail"))
        .and_then(|d| d.get("walked"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if !old_walked.get("browser").is_some_and(Value::is_object) {
        return false;
    }
    let Some(old_release) = old_walked
        .get("release")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    same_release(old_release, new_release)
}

/// Build and write the console-pass receipt (`staging/console_walk.py` `track`/`receipt`/`write`),
/// calling `mirror_durable` to store the durable envelope when configured.
pub fn write_gate_receipt<F>(
    tree: &Path,
    path: &Path,
    doc: &Value,
    candidate: &str,
    store_dir: Option<&Path>,
    mut mirror_durable: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Value) -> Result<(), String>,
{
    let findings = doc.get("findings").and_then(Value::as_array).ok_or("walk.json missing findings")?;
    let detail = doc.get("detail").and_then(Value::as_object).ok_or("walk.json missing detail")?;
    if let Some(w) = detail.get("walked").and_then(|w| w.get("release")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if !candidate.is_empty() && !candidate.starts_with(w) {
            return Err(format!("refused: receipt candidate {candidate} does not match walked release {w}"));
        }
    }
    let old = read_json_object(path);
    if preserves_same_release_browser(old.as_ref(), detail, candidate) {
        return Ok(());
    }
    let tracked = read_json_object(&tree.join("staging").join("console-walk-tracked.json"))
        .or_else(|| path.parent().and_then(|p| read_json_object(&p.join("console-walk-tracked.json"))))
        .or_else(|| store_dir.and_then(Path::parent).and_then(|p| read_json_object(&p.join("console-walk-tracked.json"))));
    let today = fleetd_infra::time::UtcTimestamp::now()
        .map(|t| t.format_utc_seconds()[5..10].to_string())
        .unwrap_or_else(|| "01-01".into());
    let receipt_doc = build_receipt(findings, detail, tracked.as_ref(), old.as_ref(), &today);
    let mut stored = false;
    if !candidate.is_empty() {
        if let Some(sdir) = store_dir {
            mirror_durable(sdir, &receipt_doc)?;
            stored = true;
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(parent) {
            if stored && is_readonly_err(&e) {
                return Ok(());
            }
            return Err(e.to_string());
        }
    }
    let mut text = fleetd_infra::pyjson::dumps_value(&receipt_doc, Some(1), false);
    text.push('\n');
    match replace_atomic(path, text.as_bytes(), ReplaceOptions { mode: 0o644 }) {
        Ok(()) => Ok(()),
        Err(ReplaceError::NotPublished(ref e) | ReplaceError::PublishedButNotSynced(ref e))
            if stored && is_readonly_err(e) =>
        {
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn is_safe_request_target(target: &str) -> bool {
    target.starts_with('/')
        && !target.starts_with("//")
        && !target.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

const MAX_HTTP_HEADERS: usize = 64 << 10;
// 16 MiB loopback read cap (matching run_walk's 16 MiB output cap): bounds OOM while allowing
// legitimate 24h ?format=json envelopes (>2 MiB on live hubs).
// Page HTML byte budgets are enforced separately by cache::over_budget / settings::PageBudgets.
const MAX_HTTP_BODY: usize = 16 << 20;

fn is_safe_http_method(method: &str) -> bool {
    !method.is_empty() && method.bytes().all(|b| b.is_ascii_uppercase())
}

fn read_chunked_body(s: &mut TcpStream, mut buf: Vec<u8>, target: &str) -> Result<Vec<u8>, String> {
    let mut cur = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    let fill = |s: &mut TcpStream, buf: &mut Vec<u8>, cur: &mut usize, tmp: &mut [u8; 4096]| -> Result<usize, String> {
        if *cur >= 4096 {
            buf.drain(..*cur);
            *cur = 0;
        }
        loop {
            match s.read(tmp) {
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("read {target}: {e}")),
            }
        }
    };
    loop {
        let line_end = loop {
            if let Some(rel) = buf[cur..].windows(2).position(|w| w == b"\r\n") {
                break cur + rel;
            }
            if buf.len() - cur > MAX_HTTP_HEADERS {
                return Err(format!("chunked header line too long on {target}"));
            }
            if fill(s, &mut buf, &mut cur, &mut tmp)? == 0 {
                return Err(format!("unexpected EOF in chunked header on {target}"));
            }
        };
        let size_line = String::from_utf8_lossy(&buf[cur..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid chunk size {size_hex:?} on {target}"))?;
        cur = line_end + 2;
        if chunk_len == 0 {
            loop {
                let end = loop {
                    if let Some(rel) = buf[cur..].windows(2).position(|w| w == b"\r\n") {
                        break cur + rel;
                    }
                    if buf.len() - cur > MAX_HTTP_HEADERS {
                        return Err(format!("chunked trailer too long on {target}"));
                    }
                    if fill(s, &mut buf, &mut cur, &mut tmp)? == 0 {
                        return Ok(out);
                    }
                };
                let empty = end == cur;
                cur = end + 2;
                if empty {
                    return Ok(out);
                }
            }
        }
        if out.len().saturating_add(chunk_len) > MAX_HTTP_BODY {
            return Err(format!("chunked HTTP body exceeded {MAX_HTTP_BODY} bytes on {target}"));
        }
        let need = chunk_len + 2;
        while buf.len() - cur < need {
            if fill(s, &mut buf, &mut cur, &mut tmp)? == 0 {
                return Err(format!("unexpected EOF in chunked body on {target}"));
            }
        }
        if &buf[cur + chunk_len..cur + need] != b"\r\n" {
            return Err(format!("malformed chunk terminator on {target}"));
        }
        out.extend_from_slice(&buf[cur..cur + chunk_len]);
        cur += need;
    }
}

fn http_request_local_full(port: u16, method: &str, target: &str) -> Result<(u16, Option<String>, String), String> {
    if !is_safe_http_method(method) {
        return Err(format!("invalid HTTP method: {method:?}"));
    }
    if !is_safe_request_target(target) {
        return Err(format!("invalid HTTP request target: {target:?}"));
    }
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(5))
        .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    let len_hdr = if matches!(method, "GET" | "HEAD") { "" } else { "Content-Length: 0\r\n" };
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{}: 1\r\n{len_hdr}Connection: close\r\n\r\n",
        crate::http::WALK_HEADER
    );
    s.write_all(req.as_bytes()).map_err(|e| format!("write {target}: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADERS {
            return Err(format!("HTTP response headers exceeded {MAX_HTTP_HEADERS} bytes on {target}"));
        }
        match s.read(&mut chunk) {
            Ok(0) => return Err(format!("malformed HTTP status on {target}")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read {target}: {e}")),
        }
    };
    let rest = buf.split_off(head_end + 4);
    let head = String::from_utf8_lossy(&buf[..head_end]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status on {target}"))?;
    if method == "HEAD" || (100..200).contains(&status) || status == 204 || status == 304 {
        return Ok((status, None, String::new()));
    }
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut location: Option<String> = None;
    for line in lines {
        let Some((name, val)) = line.split_once(':') else { continue };
        let (name, val) = (name.trim(), val.trim());
        if name.eq_ignore_ascii_case("transfer-encoding")
            && val.split(',').any(|t| t.trim().eq_ignore_ascii_case("chunked"))
        {
            is_chunked = true;
        } else if name.eq_ignore_ascii_case("location") {
            location = Some(val.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed = val.parse::<usize>().map_err(|_| format!("invalid Content-Length {val:?} on {target}"))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(format!("conflicting Content-Length headers on {target}"));
                }
            }
            content_length = Some(parsed);
        }
    }
    let mut body = rest;
    if is_chunked {
        body = read_chunked_body(&mut s, body, target)?;
    } else if let Some(len) = content_length {
        if len > MAX_HTTP_BODY {
            return Err(format!("HTTP body exceeded {MAX_HTTP_BODY} bytes on {target}"));
        }
        if body.len() >= len {
            body.truncate(len);
        } else {
            body.reserve(len - body.len());
            while body.len() < len {
                let want = (len - body.len()).min(chunk.len());
                match s.read(&mut chunk[..want]) {
                    Ok(0) => return Err(format!("truncated HTTP body on {target}: got {} of {len} bytes", body.len())),
                    Ok(n) => body.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("read {target}: {e}")),
                }
            }
        }
    } else if body.len() < MAX_HTTP_BODY {
        let cap = (MAX_HTTP_BODY - body.len()) as u64;
        s.take(cap).read_to_end(&mut body).map_err(|e| format!("read {target}: {e}"))?;
    } else {
        body.truncate(MAX_HTTP_BODY);
    }
    Ok((status, location, String::from_utf8_lossy(&body).into_owned()))
}

fn http_request_local(port: u16, method: &str, target: &str) -> Result<(u16, String), String> {
    http_request_local_full(port, method, target).map(|(st, _loc, body)| (st, body))
}

fn http_get_local(port: u16, target: &str) -> Result<(u16, String), String> {
    http_get_local_full(port, target).map(|(st, _loc, body)| (st, body))
}

fn http_get_local_full(port: u16, target: &str) -> Result<(u16, Option<String>, String), String> {
    http_request_local_full(port, "GET", target)
}

/// The request target a console redirect points at, or None when the Location is not followable:
/// loopback paths as-is, absolute loopback URLs reduced to path+query, scheme-relative and
/// off-origin targets refused. The fetch always goes to 127.0.0.1:{port}, so only the local
/// console's own redirects are ever followed.
fn redirect_target(loc: &str) -> Option<String> {
    let loc = loc.trim();
    let path = if loc.starts_with('/') {
        if loc.starts_with("//") { return None; }
        loc.to_owned()
    } else if let Some((_, rest)) = loc.split_once("://") {
        let slash = rest.find('/')?;
        let authority = &rest[..slash];
        let host = authority.rsplit('@').next()?.split(':').next()?;
        let loopback = host == "localhost"
            || host.ends_with(".localhost")
            || host.parse::<std::net::Ipv4Addr>().map(|ip| ip.is_loopback()).unwrap_or(false);
        if !loopback { return None; }
        rest[slash..].to_owned()
    } else {
        return None;
    };
    let path = path.split('#').next().unwrap_or("");
    is_safe_request_target(path).then(|| path.to_owned())
}

fn extract_internal_links(html: &str, page_path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find("href=\"") {
        rest = &rest[idx + 6..];
        let Some(end) = rest.find('"') else { break };
        let raw = rest[..end].replace("&amp;", "&");
        rest = &rest[end + 1..];
        if raw.is_empty()
            || raw.bytes().any(|b| b <= 0x20 || b == 0x7f)
            || raw.starts_with('#')
            || raw.starts_with("//")
            || raw.split(['/', '?', '#']).next().is_some_and(|seg| seg.contains(':'))
        {
            continue;
        }
        let no_frag = raw.split('#').next().unwrap_or("");
        if no_frag.is_empty() || no_frag.contains("advanced=") { continue; }
        let candidate = if no_frag.starts_with('/') {
            no_frag.to_owned()
        } else if no_frag.starts_with('?') {
            format!("{page_path}{no_frag}")
        } else {
            format!("/{no_frag}")
        };
        if is_safe_request_target(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// Options for running the headless Chromium CDP browser leg during `walk_local_with_browser`.
#[derive(Clone, Debug)]
pub struct BrowserWalkOpts {
    pub browser_build: Option<String>,
    pub widths: Vec<u32>,
}

impl Default for BrowserWalkOpts {
    fn default() -> Self {
        Self { browser_build: None, widths: vec![360, 650, 800, 1024, 1440] }
    }
}

// split_words: a run of letters a line break cut in the middle, in text the browser draws (a closed fold's text still has
// line boxes, at whatever width the closed fold has: the sign-in fold in every page's head read as 12 split words).
// scroll_clip: .scroll wrappers hiding horizontal overflow (scrollWidth > clientWidth + 2).
// out_of_box: visible cells/cards extending outside the viewport (rect.right > innerWidth + 2).
// overlaps: visible sibling grid/table cells overlapping by > 2px in both axes.
const CDP_EVAL_JS: &str = "(() => { const sw = document.documentElement ? document.documentElement.scrollWidth : 0; const iw = window.innerWidth || 0; const body = document.body ? document.body.innerText.trim().length : 0; const styled = !!document.querySelector('style') && getComputedStyle(document.body).fontFamily.length > 0; let split = 0; const walker = document.createTreeWalker(document.body || document.documentElement, NodeFilter.SHOW_TEXT); let node; while ((node = walker.nextNode())) { const parent = node.parentElement; if (parent && (parent.closest('code') || parent.closest('pre') || !parent.checkVisibility())) continue; const t = node.textContent || ''; if (!t.trim()) continue; const re = /\\p{L}{2,}/gu; let m; while ((m = re.exec(t))) { const r = document.createRange(); r.setStart(node, m.index); r.setEnd(node, re.lastIndex); const rects = r.getClientRects(); const tops = new Set(); for (const rc of rects) tops.add(Math.round(rc.top)); if (tops.size > 1) split += 1; } } let scroll_clip = 0; for (const el of document.querySelectorAll('.scroll')) { if (el.clientWidth > 0 && el.scrollWidth > el.clientWidth + 2) scroll_clip += 1; } let out_of_box = 0; for (const el of document.querySelectorAll('main .ag-list>details>summary>span, main .ag-list>details, main .node, main .tile, main td, main th')) { const r = el.getBoundingClientRect(); if (r.width > 0 && r.height > 0 && !el.closest('.scroll') && r.right > iw + 2) out_of_box += 1; } let overlaps = 0; for (const row of document.querySelectorAll('main .ag-list>details>summary, main .agh')) { const kids = [...row.children].map(c => c.getBoundingClientRect()).filter(r => r.width > 0 && r.height > 0); for (let i = 0; i < kids.length; i++) { for (let j = i + 1; j < kids.length; j++) { const a = kids[i], b = kids[j]; const ox = Math.min(a.right, b.right) - Math.max(a.left, b.left); const oy = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top); if (ox > 2 && oy > 2) overlaps += 1; } } } return { scroll_width: sw, inner_width: iw, overflow: sw > iw + 1, body_len: body, styled, split_words: split, scroll_clip, out_of_box, overlaps }; })()";
const MAX_WS_FRAME: usize = 8 << 20;
static CDP_PROFILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn find_browser_binary(browser_build: Option<&str>) -> Option<(PathBuf, String)> {
    use fleetd_seats::optional_programs as programs;
    if let Ok(explicit) = std::env::var("FLEET_CONSOLE_BROWSER_BIN") {
        let p = PathBuf::from(explicit.trim());
        if fleetd_infra::assistant::is_executable_file(&p) {
            return Some((p, browser_build.unwrap_or("env").to_string()));
        }
    }
    programs::browser_binary(programs::browser_cache().as_deref(), std::env::var_os("PATH").as_deref(), browser_build.filter(|b| is_single_component(b)))
}

struct BrowserGuard {
    child: Child,
    profile_dir: PathBuf,
}

impl Drop for BrowserGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

fn parse_ws_port_from_line(line: &str) -> Option<u16> {
    let idx = line.find("ws://127.0.0.1:")?;
    let rest = &line[idx + "ws://127.0.0.1:".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().ok().filter(|&p| p > 0)
}

/// `extra`: more switches, as a test's own name for a host (`--host-resolver-rules`).
fn spawn_headless_chromium(bin: &Path, extra: &[&str]) -> Result<(BrowserGuard, u16), String> {
    let seq = CDP_PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let profile_dir = std::env::temp_dir().join(format!("fleet-cdp-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&profile_dir).map_err(|e| format!("create cdp profile dir: {e}"))?;
    let mut cmd = Command::new(bin);
    cmd.args([
        "--headless",
        "--disable-gpu",
        "--no-sandbox",
        "--disable-dev-shm-usage",
        "--disable-background-networking",
        "--no-first-run",
        "--remote-debugging-port=0",
    ])
    .args(extra)
    .arg(format!("--user-data-dir={}", profile_dir.display()))
    .arg("about:blank")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    fleetd_infra::nofile::restore_in_child(&mut cmd);
    fleetd_infra::calmnet::hears_no_network_change(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        let _ = std::fs::remove_dir_all(&profile_dir);
        format!("spawn browser {}: {e}", bin.display())
    })?;
    let stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel::<Option<u16>>();
    if let Some(err_stream) = stderr {
        std::thread::spawn(move || {
            fleetd_infra::dutyio::fold("console-follow-browser", move || {
                let mut found = None;
                let reader = BufReader::new(err_stream);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(p) = parse_ws_port_from_line(&line) {
                        found = Some(p);
                        break;
                    }
                }
                let _ = tx.send(found);
            });
        });
    } else {
        let _ = tx.send(None);
    }
    let guard = BrowserGuard { child, profile_dir: profile_dir.clone() };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut cdp_port = None;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(p)) => {
                cdp_port = Some(p);
                break;
            }
            Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let port_file = profile_dir.join("DevToolsActivePort");
                if let Ok((bytes, _)) = read_no_follow(&port_file, 4096, false) {
                    if let Some(p) = String::from_utf8_lossy(&bytes).lines().next().and_then(|l| l.trim().parse::<u16>().ok()).filter(|&p| p > 0) {
                        cdp_port = Some(p);
                        break;
                    }
                }
            }
        }
    }
    let Some(port) = cdp_port else {
        return Err(format!("headless browser {} did not open a DevTools port within 30s", bin.display()));
    };
    Ok((guard, port))
}

pub(crate) struct CdpClient {
    stream: TcpStream,
    buf: Vec<u8>,
    next_id: u64,
    mask_seq: u32,
    /// Requests that would have written, stopped in the browser. None until `presses::hold_writes` holds them.
    stopped: Option<BTreeMap<String, u64>>,
    /// A request address a test holds back (tests/support/hands.rs `hold`), and the ids the browser paused for it.
    pub(crate) hold: Option<String>,
    pub(crate) paused: Vec<Value>,
}

impl CdpClient {
    pub(crate) fn connect(port: u16, ws_path: &str) -> Result<Self, String> {
        if !is_safe_request_target(ws_path) {
            return Err(format!("invalid CDP websocket path: {ws_path:?}"));
        }
        let mut stream = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(10))
            .map_err(|e| format!("cdp connect 127.0.0.1:{port}: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
        let req = format!(
            "GET {ws_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).map_err(|e| format!("cdp handshake write: {e}"))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > 16384 {
                return Err("cdp handshake response headers too large".into());
            }
            let n = match stream.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("cdp handshake read: {e}")),
            };
            if n == 0 {
                return Err("cdp handshake closed before response".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let status_line = String::from_utf8_lossy(&buf[..head_end]).lines().next().unwrap_or("").to_owned();
        if !status_line.contains(" 101 ") {
            return Err(format!("cdp websocket upgrade refused: {status_line}"));
        }
        buf.drain(..head_end);
        Ok(Self { stream, buf, next_id: 1, mask_seq: 1, stopped: None, hold: None, paused: Vec::new() })
    }

    /// Send one request of its own, outside a `call`: the answer to a browser event is nobody's, as [CdpClient::call]
    /// passes over an id it did not send.
    pub(crate) fn send(&mut self, method: &str, params: Value) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let wire = serde_json::to_string(&json!({"id": id, "method": method, "params": params}))
            .map_err(|e| format!("encode cdp {method}: {e}"))?;
        self.write_frame(0x1, wire.as_bytes())
    }

    pub(crate) fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        self.mask_seq = self.mask_seq.wrapping_add(0x9e37_79b9);
        let mask = self.mask_seq.to_be_bytes();
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).map_err(|e| format!("cdp frame write: {e}"))
    }

    /// Buffer at least `n` bytes in `self.buf` without draining on timeout so partial frames never corrupt framing.
    fn fill_buf_until(&mut self, n: usize, deadline: Instant) -> Result<(), String> {
        let mut tmp = [0u8; 4096];
        while self.buf.len() < n {
            let now = Instant::now();
            if now >= deadline {
                return Err("cdp read timed out".into());
            }
            let _ = self.stream.set_read_timeout(Some(deadline.saturating_duration_since(now).min(Duration::from_secs(5))));
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err("cdp websocket closed".into()),
                Ok(k) => self.buf.extend_from_slice(&tmp[..k]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return Err("cdp read timed out".into());
                    }
                }
                Err(e) => return Err(format!("cdp read: {e}")),
            }
        }
        Ok(())
    }

    pub(crate) fn recv_text(&mut self, deadline: Instant) -> Result<Option<String>, String> {
        let mut msg = Vec::new();
        loop {
            self.fill_buf_until(2, deadline)?;
            let fin = (self.buf[0] & 0x80) != 0;
            let opcode = self.buf[0] & 0x0f;
            let masked = (self.buf[1] & 0x80) != 0;
            let len_code = self.buf[1] & 0x7f;
            let mut off = 2usize;
            let len = if len_code == 126 {
                self.fill_buf_until(off + 2, deadline)?;
                let l = u16::from_be_bytes([self.buf[off], self.buf[off + 1]]) as usize;
                off += 2;
                l
            } else if len_code == 127 {
                self.fill_buf_until(off + 8, deadline)?;
                let v = u64::from_be_bytes([
                    self.buf[off], self.buf[off + 1], self.buf[off + 2], self.buf[off + 3],
                    self.buf[off + 4], self.buf[off + 5], self.buf[off + 6], self.buf[off + 7],
                ]);
                off += 8;
                usize::try_from(v).map_err(|_| "cdp frame length overflow".to_string())?
            } else {
                len_code as usize
            };
            if len > MAX_WS_FRAME || msg.len().saturating_add(len) > MAX_WS_FRAME {
                return Err("cdp frame exceeded 8 MiB bound".into());
            }
            let mask = if masked {
                self.fill_buf_until(off + 4, deadline)?;
                let m = [self.buf[off], self.buf[off + 1], self.buf[off + 2], self.buf[off + 3]];
                off += 4;
                Some(m)
            } else {
                None
            };
            let total = off.checked_add(len).ok_or_else(|| "cdp frame length overflow".to_string())?;
            self.fill_buf_until(total, deadline)?;
            let mut payload = self.buf[off..total].to_vec();
            self.buf.drain(..total);
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
            match opcode {
                0x8 => return Ok(None),
                0x9 => {
                    let _ = self.write_frame(0xA, &payload);
                }
                0xA => {}
                0x0 | 0x1 => {
                    msg.extend_from_slice(&payload);
                    if fin {
                        let s = String::from_utf8(msg).map_err(|e| format!("cdp non-utf8 text: {e}"))?;
                        return Ok(Some(s));
                    }
                }
                _ => {}
            }
        }
    }

    fn call<F>(&mut self, method: &str, params: Value, timeout: Duration, on_event: &mut F) -> Result<Value, String>
    where
        F: FnMut(&Value),
    {
        let id = self.next_id;
        self.next_id += 1;
        let wire = serde_json::to_string(&json!({"id": id, "method": method, "params": params}))
            .map_err(|e| format!("encode cdp {method}: {e}"))?;
        self.write_frame(0x1, wire.as_bytes())?;
        let deadline = Instant::now() + timeout;
        while let Some(text) = self.recv_text(deadline)? {
            let val: Value = serde_json::from_str(&text).map_err(|e| format!("decode cdp response: {e}"))?;
            self.answer_held(&val)?;
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = val.get("error") {
                    return Err(format!("cdp {method} error: {err}"));
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
            if val.get("method").is_some() {
                on_event(&val);
            }
        }
        Err(format!("cdp closed while awaiting {method}"))
    }
}

fn cdp_page_ws_path(cdp_port: u16) -> Result<String, String> {
    let parse_url = |v: &Value| -> Option<String> {
        let raw = v.get("webSocketDebuggerUrl").and_then(Value::as_str)?;
        let idx = raw.find("/devtools/")?;
        Some(raw[idx..].to_string())
    };
    if let Ok((st, body)) = http_request_local(cdp_port, "GET", "/json/list") {
        if (200..300).contains(&st) {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&body) {
                if let Some(ws) = arr
                    .iter()
                    .find(|v| v.get("type").and_then(Value::as_str) == Some("page"))
                    .and_then(parse_url)
                {
                    return Ok(ws);
                }
            }
        }
    }
    let (mut st, mut body) = http_request_local(cdp_port, "PUT", "/json/new?about:blank")?;
    if st == 405 {
        (st, body) = http_request_local(cdp_port, "GET", "/json/new?about:blank")?;
    }
    if !(200..300).contains(&st) {
        return Err(format!("cdp /json/new returned HTTP {st}"));
    }
    let val: Value = serde_json::from_str(&body).map_err(|e| format!("cdp /json/new invalid JSON: {e}"))?;
    parse_url(&val).ok_or_else(|| "cdp target missing webSocketDebuggerUrl".into())
}

fn width_label_and_height(w: u32) -> (&'static str, u32) {
    if w >= 1280 {
        ("desktop", 900)
    } else if w >= 768 {
        ("compact", 768)
    } else {
        ("phone", 844)
    }
}

#[derive(Default)]
struct CdpPageState {
    status: u64,
    page_errors: u64,
    console_errors: u64,
    failed_requests: u64,
    loaded: bool,
}

impl CdpPageState {
    fn observe(&mut self, ev: &Value) {
        let method = ev.get("method").and_then(Value::as_str).unwrap_or("");
        let params = ev.get("params");
        match method {
            "Page.loadEventFired" => self.loaded = true,
            "Network.responseReceived" => {
                let rtype = params.and_then(|p| p.get("type")).and_then(Value::as_str).unwrap_or("");
                if rtype == "Document" {
                    if let Some(st) = params.and_then(|p| p.get("response")).and_then(|r| r.get("status")).and_then(Value::as_u64) {
                        self.status = st;
                        self.loaded = false;
                    }
                }
            }
            "Runtime.exceptionThrown" => self.page_errors += 1,
            "Runtime.consoleAPICalled" => {
                if params.and_then(|p| p.get("type")).and_then(Value::as_str) == Some("error") {
                    self.console_errors += 1;
                }
            }
            "Network.loadingFailed"
                if params.and_then(|p| p.get("canceled")).and_then(Value::as_bool) != Some(true) =>
            {
                self.failed_requests += 1;
            }
            _ => {}
        }
    }
}

/// Production CDP bound for Page.navigate and the following load wait.
const OPEN_PAGE_CDP_TIMEOUT: Duration = Duration::from_secs(30);

/// Open `url` and wait for its load event; what the page did on the way.
fn open_page(cdp: &mut CdpClient, url: &str) -> Result<CdpPageState, String> {
    open_page_with_timeout(cdp, url, OPEN_PAGE_CDP_TIMEOUT)
}

/// As [`open_page`], with an injectable CDP bound so a unit tooth need not wait 30 s.
fn open_page_with_timeout(cdp: &mut CdpClient, url: &str, timeout: Duration) -> Result<CdpPageState, String> {
    let mut st = CdpPageState::default();
    let mut nav = cdp.call("Page.navigate", json!({"url": url}), timeout, &mut |ev| st.observe(ev));
    // A CDP timeout leaves next_id already incremented; a late reply to the first id is ignored.
    // fill_buf_until keeps any partial frame. Retry once unless the redirect path already completed.
    if matches!(&nav, Err(e) if e.contains("cdp read timed out")) && !(st.status != 0 && st.loaded) {
        st = CdpPageState::default();
        nav = cdp.call("Page.navigate", json!({"url": url}), timeout, &mut |ev| st.observe(ev));
    }
    // The browser says at once when a page gets no answer. Otherwise a load event before the answer is the prior page's.
    let answered = match nav {
        Ok(got) => {
            // Any loadEventFired queued before Page.navigate committed belonged to a prior page.
            st.loaded = false;
            got.get("errorText").is_none()
        }
        Err(_) if st.status != 0 && st.loaded => {
            // A page that immediately redirects via location.replace can supersede Page.navigate's reply in Chromium
            // while still delivering the new document's response and loadEventFired.
            return Ok(st);
        }
        Err(e) => return Err(format!("{e} (Page.navigate {url})")),
    };
    let deadline = Instant::now() + timeout;
    while !st.loaded && Instant::now() < deadline {
        match cdp.recv_text(deadline) {
            Ok(Some(text)) => {
                if let Some(ev) = serde_json::from_str::<Value>(&text).ok().filter(|ev| ev.get("method").is_some()) {
                    cdp.answer_held(&ev)?;
                    st.observe(&ev);
                    st.loaded &= st.status != 0 || !answered;
                }
            }
            Ok(None) => return Err(format!("cdp closed waiting for page load ({url})")),
            Err(_) => break,
        }
    }
    Ok(st)
}

/// What a major finding on an Experimental page is called: it is kept and counted, and fails nothing.
const EXPERIMENTAL_FINDING: &str = "experimental";
/// The one rule that holds on Experimental pages too: a page's JSON never answers without a session.
const SESSION_RULE: &str = "json-session";

/// Gate 8 grades the pages the menu lists outside Experimental (goal.rs `GATES`, navplan.rs `ROWS`). A major found on a page
/// under Experimental becomes an `EXPERIMENTAL_FINDING`. True when no major is left.
fn grade(findings: &mut [Value]) -> bool {
    let under = |f: &Value| crate::registry::PAGES.iter().any(|p| f["page"] == p.path && p.group() == crate::navplan::EXPERIMENTAL);
    for f in findings.iter_mut().filter(|f| f["severity"] == "major" && f["rule"] != SESSION_RULE && under(f)) {
        f["severity"] = EXPERIMENTAL_FINDING.into();
    }
    !findings.iter().any(|f| f["severity"] == "major")
}

fn cdp_walk_pages(
    cdp_port: u16,
    console_port: u16,
    widths: &[u32],
    engine: &str,
    pages: &[&crate::registry::Page],
    findings: &mut Vec<Value>,
) -> Result<Value, String> {
    let ws_path = cdp_page_ws_path(cdp_port)?;
    let mut cdp = CdpClient::connect(cdp_port, &ws_path)?;
    let mut noop = |_: &Value| {};
    cdp.call("Page.enable", json!({}), Duration::from_secs(10), &mut noop)?;
    cdp.call("Runtime.enable", json!({}), Duration::from_secs(10), &mut noop)?;
    cdp.call("Network.enable", json!({}), Duration::from_secs(10), &mut noop)?;
    cdp.call(
        "Network.setExtraHTTPHeaders",
        json!({"headers": {crate::http::WALK_HEADER: "1"}}),
        Duration::from_secs(10),
        &mut noop,
    )?;

    let mut rows: Vec<Value> = Vec::with_capacity(widths.len() * pages.len());
    let before = findings.len();
    for &w in widths {
        let (label, height) = width_label_and_height(w);
        cdp.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": w, "height": height, "deviceScaleFactor": 1, "mobile": w < 768}),
            Duration::from_secs(10),
            &mut noop,
        )?;
        for page in pages {
            let url = format!("http://127.0.0.1:{console_port}{}", page.path);
            let started = Instant::now();
            let mut st = open_page(&mut cdp, &url)?;
            let eval_res = cdp.call(
                "Runtime.evaluate",
                json!({"expression": CDP_EVAL_JS, "returnByValue": true}),
                Duration::from_secs(10),
                &mut |ev| st.observe(ev),
            )?;
            let metrics = eval_res.get("result").and_then(|r| r.get("value")).and_then(Value::as_object);
            let scroll_width = metrics.and_then(|m| m.get("scroll_width")).and_then(Value::as_u64).unwrap_or(0);
            let inner_width = metrics.and_then(|m| m.get("inner_width")).and_then(Value::as_u64).unwrap_or(u64::from(w));
            let overflow = metrics.and_then(|m| m.get("overflow")).and_then(Value::as_bool).unwrap_or(false);
            let split_words = metrics.and_then(|m| m.get("split_words")).and_then(Value::as_u64).unwrap_or(0);
            let scroll_clip = metrics.and_then(|m| m.get("scroll_clip")).and_then(Value::as_u64).unwrap_or(0);
            let out_of_box = metrics.and_then(|m| m.get("out_of_box")).and_then(Value::as_u64).unwrap_or(0);
            let overlaps = metrics.and_then(|m| m.get("overlaps")).and_then(Value::as_u64).unwrap_or(0);
            let body_len = metrics.and_then(|m| m.get("body_len")).and_then(Value::as_u64).unwrap_or(0);
            let styled = metrics.and_then(|m| m.get("styled")).and_then(Value::as_bool).unwrap_or(false);
            let ms = started.elapsed().as_millis() as u64;
            let (status, page_errors, console_errors, failed_requests) = (st.status, st.page_errors, st.console_errors, st.failed_requests);

            if status != 200 {
                findings.push(json!({"rule": "browser-status", "severity": "major", "page": page.path, "width": w, "why": format!("{label} ({w}px) HTTP {status}")}));
            }
            if page_errors > 0 {
                findings.push(json!({"rule": "browser-script-error", "severity": "major", "page": page.path, "width": w, "why": format!("{label} ({w}px) {page_errors} script error(s)")}));
            }
            if body_len == 0 {
                findings.push(json!({"rule": "browser-empty", "severity": "major", "page": page.path, "width": w, "why": format!("{label} ({w}px) empty body")}));
            }
            if !styled {
                findings.push(json!({"rule": "browser-unstyled", "severity": "major", "page": page.path, "width": w, "why": format!("{label} ({w}px) unstyled")}));
            }
            if overflow {
                let sev = if w >= 768 { "major" } else { "minor" };
                findings.push(json!({"rule": "browser-overflow", "severity": sev, "page": page.path, "width": w, "why": format!("{label} ({w}px) scrollWidth {scroll_width} > innerWidth {inner_width}")}));
            }
            // Width asked must equal width got on EVERY row (meta 543508695916). A page laid out at a
            // different width than asked (zoomed browser, missing viewport meta tag) makes every other
            // measurement on that row meaningless, so it is red at every width, not just wide ones.
            if inner_width != u64::from(w) {
                findings.push(json!({"rule": "browser-width-mismatch", "severity": "major", "page": page.path, "width": w, "inner_width": inner_width, "why": format!("{label} ({w}px) laid out at innerWidth {inner_width}, not the requested width")}));
            }
            if split_words > 0 {
                let sev = if w >= 768 { "major" } else { "minor" };
                findings.push(json!({"rule": "browser-split-word", "severity": sev, "page": page.path, "width": w, "split_words": split_words, "why": format!("{label} ({w}px) {split_words} word(s) split across lines")}));
            }
            if scroll_clip > 0 {
                findings.push(json!({"rule": "browser-scroll-clip", "severity": "major", "page": page.path, "width": w, "scroll_clip": scroll_clip, "why": format!("{label} ({w}px) {scroll_clip} .scroll box(es) hide horizontal overflow")}));
            }
            if out_of_box > 0 {
                findings.push(json!({"rule": "browser-out-of-box", "severity": "major", "page": page.path, "width": w, "out_of_box": out_of_box, "why": format!("{label} ({w}px) {out_of_box} element(s) extend outside viewport")}));
            }
            if overlaps > 0 {
                findings.push(json!({"rule": "browser-overlap", "severity": "major", "page": page.path, "width": w, "overlaps": overlaps, "why": format!("{label} ({w}px) {overlaps} overlapping sibling cell(s)")}));
            }
            if console_errors > 0 {
                findings.push(json!({"rule": "browser-console-error", "severity": "minor", "page": page.path, "width": w, "why": format!("{label} ({w}px) {console_errors} console error(s)")}));
            }
            if failed_requests > 0 {
                findings.push(json!({"rule": "browser-failed-request", "severity": "minor", "page": page.path, "width": w, "why": format!("{label} ({w}px) {failed_requests} failed request(s)")}));
            }

            rows.push(json!({
                "page": page.key,
                "width": label,
                "width_px": w,
                "status": status,
                "styled": styled,
                "body_len": body_len,
                "overflow": overflow,
                "split_words": split_words,
                "scroll_clip": scroll_clip,
                "out_of_box": out_of_box,
                "overlaps": overlaps,
                "scroll_width": scroll_width,
                "inner_width": inner_width,
                "page_errors": page_errors,
                "console_errors": console_errors,
                "failed_requests": failed_requests,
                "ms": ms,
            }));
        }
    }
    Ok(json!({
        "ok": grade(&mut findings[before..]),
        "engine": engine,
        "pages": pages.len(),
        "widths": widths,
        "rows": rows,
    }))
}

/// Loopback console walk with optional headless Chromium CDP browser leg (`detail.walked.browser`).
pub fn walk_local_with_browser(
    port: u16,
    release: &str,
    out_dir: &Path,
    check_links: bool,
    browser_opts: Option<&BrowserWalkOpts>,
) -> Result<Value, String> {
    let mut findings: Vec<Value> = Vec::new();
    let mut links: BTreeMap<String, &str> = BTreeMap::new();
    for (idx, page) in crate::registry::PAGES.iter().enumerate() {
        match http_get_local(port, page.path) {
            Ok((200, html)) => {
                let has_main = html.split("<main").nth(1).and_then(|s| s.split_once('>')).and_then(|(_, a)| a.split("</main>").next()).is_some_and(|m| !m.trim().is_empty());
                if !has_main { findings.push(json!({"rule": "empty-main", "severity": "major", "page": page.path, "why": "rendered empty or missing <main>"})); }
                for href in extract_internal_links(&html, page.path) {
                    if links.len() < 512 { links.entry(href).or_insert(page.path); }
                }
            }
            Ok((302 | 303, _)) => {
                // Deliberate console redirect (e.g. /roster and /team redirecting to /seats).
            }
            Ok((st, _)) => findings.push(json!({"rule": "http-status", "severity": "major", "page": page.path, "why": format!("GET {} returned HTTP {st}", page.path)})),
            Err(why) if idx == 0 => return Err(format!("console unreachable on 127.0.0.1:{port}: {why}")),
            Err(why) => findings.push(json!({"rule": "http-status", "severity": "major", "page": page.path, "why": why})),
        }
        let jurl = if page.path == "/" { "/?format=json".to_owned() } else { format!("{}?format=json", page.path) };
        // The walk has no session, so it checks the door itself: every page's JSON asks for one, but for the probes' own.
        match http_get_local(port, &jurl) {
            Ok((401, _)) if page.key != crate::signed::PROBE => {}
            Ok((200, body)) if page.key == crate::signed::PROBE => if let Err(e) = serde_json::from_str::<Value>(&body) {
                findings.push(json!({"rule": "json-envelope", "severity": "major", "page": page.path, "why": format!("invalid JSON: {e}")}));
            },
            Ok((st, _)) => findings.push(json!({"rule": SESSION_RULE, "severity": "major", "page": page.path, "why": format!("GET {jurl} without a session returned HTTP {st}")})),
            Err(why) => findings.push(json!({"rule": "json-envelope", "severity": "major", "page": page.path, "why": why})),
        }
    }
    if check_links {
        for (href, from_page) in &links {
            if crate::registry::PAGES.iter().any(|p| p.path == href.as_str()) { continue; }
            match http_get_local_full(port, href) {
                Ok((200, _, _)) => {}
                // A deliberate console redirect (e.g. /team?project=* → /seats?…): the link is alive
                // when its target serves. Follow one hop only — a redirect to a dead page still counts.
                Ok((302 | 303, loc, _)) => match loc.as_deref().and_then(redirect_target).map(|t| http_get_local(port, &t)) {
                    Some(Ok((200, _))) => {}
                    Some(Ok((st, _))) => findings.push(json!({"rule": "dead-link", "severity": "minor", "page": from_page, "href": href, "why": format!("GET {href} redirected to a page that returned HTTP {st}")})),
                    Some(Err(why)) => findings.push(json!({"rule": "dead-link", "severity": "minor", "page": from_page, "href": href, "why": why})),
                    None => findings.push(json!({"rule": "dead-link", "severity": "minor", "page": from_page, "href": href, "why": format!("GET {href} returned a redirect with no followable Location")})),
                },
                Ok((st, _, _)) => findings.push(json!({"rule": "dead-link", "severity": "minor", "page": from_page, "href": href, "why": format!("GET {href} returned HTTP {st}")})),
                Err(why) => findings.push(json!({"rule": "dead-link", "severity": "minor", "page": from_page, "href": href, "why": why})),
            }
        }
    }
    let browser_val = if let Some(opts) = browser_opts {
        let widths = if opts.widths.is_empty() { vec![1440, 1024, 390] } else { opts.widths.clone() };
        let (bin, engine) = find_browser_binary(opts.browser_build.as_deref())
            .ok_or_else(|| format!("no headless browser binary found for build {:?}", opts.browser_build))?;
        let (_guard, cdp_port) = spawn_headless_chromium(&bin, &[])?;
        let pages: Vec<&crate::registry::Page> = crate::registry::PAGES.iter().collect();
        let mut walked = cdp_walk_pages(cdp_port, port, &widths, &engine, &pages, &mut findings)?;
        let paths: Vec<&str> = pages.iter().map(|p| p.path).collect();
        walked["presses"] = presses::press_pages(spawn_headless_chromium(&bin, &[]), port, widths.iter().copied().max().unwrap_or(1440), &paths, presses::Bound::default(), &mut findings);
        Some(walked)
    } else {
        None
    };
    grade(&mut findings);
    let at = fleetd_infra::time::UtcTimestamp::now().map_or_else(|| "1970-01-01T00:00:00Z".into(), fleetd_infra::time::UtcTimestamp::format_utc_seconds);
    let mut walked = json!({ "release": release, "pages": crate::registry::PAGES.len(), "links": links.len(), "links_checked": check_links, "at": at });
    if let Some(b) = browser_val {
        if let Some(obj) = walked.as_object_mut() {
            obj.insert("browser".into(), b);
        }
    }
    let doc = json!({
        "findings": findings,
        "detail": { "by": "fleetd.console_walk", "findings": findings, "walked": walked }
    });
    std::fs::create_dir_all(out_dir).map_err(|e| format!("create walk out dir {}: {e}", out_dir.display()))?;
    let mut text = fleetd_infra::pyjson::dumps_value(&doc, Some(1), false);
    text.push('\n');
    replace_atomic(&out_dir.join("walk.json"), text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| format!("write walk.json: {e}"))?;
    Ok(doc)
}

mod presses;

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/hands.rs"]
pub mod hands;

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "fleet-cf-harden-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn current_front_chain_resolves_live_release_and_home_repo() {
        let root = Scratch::new("current-front-chain");
        let estate = root.path().join("estate");
        let sha = "a".repeat(40);
        let current_rel = estate.join("runtime/releases").join(&sha);
        std::fs::create_dir_all(&current_rel).unwrap();
        std::fs::write(
            current_rel.join("artifact-manifest.json"),
            json!({"home_repo": "/srv/current-repo"}).to_string(),
        )
        .unwrap();
        symlink(format!("releases/{sha}"), estate.join("runtime/live")).unwrap();
        symlink("runtime/live", estate.join("front")).unwrap();

        assert_eq!(live_release(&estate).as_deref(), Some(sha.as_str()));
        assert_eq!(
            live_release_dir(&estate),
            Some(std::fs::canonicalize(&current_rel).unwrap())
        );
        assert_eq!(home_repo(&estate, &sha).as_deref(), Some("/srv/current-repo"));

        let prior_rel = estate.join("releases").join(&sha);
        std::fs::create_dir_all(&prior_rel).unwrap();
        std::fs::write(
            prior_rel.join("artifact-manifest.json"),
            json!({"home_repo": "/srv/stale-prior-repo"}).to_string(),
        )
        .unwrap();
        assert_eq!(live_release(&estate).as_deref(), Some(sha.as_str()));
        assert_eq!(home_repo(&estate, &sha).as_deref(), Some("/srv/current-repo"));

        std::fs::remove_file(estate.join("front")).unwrap();
        symlink("runtime/live", estate.join("current")).unwrap();
        assert_eq!(live_release(&estate).as_deref(), Some(sha.as_str()));
        std::fs::remove_file(estate.join("current")).unwrap();
        assert_eq!(live_release(&estate).as_deref(), Some(sha.as_str()));

        // The channel folder renamed, the old name left as a link beside it: the release still reads.
        let repo = home_repo(&estate, &sha);
        let channel = live_release_dir(&estate).unwrap().ancestors().nth(2).unwrap().to_path_buf();
        let moved = channel.with_file_name("renamed");
        std::fs::rename(&channel, &moved).unwrap();
        symlink("renamed", &channel).unwrap();
        assert_eq!(live_release(&estate).as_deref(), Some(sha.as_str()), "a linked channel folder inside the estate");
        assert_eq!(home_repo(&estate, &sha), repo);
    }

    #[test]
    fn current_live_release_and_home_repo_reject_symlink_escapes() {
        let root = Scratch::new("current-escape");
        let estate = root.path().join("estate");
        let outside = root.path().join("outside");
        let outside_rel = outside.join("releases/secret-sha");
        std::fs::create_dir_all(estate.join("runtime/releases")).unwrap();
        std::fs::create_dir_all(&outside_rel).unwrap();
        std::fs::write(
            outside_rel.join("artifact-manifest.json"),
            json!({"home_repo": "/srv/outside-secret"}).to_string(),
        )
        .unwrap();

        symlink(&outside_rel, estate.join("runtime/releases/escape-link")).unwrap();
        symlink("releases/escape-link", estate.join("runtime/live")).unwrap();
        symlink("runtime/live", estate.join("front")).unwrap();
        assert_eq!(live_release(&estate), None, "current symlink escape via front must be rejected");
        assert_eq!(home_repo(&estate, "escape-link"), None, "current symlink escape in home_repo must be rejected");

        std::fs::remove_file(estate.join("runtime/live")).unwrap();
        symlink(&outside_rel, estate.join("runtime/live")).unwrap();
        assert_eq!(live_release(&estate), None, "runtime/live pointing outside estate must be rejected");

        std::fs::remove_file(estate.join("runtime/live")).unwrap();
        symlink("releases", estate.join("runtime/live")).unwrap();
        assert_eq!(live_release(&estate), None, "runtime/live pointing to releases parent dir must be rejected");

        let estate2 = root.path().join("estate2");
        std::fs::create_dir_all(&estate2).unwrap();
        symlink(&outside, estate2.join("runtime")).unwrap();
        symlink("runtime/releases/secret-sha", estate2.join("front")).unwrap();
        assert_eq!(live_release(&estate2), None, "symlinked estate/runtime escaping estate must be rejected");
        assert_eq!(home_repo(&estate2, "secret-sha"), None, "home_repo must reject symlinked estate/runtime");
    }

    #[test]
    fn home_repo_rejects_path_traversal_absolute_and_symlink_escape() {
        let root = Scratch::new("home-repo");
        let estate = root.path().join("estate");
        let good = estate.join("releases/good-sha");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            good.join("artifact-manifest.json"),
            json!({"home_repo": "/srv/good-repo"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            outside.join("artifact-manifest.json"),
            json!({"home_repo": "/srv/outside-secret"}).to_string(),
        )
        .unwrap();
        symlink(&outside, estate.join("releases/escape-link")).unwrap();

        assert_eq!(home_repo(&estate, "good-sha").as_deref(), Some("/srv/good-repo"));
        let outside_str = outside.to_string_lossy();
        assert_eq!(
            home_repo(&estate, &outside_str),
            None,
            "absolute live release path must be rejected"
        );
        assert_eq!(
            home_repo(&estate, "../../outside"),
            None,
            "relative path traversal in live release must be rejected"
        );
        assert_eq!(
            home_repo(&estate, "escape-link"),
            None,
            "symlink escaping estate/releases must be rejected"
        );
        assert_eq!(home_repo(&estate, ""), None);
        assert_eq!(home_repo(&estate, "."), None);
        assert_eq!(home_repo(&estate, ".."), None);
    }

    #[test]
    fn home_repo_rejects_oversized_manifest_json() {
        let root = Scratch::new("oom-json");
        let estate = root.path().join("estate");
        let rel = estate.join("releases/big-sha");
        std::fs::create_dir_all(&rel).unwrap();
        let mut big = Vec::with_capacity((4 << 20) + 128);
        big.extend_from_slice(br#"{"home_repo":"/srv/big","#);
        big.extend_from_slice(br#""pad":""#);
        big.resize((4 << 20) + 64, b'a');
        big.extend_from_slice(br#""}"#);
        std::fs::write(rel.join("artifact-manifest.json"), big).unwrap();

        assert_eq!(
            home_repo(&estate, "big-sha"),
            None,
            "manifest exceeding 4 MiB bound must be rejected rather than read unbounded"
        );
    }

    #[test]
    fn run_walk_rejects_fifo_without_blocking() {
        let root = Scratch::new("fifo-walk");
        let fifo = root.path().join("walk.log");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        let argv = vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()];
        let (tx, rx) = mpsc::channel();
        let fifo_bg = fifo.clone();
        let dir_bg = root.path().to_path_buf();
        let argv_bg = argv.clone();
        let handle = std::thread::spawn(move || {
            let res = run_walk(&argv_bg, &fifo_bg, &dir_bg, &dir_bg, 5);
            let _ = tx.send(res);
        });

        let res = match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(res) => res,
            Err(_) => {
                // Unblock an unpatched blocking FIFO open so the worker thread exits cleanly.
                let _unblock = open_no_follow(&fifo, std::fs::OpenOptions::new().read(true), true);
                let _ = handle.join();
                panic!("run_walk blocked indefinitely opening FIFO log without O_NONBLOCK");
            }
        };
        handle.join().unwrap();
        assert_eq!(res, None, "run_walk must reject a FIFO with no reader");

        // Even with a live reader attached, a FIFO is not a regular file and must be rejected.
        let _reader = open_no_follow(&fifo, std::fs::OpenOptions::new().read(true), true).unwrap();
        let with_reader = run_walk(&argv, &fifo, root.path(), root.path(), 5);
        assert_eq!(
            with_reader, None,
            "run_walk must reject a non-regular FIFO log even when a reader is open"
        );
    }

    #[test]
    fn extract_internal_links_rejects_crlf_and_mixed_case_schemes() {
        let html = concat!(
            r#"<a href="/ok HTTP/1.1"#, "\r\n", r#"X-Injected: 1">smuggle</a>"#,
            r#"<a href="/bare"#, "\n", r#"X-Injected: 2">lf</a>"#,
            r#"<a href="JavaScript:alert(1)">js</a>"#,
            r#"<a href="HTTP://evil.invalid/x">http</a>"#,
            r#"<a href="DATA:text/html,x">data</a>"#,
            r#"<a href=" //evil.invalid/y">proto-space</a>"#,
            r#"<a href="/chat?room=a:b">good-colon</a>"#,
            r#"<a href="?tab=all">good-query</a>"#,
            r#"<a href="/health#top">good-frag</a>"#,
        );
        let links = extract_internal_links(html, "/health");
        assert_eq!(
            links,
            vec![
                "/chat?room=a:b".to_string(),
                "/health?tab=all".to_string(),
                "/health".to_string(),
            ],
            "unexpected extracted links: {links:?}"
        );
    }

    #[test]
    fn redirect_target_accepts_loopback_paths_and_refuses_off_origin() {
        assert_eq!(redirect_target("/seats?group=project&project=fleet-main"), Some("/seats?group=project&project=fleet-main".into()));
        assert_eq!(redirect_target("http://127.0.0.1:7433/seats?x=1#frag"), Some("/seats?x=1".into()));
        assert_eq!(redirect_target("https://console.example.localhost:7433/seats"), Some("/seats".into()));
        assert_eq!(redirect_target("http://localhost:7433/seats"), Some("/seats".into()));
        assert_eq!(redirect_target("https://evil.invalid/x"), None);
        assert_eq!(redirect_target("//evil.invalid/x"), None);
        assert_eq!(redirect_target("/bare\r\nX-Injected: 1"), None);
        assert_eq!(redirect_target("relative/path"), None);
    }

    #[test]
    fn http_get_local_rejects_crlf_smuggling_and_non_origin_targets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = [0u8; 1024];
            let n = conn.read(&mut buf).unwrap_or(0);
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });

        let smuggle = http_get_local(port, "/ok HTTP/1.1\r\nX-Injected: 1\r\n\r\nGET /pwn");
        let rejected = smuggle.is_err();
        if rejected {
            // Wake and terminate the single-accept test listener cleanly.
            let _ = TcpStream::connect(("127.0.0.1", port));
        }
        let received = server.join().unwrap();
        assert!(
            rejected,
            "http_get_local must refuse CRLF/whitespace request targets: {smuggle:?}"
        );
        assert!(
            !received.contains("X-Injected"),
            "smuggled header reached local listener: {received:?}"
        );
        assert!(
            http_get_local(port, "//evil.invalid/x").is_err(),
            "protocol-relative target must be refused"
        );
        assert!(
            http_get_local(port, "relative/path").is_err(),
            "non-origin target must be refused"
        );
    }

    #[test]
    fn write_gate_receipt_preserves_same_release_browser_receipt_on_http_only_walk() {
        let root = Scratch::new("preserve-browser-same");
        let tree = root.path().join("tree");
        let store = root.path().join("store");
        let receipt_path = root.path().join("console-pass.json");
        std::fs::create_dir_all(&tree).unwrap();
        let live = "a".repeat(40);
        let browser_receipt = json!({
            "agent": {"date": "12-14", "findings": 1, "majors_open": 0},
            "detail": {
                "by": "headless-chrome-walk",
                "findings": [{"rule": "minor-note", "severity": "minor", "page": "/health"}],
                "walked": {
                    "release": live,
                    "pages": 36,
                    "at": "2026-12-14T11:00:00Z",
                    "browser": {
                        "ok": true,
                        "widths": {
                            "1440": {"ok": true},
                            "1024": {"ok": true},
                            "390": {"ok": true}
                        }
                    }
                }
            }
        });
        let original_bytes = serde_json::to_string_pretty(&browser_receipt).unwrap();
        std::fs::write(&receipt_path, &original_bytes).unwrap();

        let http_only_doc = json!({
            "findings": [{"rule": "http-status", "severity": "major", "page": "/"}],
            "detail": {
                "by": "fleetd.console_walk",
                "findings": [{"rule": "http-status", "severity": "major", "page": "/"}],
                "walked": {
                    "release": live,
                    "pages": 36,
                    "links": 0,
                    "links_checked": true,
                    "at": "2026-12-14T12:00:00Z"
                }
            }
        });
        let mut mirrored = 0usize;
        write_gate_receipt(&tree, &receipt_path, &http_only_doc, &live, Some(&store), |_, _| {
            mirrored += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(mirrored, 0, "HTTP-only walk must not clobber durable store when same-release browser receipt exists");
        assert_eq!(
            std::fs::read_to_string(&receipt_path).unwrap(),
            original_bytes,
            "same-release browser receipt must remain untouched (browser, majors_open, findings preserved)"
        );

        // Non-object browser values (null / string) also must not clobber the browser receipt.
        let skipped_browser_doc = json!({
            "findings": [],
            "detail": {
                "by": "fleetd.console_walk",
                "findings": [],
                "walked": {
                    "release": live,
                    "browser": "skipped",
                    "at": "2026-12-14T12:05:00Z"
                }
            }
        });
        write_gate_receipt(&tree, &receipt_path, &skipped_browser_doc, &live, Some(&store), |_, _| {
            mirrored += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(mirrored, 0);
        assert_eq!(std::fs::read_to_string(&receipt_path).unwrap(), original_bytes);
    }

    #[test]
    fn write_gate_receipt_replaces_older_release_browser_receipt_on_new_release_http_walk() {
        let root = Scratch::new("replace-browser-new-rel");
        let tree = root.path().join("tree");
        let store = root.path().join("store");
        let receipt_path = root.path().join("console-pass.json");
        std::fs::create_dir_all(&tree).unwrap();
        let old_sha = "a".repeat(40);
        let new_sha = "b".repeat(40);
        let old_browser_receipt = json!({
            "agent": {"date": "12-13", "findings": 0, "majors_open": 0},
            "owner": {"date": "12-13", "notes": "owner note kept across release"},
            "detail": {
                "by": "headless-chrome-walk",
                "findings": [],
                "walked": {
                    "release": old_sha,
                    "at": "2026-12-13T23:00:00Z",
                    "browser": {"ok": true, "widths": {"1440": {"ok": true}}}
                }
            }
        });
        std::fs::write(&receipt_path, serde_json::to_string_pretty(&old_browser_receipt).unwrap()).unwrap();

        let new_http_doc = json!({
            "findings": [],
            "detail": {
                "by": "fleetd.console_walk",
                "findings": [],
                "walked": {
                    "release": new_sha,
                    "pages": 36,
                    "links": 10,
                    "links_checked": true,
                    "at": "2026-12-14T12:10:00Z"
                }
            }
        });
        let mut mirrored = 0usize;
        write_gate_receipt(&tree, &receipt_path, &new_http_doc, &new_sha, Some(&store), |_, _| {
            mirrored += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(mirrored, 1, "new release walk must mirror to durable store");
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&receipt_path).unwrap()).unwrap();
        assert_eq!(written["detail"]["walked"]["release"], new_sha);
        assert!(written["detail"]["walked"].get("browser").is_none(), "stale release browser leg must not bleed into new release");
        assert_eq!(written["owner"]["notes"], "owner note kept across release");
    }

    #[test]
    fn write_gate_receipt_updates_same_release_receipt_when_incoming_has_browser() {
        let root = Scratch::new("update-browser-same");
        let tree = root.path().join("tree");
        let store = root.path().join("store");
        let receipt_path = root.path().join("console-pass.json");
        std::fs::create_dir_all(&tree).unwrap();
        let live = "c".repeat(40);
        let first_browser_receipt = json!({
            "agent": {"date": "12-14", "findings": 1, "majors_open": 1},
            "detail": {
                "by": "headless-chrome-walk",
                "findings": [{"rule": "console-error", "severity": "major", "page": "/health"}],
                "walked": {
                    "release": live,
                    "at": "2026-12-14T11:00:00Z",
                    "browser": {"ok": false, "widths": {"1440": {"ok": false}}}
                }
            }
        });
        std::fs::write(&receipt_path, serde_json::to_string_pretty(&first_browser_receipt).unwrap()).unwrap();

        let fresh_browser_doc = json!({
            "findings": [],
            "detail": {
                "by": "headless-chrome-walk-v2",
                "findings": [],
                "walked": {
                    "release": live,
                    "at": "2026-12-14T12:15:00Z",
                    "browser": {
                        "ok": true,
                        "widths": {
                            "1440": {"ok": true},
                            "1024": {"ok": true},
                            "390": {"ok": true}
                        }
                    }
                }
            }
        });
        let mut mirrored = 0usize;
        write_gate_receipt(&tree, &receipt_path, &fresh_browser_doc, &live, Some(&store), |_, _| {
            mirrored += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(mirrored, 1, "browser-verified walk on same release must update durable store");
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&receipt_path).unwrap()).unwrap();
        assert_eq!(written["agent"]["majors_open"], 0);
        assert_eq!(written["detail"]["by"], "headless-chrome-walk-v2");
        assert_eq!(written["detail"]["walked"]["browser"]["ok"], true);
        assert_eq!(written["detail"]["walked"]["at"], "2026-12-14T12:15:00Z");
    }

    #[test]
    fn console_surface_changed_diffs_git_commits_and_fails_closed() {
        assert!(is_console_render_path("rust/crates/fleetd-console/src/registry.rs"));
        assert!(is_console_render_path("rust/crates/fleetd-console/assets/console.css"));
        assert!(is_console_render_path("./rust/crates/fleetd-console/assets/console_chat.js"));
        assert!(is_console_render_path("rust/crates/fleetd-console/Cargo.toml"));
        assert!(!is_console_render_path("rust/crates/fleetd-fab/src/engine.rs"));
        assert!(!is_console_render_path("rust/crates/fleetd-console/tests/suite.rs"));

        let root = Scratch::new("surface-diff");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join("rust/crates/fleetd-console/src")).unwrap();
        std::fs::create_dir_all(repo.join("rust/crates/fleetd-console/assets")).unwrap();
        std::fs::create_dir_all(repo.join("rust/crates/fleetd-fab/src")).unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let commit = |msg: &str| -> String {
            git(&["add", "-A"]);
            git(&["-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-q", "-m", msg]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("rust/crates/fleetd-console/src/registry.rs"), "// r1\n").unwrap();
        std::fs::write(repo.join("rust/crates/fleetd-console/assets/console.css"), "body{}\n").unwrap();
        std::fs::write(repo.join("rust/crates/fleetd-fab/src/engine.rs"), "// e1\n").unwrap();
        let sha_a = commit("A: init");

        std::fs::write(repo.join("rust/crates/fleetd-fab/src/engine.rs"), "// e2\n").unwrap();
        let sha_b = commit("B: non-console");

        std::fs::write(repo.join("rust/crates/fleetd-console/assets/console.css"), "body{margin:0}\n").unwrap();
        let sha_c = commit("C: console css");

        std::fs::write(repo.join("rust/crates/fleetd-console/src/registry.rs"), "// r2\n").unwrap();
        let sha_d = commit("D: registry");

        let repo_s = repo.to_string_lossy();
        assert_eq!(console_surface_changed(&repo_s, &sha_a, &sha_b), Ok(false));
        assert_eq!(console_surface_changed(&repo_s, &sha_a, &sha_c), Ok(true));
        assert_eq!(console_surface_changed(&repo_s, &sha_b, &sha_c), Ok(true));
        assert_eq!(console_surface_changed(&repo_s, &sha_c, &sha_d), Ok(true));

        // Fail-closed on missing commit, bad sha / flag injection, or missing repo.
        let missing = "f".repeat(40);
        assert!(console_surface_changed(&repo_s, &sha_a, &missing).is_err());
        assert!(console_surface_changed(&repo_s, "--all", &sha_b).is_err());
        assert!(console_surface_changed("", &sha_a, &sha_b).is_err());
        assert!(console_surface_changed(&root.path().join("no-such-repo").to_string_lossy(), &sha_a, &sha_b).is_err());
    }

    #[test]
    fn cdp_walk_pages_exchanges_masked_frames_and_records_rows_and_overflow() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            // Connection 1: HTTP GET /json/list
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let body = serde_json::to_string(&json!([{
                    "type": "page",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/T1")
                }])).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
            // Connection 2: WebSocket CDP session
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut hbuf = Vec::new();
            let mut ch = [0u8; 512];
            while !hbuf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = match s.read(&mut ch) {
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("read websocket upgrade headers: {e}"),
                };
                if n == 0 {
                    return;
                }
                hbuf.extend_from_slice(&ch[..n]);
            }
            let _ = s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            );
            let send_ws = |stream: &mut TcpStream, msg: &Value| {
                let bytes = serde_json::to_vec(msg).unwrap();
                let mut frame = vec![0x81u8];
                if bytes.len() < 126 {
                    frame.push(bytes.len() as u8);
                } else {
                    frame.push(126);
                    frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                }
                frame.extend_from_slice(&bytes);
                let _ = stream.write_all(&frame);
            };
            let mut cur_width: u64 = 1440;
            let mut saw_walk_header = false;
            loop {
                let mut hdr = [0u8; 2];
                if s.read_exact(&mut hdr).is_err() {
                    break;
                }
                let masked = (hdr[1] & 0x80) != 0;
                assert!(masked, "RFC 6455 client frames must be masked");
                let mut len = (hdr[1] & 0x7f) as usize;
                if len == 126 {
                    let mut ext = [0u8; 2];
                    s.read_exact(&mut ext).unwrap();
                    len = u16::from_be_bytes(ext) as usize;
                }
                let mut mask = [0u8; 4];
                s.read_exact(&mut mask).unwrap();
                let mut payload = vec![0u8; len];
                s.read_exact(&mut payload).unwrap();
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
                let req: Value = serde_json::from_slice(&payload).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();
                match method {
                    "Network.setExtraHTTPHeaders" => {
                        saw_walk_header = req["params"]["headers"][crate::http::WALK_HEADER] == "1";
                        send_ws(&mut s, &json!({"id": id, "result": {}}));
                    }
                    "Emulation.setDeviceMetricsOverride" => {
                        cur_width = req["params"]["width"].as_u64().unwrap();
                        send_ws(&mut s, &json!({"id": id, "result": {}}));
                    }
                    "Page.navigate" => {
                        send_ws(&mut s, &json!({"method": "Network.responseReceived", "params": {"type": "Document", "response": {"status": 200}}}));
                        send_ws(&mut s, &json!({"id": id, "result": {"frameId": "F1"}}));
                        send_ws(&mut s, &json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.0}}));
                    }
                    "Runtime.evaluate" => {
                        let sw = if cur_width == 1024 { 1071 } else { cur_width };
                        let split = if cur_width == 1024 { 32 } else { 0 };
                        send_ws(&mut s, &json!({
                            "id": id,
                            "result": {"result": {"value": {
                                "scroll_width": sw, "inner_width": cur_width,
                                "overflow": sw > cur_width + 1, "body_len": 420, "styled": true,
                                "split_words": split
                            }}}
                        }));
                    }
                    _ => send_ws(&mut s, &json!({"id": id, "result": {}})),
                }
            }
            assert!(saw_walk_header, "CDP walk must send X-Fleet-Walk header");
        });

        let sample_pages = vec![&crate::registry::PAGES[0]];
        let mut findings = Vec::new();
        let browser = cdp_walk_pages(port, 7433, &[1440, 1024, 390], "chromium_headless_shell-1228", &sample_pages, &mut findings).unwrap();
        server.join().unwrap();

        assert_eq!(browser["engine"], "chromium_headless_shell-1228");
        assert_eq!(browser["widths"], json!([1440, 1024, 390]));
        assert_eq!(browser["ok"], false, "1024px overflow must mark browser.ok false: {browser}");
        let rows = browser["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["width"], "desktop");
        assert_eq!(rows[0]["overflow"], false);
        assert_eq!(rows[1]["width"], "compact");
        assert_eq!(rows[1]["overflow"], true);
        assert_eq!(rows[1]["split_words"], 32);
        assert_eq!(rows[2]["width"], "phone");
        assert_eq!(rows[2]["overflow"], false);
        assert_eq!(rows[2]["split_words"], 0);
        // Width asked == width got on every row (meta 543508695916): a row laid out at a different width
        // than asked is red, and a clean browser must never emit the finding.
        let asked = [1440u64, 1024, 390];
        for (i, w) in asked.iter().enumerate() {
            assert_eq!(rows[i]["inner_width"].as_u64().unwrap(), *w, "row {i} must record the width asked");
        }
        assert!(!findings.iter().any(|f| f["rule"] == "browser-width-mismatch"), "a browser honouring every width must not fire browser-width-mismatch: {findings:?}");
        assert!(findings.iter().any(|f| f["rule"] == "browser-overflow" && f["severity"] == "major" && f["width"] == 1024));
        // The split-word guard's tooth: a word split across lines is its own finding, not just overflow.
        assert!(findings.iter().any(|f| f["rule"] == "browser-split-word" && f["severity"] == "major" && f["width"] == 1024 && f["split_words"] == 32), "split-word finding must fire at 1024px: {findings:?}");
        assert!(!findings.iter().any(|f| f["rule"] == "browser-split-word" && f["width"] != 1024), "no split-word finding at clean widths: {findings:?}");
    }

    /// A fault on an Experimental page is told and counted and fails nothing; the same fault on a page of the main menu fails
    /// the gate, and a page that answers its JSON without a session fails it wherever it is.
    #[test]
    fn a_major_on_an_experimental_page_is_counted_and_not_graded() {
        let fault = |rule: &str, page: &str| json!({"rule": rule, "severity": "major", "page": page, "why": "x"});
        for page in crate::registry::PAGES {
            let mut one = [fault("browser-scroll-clip", page.path)];
            let listed = crate::navplan::ROWS.iter().find(|row| row.label == crate::navplan::EXPERIMENTAL).unwrap().tabs.iter().any(|(key, _)| *key == page.key);
            assert_eq!(grade(&mut one), listed, "{}: graded unless the menu lists it under Experimental", page.path);
        }
        assert!(!grade(&mut [fault(SESSION_RULE, "/map")]), "no page answers without a session");
        assert!(!grade(&mut [fault("http-status", "/not-a-page")]), "a page nobody lists is graded");
        let mut found = [fault("browser-overflow", "/map"), fault("browser-overflow", "/signing")];
        grade(&mut found);
        let receipt = build_receipt(&found, &Map::new(), None, None, "12-22");
        assert_eq!(receipt["agent"], json!({"date": "12-22", "findings": 2, "majors_open": 1, "experimental": 1}));
    }

    #[test]
    fn http_request_local_keepalive_content_length_chunked_and_eof_return_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut held_sockets = Vec::new();
            // 1. Keep-alive with lowercase content-length split across writes (never closed until test ends).
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\nhello");
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(10));
                let _ = s.write_all(b" world");
                let _ = s.flush();
                held_sockets.push(s);
            }
            // 2. Keep-alive with Transfer-Encoding: chunked + extension + trailer (never closed until test ends).
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;ext=1\r\nchunk\r\n3\r\n-ok\r\n0\r\nX-End: 1\r\n\r\n",
                );
                let _ = s.flush();
                held_sockets.push(s);
            }
            // 3. EOF-delimited fallback without Content-Length or Transfer-Encoding.
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\neof-body");
            }
            // Until the test ends, however long: a client that waited for the close would meet its own read timeout, an Err.
            let _ = done_rx.recv();
            drop(held_sockets);
        });

        let (st1, body1) = http_request_local(port, "GET", "/cl").unwrap();
        assert_eq!((st1, body1.as_str()), (200, "hello world"));
        let (st2, body2) = http_request_local(port, "GET", "/chunked").unwrap();
        assert_eq!((st2, body2.as_str()), (200, "chunk-ok"));

        let (st3, body3) = http_request_local(port, "GET", "/eof").unwrap();
        assert_eq!((st3, body3.as_str()), (200, "eof-body"));

        assert!(http_request_local(port, "", "/cl").is_err());
        assert!(http_request_local(port, "GET /x", "/cl").is_err());
        assert!(http_request_local(port, "put", "/cl").is_err());

        let _ = done_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn cdp_page_ws_path_handles_keepalive_and_put_json_new_on_modern_chromium() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut held_sockets = Vec::new();
            let mut methods = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let n = s.read(&mut req).unwrap_or(0);
                let head = String::from_utf8_lossy(&req[..n]);
                let first = head.lines().next().unwrap_or("").to_owned();
                methods.push(first.clone());
                let (status, body) = if first.starts_with("GET /json/list ") {
                    ("200 OK", "[]".to_string())
                } else if first.starts_with("PUT /json/new?about:blank ") {
                    (
                        "200 OK",
                        json!({"webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/PUT1")}).to_string(),
                    )
                } else {
                    ("405 Method Not Allowed", "Using unsafe HTTP verb GET to invoke /json/new. This action supports only PUT verb.".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=UTF-8\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                // Keep socket open just like Chromium's DevTools HTTP/1.1 server ignores Connection: close.
                held_sockets.push(s);
            }
            let _ = done_rx.recv(); // held to the test's end, so an answer proves the client never waited for the close
            drop(held_sockets);
            methods
        });

        let ws = cdp_page_ws_path(port).unwrap();
        let _ = done_tx.send(());
        let methods = server.join().unwrap();

        assert_eq!(ws, "/devtools/page/PUT1");
        assert!(methods[0].starts_with("GET /json/list "), "unexpected req 0: {:?}", methods[0]);
        assert!(methods[1].starts_with("PUT /json/new?about:blank "), "must use PUT for /json/new: {:?}", methods[1]);
    }

    #[test]
    fn cdp_page_ws_path_falls_back_to_get_on_405_and_reports_non_2xx() {
        // Case 1: older Chromium returning 405 to PUT /json/new falls back cleanly to GET.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let n = s.read(&mut req).unwrap_or(0);
                let first = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or("").to_owned();
                let (status, body) = if first.starts_with("GET /json/list ") {
                    ("200 OK", "[]".to_string())
                } else if first.starts_with("PUT /json/new?about:blank ") {
                    ("405 Method Not Allowed", "PUT unsupported".to_string())
                } else {
                    (
                        "200 OK",
                        json!({"webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/GET1")}).to_string(),
                    )
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                held.push(s);
            }
            let _ = done_rx.recv(); // held to the test's end, so an answer proves the client never waited for the close
            drop(held);
        });
        let ws = cdp_page_ws_path(port).unwrap();
        assert_eq!(ws, "/devtools/page/GET1");
        let _ = done_tx.send(());
        server.join().unwrap();

        // Case 2: non-2xx on /json/new surfaces clear HTTP status error immediately.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let (done_tx2, done_rx2) = mpsc::channel::<()>();
        let server2 = std::thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener2.accept().unwrap();
                let mut req = [0u8; 1024];
                let n = s.read(&mut req).unwrap_or(0);
                let first = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or("").to_owned();
                let (status, body) = if first.starts_with("GET /json/list ") {
                    ("200 OK", "[]")
                } else {
                    ("500 Internal Server Error", "boom")
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                held.push(s);
            }
            let _ = done_rx2.recv();
            drop(held);
        });
        let err = cdp_page_ws_path(port2).unwrap_err();
        let _ = done_tx2.send(());
        server2.join().unwrap();
        assert!(err.contains("HTTP 500"), "expected HTTP 500 error, got: {err}");
    }

    #[test]
    fn http_request_local_reads_multi_mib_json_envelope_and_still_caps_oversized() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // ~2.4 MiB JSON envelope (> 2 MiB old cap).
        let pad = "w".repeat(2_400_000);
        let big_json = serde_json::to_string(&json!({"data": {"state": "ok", "pad": pad}})).unwrap();
        let big_len = big_json.len();
        assert!(big_len > (2 << 20), "test payload must exceed old 2 MiB cap");
        let big_for_cl = big_json.clone();
        let big_for_chunked = big_json.clone();

        let server = std::thread::spawn(move || {
            // 1. Content-Length > 2 MiB
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {big_len}\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(big_for_cl.as_bytes());
                let _ = s.flush();
            }
            // 2. Chunked > 2 MiB
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
                for part in big_for_chunked.as_bytes().chunks(65536) {
                    let hdr = format!("{:x}\r\n", part.len());
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(part);
                    let _ = s.write_all(b"\r\n");
                }
                let _ = s.write_all(b"0\r\n\r\n");
                let _ = s.flush();
            }
            // 3. Oversized Content-Length exceeding MAX_HTTP_BODY (must be rejected before allocating body)
            {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let over = MAX_HTTP_BODY + 1;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {over}\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.flush();
            }
        });

        let (st1, body1) = http_get_local(port, "/sessions?format=json").expect("2.4 MiB Content-Length JSON must succeed");
        assert_eq!(st1, 200);
        assert_eq!(body1.len(), big_len);
        let v1: Value = serde_json::from_str(&body1).expect("2.4 MiB JSON must parse intact");
        assert_eq!(v1["data"]["state"], "ok");

        let (st2, body2) = http_get_local(port, "/sessions?format=json").expect("2.4 MiB chunked JSON must succeed");
        assert_eq!(st2, 200);
        assert_eq!(body2.len(), big_len);

        let err = http_get_local(port, "/oversized").expect_err("body exceeding MAX_HTTP_BODY must still be rejected");
        assert!(err.contains("exceeded"), "expected cap error, got: {err}");

        server.join().unwrap();
    }

    #[test]
    fn split_word_eval_runs_in_a_real_browser_red_on_a_narrow_cell_green_on_plain_words() {
        let Some((bin, _engine)) = find_browser_binary(None) else {
            crate::console_follow::hands::no_browser_here();
            assert!(std::env::var_os("FAB_JOB_ID").is_none(), "NOT RUN: this box has no headless browser; ask for one by its build: fab test --require browser=NAME (fab nodes --json lists them)");
            eprintln!("SKIPPED: split_word_eval_runs_in_a_real_browser_red_on_a_narrow_cell_green_on_plain_words — no headless chromium binary on this host");
            return;
        };

        // Fixture: a long unbreakable token in a narrow cell (red) and a plain short page (green). The
        // red token cannot fit one line, so its letters span two line boxes and the counter sees a
        // split. Both fixtures carry the console's viewport meta tag (render.rs emits the same line on
        // every page): without it the shell lays a mobile:true page out at 980 instead of the requested
        // width, which is what made an earlier fixture read 980 for an asked 390.
        let viewport = r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#;
        let red_html = format!(r#"<!doctype html><html><head><meta charset="utf-8">{viewport}<style>body{{margin:0;font:16px sans-serif}}td{{width:8em;padding:0;border:0}}</style></head><body><table><tr><td style="overflow-wrap:anywhere">devindsflashinstancesdevindsflashinstancesdevin</td></tr></table></body></html>"#);
        let green_html = format!(r#"<!doctype html><html><head><meta charset="utf-8">{viewport}<style>body{{margin:0;font:16px sans-serif}}</style></head><body><p>plain words here</p><details><summary>more</summary><p style="width:2em;overflow-wrap:anywhere">foldedaway</p></details></body></html>"#);

        // Serve the two fixtures over HTTP (the walker navigates URLs, not data: pages).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut req = [0u8; 2048];
                let n = s.read(&mut req).unwrap_or(0);
                let req = String::from_utf8_lossy(&req[..n]);
                let path = req.lines().next().and_then(|l| l.split(' ').nth(1)).unwrap_or("/").to_string();
                let body = if path.contains("green") { green_html.clone() } else { red_html.clone() };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });

        let (_guard, cdp_port) = spawn_headless_chromium(&bin, &[]).expect("spawn headless chromium");
        let ws_path = cdp_page_ws_path(cdp_port).expect("cdp websocket path");
        let mut cdp = CdpClient::connect(cdp_port, &ws_path).expect("cdp connect");
        let mut noop = |_: &Value| {};
        cdp.call("Page.enable", json!({}), Duration::from_secs(10), &mut noop).unwrap();
        cdp.call("Runtime.enable", json!({}), Duration::from_secs(10), &mut noop).unwrap();
        // open_page waits for the page's own answer, which only this domain tells.
        cdp.call("Network.enable", json!({}), Duration::from_secs(10), &mut noop).unwrap();

        // Drive one page at a width, return (split_words, inner_width_read_back).
        let mut eval_at = |cdp: &mut CdpClient, path: &str, width: u32| -> Result<(u64, u64), String> {
            cdp.call(
                "Emulation.setDeviceMetricsOverride",
                json!({"width": width, "height": 800, "deviceScaleFactor": 1, "mobile": width < 768}),
                Duration::from_secs(10),
                &mut noop,
            )?;
            let url = format!("http://127.0.0.1:{port}{path}");
            let mut st = open_page(cdp, &url)?;
            let res = cdp.call(
                "Runtime.evaluate",
                json!({"expression": CDP_EVAL_JS, "returnByValue": true}),
                Duration::from_secs(10),
                &mut |ev| st.observe(ev),
            )?;
            if let Some(ex) = res.get("exceptionDetails") {
                return Err(format!("eval threw (the script must be syntactically valid): {ex}"));
            }
            let value = res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(Value::Null);
            let split = value.get("split_words").and_then(Value::as_u64).unwrap_or(0);
            // Read the viewport the browser actually handed out, not the one we asked for: a zoomed
            // browser gives a smaller innerWidth, which is what made meta's numbers disagree with truth.
            let iw_res = cdp.call(
                "Runtime.evaluate",
                json!({"expression": "window.innerWidth", "returnByValue": true}),
                Duration::from_secs(10),
                &mut |ev| st.observe(ev),
            )?;
            let inner_width = iw_res.get("result").and_then(|r| r.get("value")).and_then(Value::as_u64).unwrap_or(0);
            Ok((split, inner_width))
        };

        // RED: a 390px viewport, the long token must split.
        let (red_split, red_iw) = eval_at(&mut cdp, "/red", 390).expect("red eval");
        // GREEN: a 1440px viewport, plain words must not split.
        let (green_split, green_iw) = eval_at(&mut cdp, "/green", 1440).expect("green eval");

        // Width asked must equal width got (meta 543508695916). The read-back is an assert, not a note:
        // a zoomed browser handing out a smaller viewport than requested is exactly what made meta's own
        // live numbers disagree with the true ones (his Chrome 159 handed 1140 for a requested 1440), and
        // a tooth that never checks the width it got can be fooled the same way.
        assert_eq!(red_iw, 390, "the browser must honour the requested 390px viewport, got innerWidth {red_iw}");
        assert_eq!(green_iw, 1440, "the browser must honour the requested 1440px viewport, got innerWidth {green_iw}");

        assert!(red_split > 0, "a long token in a narrow cell must split, got split_words {red_split}");
        assert_eq!(green_split, 0, "plain words must not split, got split_words {green_split}");

        // The fixture server loops on incoming() for the life of the process; the test process reaps it.
        let _ = server;
    }

    #[test]
    fn cdp_recv_text_preserves_framing_across_partial_frame_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (head_tx, head_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut hbuf = Vec::new();
            let mut ch = [0u8; 512];
            while !hbuf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut ch).unwrap();
                hbuf.extend_from_slice(&ch[..n]);
            }
            s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            ).unwrap();
            let body = br#"{"ok":true}"#;
            // Send only the 2-byte WS header first, hold the payload until the client has timed out.
            s.write_all(&[0x81u8, body.len() as u8]).unwrap();
            s.flush().unwrap();
            let _ = head_tx.send(());
            let _ = release_rx.recv();
            s.write_all(body).unwrap();
            s.flush().unwrap();
        });
        let mut cdp = CdpClient::connect(port, "/devtools/page/T1").unwrap();
        head_rx.recv().unwrap();
        let err = cdp.recv_text(Instant::now() + Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("timed out"), "expected timeout while payload held, got {err}");
        release_tx.send(()).unwrap();
        let text = cdp.recv_text(Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(text.as_deref(), Some(r#"{"ok":true}"#));
        server.join().unwrap();
    }

    #[test]
    fn open_page_ignores_stale_load_event_from_prior_page() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut hbuf = Vec::new();
            let mut ch = [0u8; 512];
            while !hbuf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut ch).unwrap();
                hbuf.extend_from_slice(&ch[..n]);
            }
            s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            ).unwrap();
            let send_ws = |stream: &mut TcpStream, msg: &Value| {
                let bytes = serde_json::to_vec(msg).unwrap();
                let mut frame = vec![0x81u8];
                if bytes.len() < 126 {
                    frame.push(bytes.len() as u8);
                } else {
                    frame.push(126);
                    frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                }
                frame.extend_from_slice(&bytes);
                stream.write_all(&frame).unwrap();
            };
            // Read the Page.navigate request frame.
            let mut hdr = [0u8; 2];
            s.read_exact(&mut hdr).unwrap();
            let mut len = (hdr[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                s.read_exact(&mut ext).unwrap();
                len = u16::from_be_bytes(ext) as usize;
            }
            let mut mask = [0u8; 4];
            s.read_exact(&mut mask).unwrap();
            let mut payload = vec![0u8; len];
            s.read_exact(&mut payload).unwrap();
            for (i, b) in payload.iter_mut().enumerate() { *b ^= mask[i & 3]; }
            let req: Value = serde_json::from_slice(&payload).unwrap();
            let id = req["id"].as_u64().unwrap();
            // Stale load events from a prior page arrive BEFORE Page.navigate commits, and on a full machine right after its
            // reply too; the new document's 200 and loadEventFired arrive after. open_page must wait for the new document
            // rather than returning early with status 0.
            send_ws(&mut s, &json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.0}}));
            send_ws(&mut s, &json!({"id": id, "result": {"frameId": "F1"}}));
            send_ws(&mut s, &json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.5}}));
            send_ws(&mut s, &json!({"method": "Network.responseReceived", "params": {"type": "Document", "response": {"status": 200}}}));
            send_ws(&mut s, &json!({"method": "Page.loadEventFired", "params": {"timestamp": 2.0}}));
        });
        let mut cdp = CdpClient::connect(port, "/devtools/page/T1").unwrap();
        let st = open_page(&mut cdp, "http://127.0.0.1/chat/beta").unwrap();
        assert_eq!((st.status, st.loaded, st.page_errors), (200, true, 0));
        server.join().unwrap();
    }

    /// Fake CDP: the first Page.navigate is left unanswered so the client times out; the second is
    /// answered. open_page retries Page.navigate once after a CDP timeout, so this tooth passes.
    #[test]
    fn open_page_retries_page_navigate_once_after_cdp_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut hbuf = Vec::new();
            let mut ch = [0u8; 512];
            while !hbuf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut ch).unwrap();
                hbuf.extend_from_slice(&ch[..n]);
            }
            s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
            ).unwrap();
            let read_client_text = |stream: &mut TcpStream| -> Value {
                let mut hdr = [0u8; 2];
                stream.read_exact(&mut hdr).unwrap();
                let mut len = (hdr[1] & 0x7f) as usize;
                if len == 126 {
                    let mut ext = [0u8; 2];
                    stream.read_exact(&mut ext).unwrap();
                    len = u16::from_be_bytes(ext) as usize;
                }
                let mut mask = [0u8; 4];
                stream.read_exact(&mut mask).unwrap();
                let mut payload = vec![0u8; len];
                stream.read_exact(&mut payload).unwrap();
                for (i, b) in payload.iter_mut().enumerate() { *b ^= mask[i & 3]; }
                serde_json::from_slice(&payload).unwrap()
            };
            let send_ws = |stream: &mut TcpStream, msg: &Value| {
                let bytes = serde_json::to_vec(msg).unwrap();
                let mut frame = vec![0x81u8];
                if bytes.len() < 126 {
                    frame.push(bytes.len() as u8);
                } else {
                    frame.push(126);
                    frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                }
                frame.extend_from_slice(&bytes);
                stream.write_all(&frame).unwrap();
            };
            let first = read_client_text(&mut s);
            assert_eq!(first["method"].as_str(), Some("Page.navigate"));
            // Emit first-try events before ignoring the first Page.navigate so the client's CDP read times out;
            // the retry must reset CdpPageState so none of these leak into the second try.
            send_ws(&mut s, &json!({"method": "Runtime.exceptionThrown", "params": {}}));
            send_ws(&mut s, &json!({"method": "Runtime.consoleAPICalled", "params": {"type": "error"}}));
            send_ws(&mut s, &json!({"method": "Network.loadingFailed", "params": {"canceled": false}}));
            send_ws(&mut s, &json!({"method": "Network.responseReceived", "params": {"type": "Document", "response": {"status": 500}}}));
            let second = read_client_text(&mut s);
            assert_eq!(second["method"].as_str(), Some("Page.navigate"));
            let id = second["id"].as_u64().unwrap();
            send_ws(&mut s, &json!({"id": id, "result": {"frameId": "F1"}}));
            send_ws(&mut s, &json!({"method": "Page.loadEventFired", "params": {"timestamp": 0.5}}));
            send_ws(&mut s, &json!({"method": "Network.responseReceived", "params": {"type": "Document", "response": {"status": 200}}}));
            send_ws(&mut s, &json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.0}}));
        });
        let mut cdp = CdpClient::connect(port, "/devtools/page/T1").unwrap();
        let st = open_page_with_timeout(&mut cdp, "http://127.0.0.1/chat/beta", Duration::from_millis(400)).unwrap();
        assert_eq!((st.status, st.loaded, st.page_errors, st.console_errors, st.failed_requests), (200, true, 0, 0, 0));
        server.join().unwrap();
    }
}
