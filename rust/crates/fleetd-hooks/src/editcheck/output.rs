//! What a checker printed, read as findings and hints.

use super::*;

/// Does a compiler's `file` name the edited `path` of the checkout at `root`? Cargo names a file relative to its workspace.
/// A module that a test target's generated list includes is named by its absolute path on the node that compiled it
/// (`/tmp/fab-sccache/src/rust/crates/x/tests/y.rs`), which ends with the path inside the checkout.
pub(super) fn names_file(file: &str, path: &Path, root: &Path) -> bool {
    let raw = Path::new(file);
    // `go vet`'s ad-hoc package names the file `./name.go`: a leading `.` is no component of the path it names.
    let stripped = raw
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect::<PathBuf>();
    let file = if stripped.as_os_str().is_empty() { raw } else { stripped.as_path() };
    path.ends_with(file) || (file.is_absolute() && path.strip_prefix(root).is_ok_and(|inside| file.ends_with(inside)))
}

/// `file:line[:col] [severity] [code]: message` out of a checker's output, splitting plain advisory hint lines
/// (`file:line[:col]: hint: KIND: words`, where `KIND` is `twin`, `circle`, or `bug`) apart from real errors, and
/// reading tsc's `file(line,col): message` where the colon scan found nothing — a paren finding is an error,
/// never a hint. Any `file:line: hint: ...` line is never misclassified as an error, even if its kind is unknown
/// or empty.
pub(super) fn parse_output(text: &str) -> (Vec<Finding>, Vec<Hint>) {
    let mut errors = Vec::new();
    let mut hints = Vec::new();
    // The checker's own fields say why nothing was judged; a `--cores 2:8:` in them is no file and line.
    let is_output = |line: &&str| !["reason:", "gap:"].iter().any(|field| line.trim_start().starts_with(field));
    for line in text.lines().filter(is_output) {
        let Some((file, line_no, msg)) = parse_json_finding(line).or_else(|| parse_anchor_line(line)) else {
            if let Some((file, line_no, msg)) = parse_paren_line(line) {
                errors.push((file, line_no, msg));
            }
            continue;
        };
        if let Some(after_hint) = msg.strip_prefix("hint:") {
            if let Some((raw_kind, raw_words)) = after_hint.trim_start().split_once(':') {
                let kind = raw_kind.trim();
                let words = raw_words.trim();
                if HINT_KINDS.contains(&kind) && !words.is_empty() {
                    hints.push((file, line_no, kind.to_string(), words.to_string()));
                }
            }
            continue;
        }
        errors.push((file, line_no, msg));
    }
    (errors, hints)
}

/// The checker's per-finding JSON, one object per line — `{"at":"file:line:col","code":"SC1073", "message":"…","severity":"warning"}`.
fn parse_json_finding(line: &str) -> Option<(String, u64, String)> {
    let t = line.trim_start();
    if !t.starts_with("{\"at\":\"") {
        return None;
    }
    let v: Value = serde_json::from_str(t).ok()?;
    let (path, line_no) = split_at_line(v.get("at")?.as_str()?)?;
    let code = v.get("code").and_then(Value::as_str).unwrap_or("");
    let message = v.get("message").and_then(Value::as_str)?;
    let msg = if code.is_empty() { message.to_string() } else { format!("{code}: {message}") };
    if msg.is_empty() {
        return None;
    }
    Some((path.to_string(), line_no, msg))
}

/// `path:line[:col]` with the numbers taken off the right: a colon inside the path survives because
/// only a numeric tail is stripped, twice at most.
fn split_at_line(at: &str) -> Option<(&str, u64)> {
    let (mut head, tail) = at.rsplit_once(':')?;
    let mut line_no = tail.parse::<u64>().ok()?;
    if let Some((h2, t2)) = head.rsplit_once(':') {
        if let Ok(l) = t2.parse::<u64>() {
            head = h2;
            line_no = l;
        }
    }
    if head.is_empty() || line_no == 0 {
        return None;
    }
    Some((head, line_no))
}

/// `file(line,col): message` — tsc's diagnostic (`bad.ts(2,5): error TS2322: …`), tried only where the
/// `file:line[:col]` scan found nothing so a colon-bearing line keeps its old reading.
pub(super) fn parse_paren_line(line: &str) -> Option<(String, u64, String)> {
    for (i, _) in line.match_indices('(') {
        let inner = &line[i + 1..];
        let Some(close) = inner.find(')') else { continue };
        let Some((l, c)) = inner[..close].split_once(',') else { continue };
        let (Ok(line_no), Ok(_col)) = (l.trim().parse::<u64>(), c.trim().parse::<u64>()) else { continue };
        if line_no == 0 {
            continue;
        }
        let Some(msg) = inner[close + 1..].strip_prefix(':') else { continue };
        let msg = msg.trim();
        let file = line[..i].trim();
        if msg.is_empty() || file.is_empty() {
            continue;
        }
        return Some((file.to_string(), line_no, msg.to_string()));
    }
    None
}

pub(super) fn parse_anchor_line(line: &str) -> Option<(String, u64, String)> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b':' {
            continue;
        }
        let rest = &line[i + 1..];
        let digits = rest.bytes().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            continue;
        }
        let tail = &rest[digits..];
        if !(tail.starts_with(':') || tail.starts_with(' ') || tail.is_empty()) {
            continue;
        }
        let line_no: u64 = rest[..digits].parse().ok()?;
        let mut msg = tail;
        if let Some(r) = msg.strip_prefix(':') {
            let cols = r.bytes().take_while(|c| c.is_ascii_digit()).count();
            let after = &r[cols..];
            msg = if cols > 0 && (after.starts_with(':') || after.starts_with(' ') || after.is_empty()) {
                after
            } else {
                r
            };
        }
        let msg = msg.trim_start_matches([':', ' ']).trim().to_string();
        let file = line[..i].trim().to_string();
        if file.is_empty() || line_no == 0 {
            continue;
        }
        return Some((file, line_no, msg));
    }
    None
}

