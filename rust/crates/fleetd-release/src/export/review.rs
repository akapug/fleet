//! Native Rust naive-agent review of a clean-history export (`task/13808`).
//!
//! Replaces the missing Python `staging/naive_review.py` in gen5 staged releases so
//! `fab release export follow run --timer` runs completely inside `fleetd` with zero
//! Python processes and zero temporary `git clone` copies. Inspects `refs/heads/main`
//! in the export bare repository directly via batched `git cat-file --batch` streaming,
//! writes the board-compatible `naive-review.json` receipt (preserving any `owner`
//! section), and mirrors it into the durable `bones.goal.receipts_dir` store when set.

use super::follow::{is_hex40, receipt_main_sha, receipt_source_sha, sha_matches, ReviewOutcome};
use super::{git_cmd_with_limits, read_git_tree, short_oid, stream_git_objects, ResourceLimits, PUBLIC_CARD_PATH};
use fleetd_bones::land_passes::receipts::{write_receipt, ReceiptWriteOpts};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const PRODUCER: &str = "fleetd-release::export::review";
const TEXT_SUFFIXES: &[&str] = &[
    ".md", ".rst", ".txt", ".rs", ".py", ".go", ".ts", ".tsx", ".js", ".json", ".jsonl",
    ".toml", ".lock", ".sh", ".yml", ".yaml", ".html", ".css", ".service", ".timer",
    ".patch", ".env", ".cfg", ".ini", ".sql", ".xml", ".svg",
];

struct CheckRow {
    name: &'static str,
    ok: bool,
    major: bool,
    detail: String,
}

impl CheckRow {
    fn new(name: &'static str, ok: bool, major: bool, detail: impl Into<String>) -> Self {
        Self { name, ok, major, detail: detail.into() }
    }
    fn to_json(&self) -> Value {
        json!({ "check": self.name, "detail": self.detail, "major": self.major, "ok": self.ok })
    }
}

fn is_text_path(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    !base.contains('.') || TEXT_SUFFIXES.iter().any(|ext| rel.ends_with(ext))
}

fn parse_source_from_message(msg: &str) -> Option<String> {
    for line in msg.lines() {
        if let Some(sha) = line.trim().strip_prefix("Source:").map(str::trim).filter(|s| is_hex40(s)) {
            return Some(sha.to_owned());
        }
    }
    let first = msg.lines().next().unwrap_or("").trim();
    let tok = first.strip_prefix("export of ").and_then(|r| r.split_whitespace().next())?;
    (tok.len() >= 7 && tok.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then(|| tok.to_owned())
}

fn format_export_at(epoch: i64) -> String {
    let iso = UtcTimestamp::from_unix_parts(epoch, 0)
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
    // "YYYY-MM-DDTHH:MM:SSZ" -> "YYYY-MM-DD HH:MMZ"
    if iso.len() >= 16 {
        format!("{} {}Z", &iso[..10], &iso[11..16])
    } else {
        iso
    }
}

fn has_url_scheme(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else { return false };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn scan_markdown_links(
    rel: &str,
    text: &str,
    shipped_paths: &BTreeSet<String>,
    shipped_dirs: &BTreeSet<String>,
    front_bad: &mut Vec<String>,
    other_bad: &mut Vec<String>,
) {
    let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
    let is_front = rel == "README.md" || rel.starts_with("docs/");
    let mut in_fence = false;
    for (idx, raw) in text.lines().enumerate() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence { continue; }
        let mut rest = raw;
        while let Some(pos) = rest.find("](") {
            let after = &rest[pos + 2..];
            let Some(end) = after.find(|c: char| c == ')' || c.is_whitespace()) else { break };
            let target = &after[..end];
            rest = &after[end..];
            if target.is_empty() || target.starts_with('#') || has_url_scheme(target) { continue; }
            let path = target.split(['#', '?']).next().unwrap_or("").trim_end_matches('/');
            if path.is_empty() { continue; }
            let norm = if path.starts_with('/') {
                path.trim_start_matches('/').to_owned()
            } else {
                super::checks::posix_normpath(dir, path)
            };
            let resolves = !norm.starts_with("..")
                && !norm.is_empty()
                && (shipped_paths.contains(&norm) || shipped_dirs.contains(&norm));
            if !resolves {
                let hit = format!("{rel}:{}", idx + 1);
                if is_front { front_bad.push(hit); } else { other_bad.push(hit); }
            }
        }
    }
}

fn home_leak_forms() -> Vec<String> {
    let Ok(raw) = std::env::var("HOME") else { return Vec::new() };
    let home = raw.trim_end_matches('/');
    if home.is_empty() { return Vec::new() }
    let dashed: String = home.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    vec![format!("{home}/"), format!("{dashed}-")]
}

fn readme_has_fenced_section(text: &str) -> bool {
    text.split("\n## ").skip(1).any(|sec| sec.contains("```"))
}

fn fmt_hits(unit: &str, hits: &[String]) -> String {
    if hits.is_empty() {
        format!("0 {unit}")
    } else {
        let sample = hits.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
        format!("{} {unit}: {sample}", hits.len())
    }
}

fn read_existing_owner(receipt: &Path) -> Result<Value, String> {
    let raw = match read_regular(receipt) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(format!("{}: {e}", receipt.display())),
    };
    let doc: Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("{} is not valid JSON: {e}", receipt.display()))?;
    Ok(doc.get("owner").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})))
}

#[derive(serde::Deserialize)]
pub(super) struct PublishedCut {
    status: String,
    export_main: String,
    export_tree: String,
    source_main: String,
}

impl PublishedCut {
    pub(super) fn read(path: &Path) -> Result<Self, String> {
        let bytes = read_regular(path).map_err(|e| format!("public-cut.json did not read: {e}"))?;
        let cut: Self = serde_json::from_slice(&bytes).map_err(|e| format!("public-cut.json has no valid cut identity: {e}"))?;
        if cut.status != "written" || ![&cut.export_main, &cut.export_tree, &cut.source_main].into_iter().all(|s| is_hex40(s)) {
            return Err("public-cut.json must name a written cut with full export_main, export_tree, and source_main IDs".to_owned());
        }
        Ok(cut)
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReviewTarget<'a> {
    Private(&'a str),
    Published(&'a PublishedCut),
}

impl ReviewTarget<'_> {
    fn source(&self) -> &str {
        match self {
            Self::Private(source) => source,
            Self::Published(cut) => &cut.source_main,
        }
    }
}

/// Scan bytes as well as text: any full or ordinary abbreviated spelling of the
/// cut's private source ID is a leak, including in a filename or a binary blob.
fn contains_source_id(body: &[u8], source: &str) -> bool {
    body.split(|b| !b.is_ascii_hexdigit()).any(|word| {
        word.len() >= 7 && source.as_bytes().get(..word.len()).is_some_and(|id| word.eq_ignore_ascii_case(id))
    })
}

fn execute_native_review(
    export_repo: &Path,
    receipt: &Path,
    target: ReviewTarget<'_>,
    receipts_dir: Option<&str>,
    limits: &ResourceLimits,
    now_secs: u64,
) -> Result<(i32, bool), String> {
    let target_sha = target.source();
    let log = git_cmd_with_limits(export_repo, &["log", "-1", "--format=%H\x1f%T\x1f%ct\x1f%B", "refs/heads/main"], None, &[], limits)
        .map_err(|e| e.to_string())?;
    if !log.ok() {
        return Err(format!("cannot read refs/heads/main in {}: {}", export_repo.display(), log.err_text().trim()));
    }
    let out = log.out_text();
    let mut parts = out.splitn(4, '\x1f');
    let main_sha = parts.next().unwrap_or("").trim().to_owned();
    let tree_sha = parts.next().unwrap_or("").trim();
    let ct_epoch: i64 = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
    let msg_body = parts.next().unwrap_or("");
    if main_sha.len() < 12 {
        return Err(format!("export repo {} returned invalid main sha {main_sha:?}", export_repo.display()));
    }
    let (source_sha, public) = match target {
        ReviewTarget::Private(_) => (
            parse_source_from_message(msg_body)
                .ok_or_else(|| format!("export commit {} in {} names no Source SHA", short_oid(&main_sha), export_repo.display()))?,
            false,
        ),
        ReviewTarget::Published(cut) => {
            if main_sha != cut.export_main || tree_sha != cut.export_tree {
                return Err("local main does not match public-cut.json's full export commit and tree".to_owned());
            }
            (cut.source_main.clone(), true)
        }
    };
    let mut is_parentless = false;
    if !public {
        let parents = git_cmd_with_limits(export_repo, &["rev-list", "--parents", "-n", "1", &main_sha], None, &[], limits)
            .map_err(|e| e.to_string())?;
        let parents_text = parents.out_text();
        let parent_tokens: Vec<&str> = parents_text.split_whitespace().collect();
        is_parentless = parents.ok() && parent_tokens.len() == 1 && parent_tokens[0] == main_sha;
    }

    // Do not follow a moving ref after binding the proof; read the immutable tree.
    let by_path = read_git_tree(export_repo, &main_sha, limits).map_err(|e| e.to_string())?;
    let mut shipped_paths = BTreeSet::new();
    let mut shipped_dirs = BTreeSet::new();
    let mut oid_to_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut oids = BTreeSet::new();
    let mut private_in_tree = false;
    if public { oids.insert(main_sha.clone()); }
    for (path, entry) in &by_path {
        if public {
            private_in_tree |= contains_source_id(path.as_bytes(), &source_sha) || entry.oid == source_sha;
        }
        shipped_paths.insert(path.clone());
        let mut cur = path.as_str();
        while let Some((dir, _)) = cur.rsplit_once('/') {
            if !shipped_dirs.insert(dir.to_owned()) { break; }
            cur = dir;
        }
        if entry.kind == "blob" {
            oids.insert(entry.oid.clone());
            oid_to_paths.entry(entry.oid.clone()).or_default().push(path.clone());
        }
    }

    let forms = home_leak_forms();
    let mut readme_text: Option<String> = None;
    let mut license_text: Option<String> = None;
    let mut card_text: Option<String> = None;
    let mut front_bad = Vec::new();
    let mut other_bad = Vec::new();
    let mut leak_hits = Vec::new();

    let mut private_in_commit = public && parse_source_from_message(msg_body).is_some();
    stream_git_objects(export_repo, &oids, limits, |oid, kind, body| {
        if public && oid == main_sha && kind == "commit" {
            // A shallow checkout can hide parents in a rev-list, but not in the commit object.
            is_parentless = body.split(|b| *b == b'\n').take_while(|line| !line.is_empty())
                .all(|line| !line.starts_with(b"parent "));
            private_in_commit |= contains_source_id(&body, &source_sha);
        }
        if kind != "blob" { return; }
        if public { private_in_tree |= contains_source_id(&body, &source_sha); }
        let Some(paths) = oid_to_paths.get(oid) else { return };
        let is_binary = body[..body.len().min(8192)].contains(&0);
        let needs_text = !is_binary
            && paths.iter().any(|p| {
                p == "README.md" || p == "LICENSE" || p == PUBLIC_CARD_PATH || p.ends_with(".md")
                    || (!forms.is_empty() && is_text_path(p))
            });
        if !needs_text { return; }
        let text = String::from_utf8_lossy(&body);
        for rel in paths {
            if rel == "README.md" { readme_text = Some(text.as_ref().to_owned()); }
            if rel == "LICENSE" { license_text = Some(text.as_ref().to_owned()); }
            if rel == PUBLIC_CARD_PATH { card_text = Some(text.as_ref().to_owned()); }
            if rel.ends_with(".md") {
                scan_markdown_links(rel, &text, &shipped_paths, &shipped_dirs, &mut front_bad, &mut other_bad);
            }
            if !forms.is_empty() && is_text_path(rel) {
                for (n, line) in text.lines().enumerate() {
                    if forms.iter().any(|f| line.contains(f.as_str())) {
                        leak_hits.push(format!("{rel}:{}", n + 1));
                    }
                }
            }
        }
    })
    .map_err(|e| e.to_string())?;

    let mut checks = Vec::new();
    checks.push(CheckRow::new(
        "a: export commit on main is parentless",
        is_parentless,
        true,
        if is_parentless { "root commit (0 parents)" } else { "commit has parent history" },
    ));
    match readme_text.as_deref() {
        None => checks.push(CheckRow::new("a: README.md ships with opening description and command block", false, true, "missing README.md")),
        Some(text) => {
            let opening = text.split("\n## ").next().unwrap_or("");
            let has_opening = !opening.trim().is_empty() && opening.to_ascii_lowercase().contains("fleet");
            let has_cmd = readme_has_fenced_section(text);
            checks.push(CheckRow::new(
                "a: README.md ships with opening description and command block",
                has_opening && has_cmd,
                true,
                match (has_opening, has_cmd) {
                    (true, true) => "opening names Fleet; section with fenced command block present",
                    (false, true) => "opening before first section does not introduce Fleet",
                    (true, false) => "no ## section contains a fenced command block",
                    (false, false) => "opening does not introduce Fleet and no ## section has a fenced command block",
                },
            ));
        }
    }
    if public {
        let card_ships = shipped_paths.iter().any(|p| p.split('/').any(|name| name == PUBLIC_CARD_PATH));
        checks.push(CheckRow::new("b: WHAT-GOES-PUBLIC.md does not ship", !card_ships, true,
            if card_ships { "private export card is present" } else { "private export card is absent" }));
        let detail = match (private_in_commit, private_in_tree) {
            (true, true) => "private source ID in the export commit and shipped tree",
            (true, false) => "private provenance in the export commit",
            (false, true) => "private source ID in the shipped tree",
            (false, false) => "no private source ID in the export commit or shipped tree",
        };
        checks.push(CheckRow::new("b: no private source commit ID ships", !private_in_commit && !private_in_tree, true, detail));
    } else {
        let short_src = short_oid(&source_sha);
        let card_ok = card_text.as_deref().is_some_and(|c| c.contains(short_src));
        checks.push(CheckRow::new(
            "b: WHAT-GOES-PUBLIC.md ships and names this source",
            card_ok,
            true,
            if card_ok { format!("names source {short_src}") } else { format!("missing or does not name {short_src}") },
        ));
    }
    checks.push(CheckRow::new(
        "c: every relative link in README.md and docs/ resolves in the export",
        front_bad.is_empty(),
        true,
        fmt_hits("dangling", &front_bad),
    ));
    checks.push(CheckRow::new(
        "c: every other relative doc link resolves in the export",
        other_bad.is_empty(),
        false,
        fmt_hits("dangling", &other_bad),
    ));
    checks.push(CheckRow::new(
        "d: no shipped file names this account's home directory",
        leak_hits.is_empty(),
        true,
        fmt_hits("lines", &leak_hits),
    ));
    let readme_str = readme_text.as_deref().unwrap_or("");
    let (entry_ok, entry_detail) = if readme_str.contains("cargo") {
        let ok = shipped_paths.contains("rust/Cargo.toml") && shipped_paths.contains("rust/Cargo.lock");
        (ok, if ok { "rust/Cargo.toml and rust/Cargo.lock ship" } else { "README names cargo but rust/Cargo.toml or rust/Cargo.lock is absent" })
    } else if readme_str.contains("python3.14 -m tests") {
        let ok = shipped_paths.contains("tests/__main__.py");
        (ok, if ok { "tests/__main__.py ships" } else { "tests/__main__.py is absent" })
    } else {
        (true, "no extra build entry point required")
    };
    checks.push(CheckRow::new("e: documented build and test entry points ship", entry_ok, true, entry_detail));
    let agpl = license_text.as_deref().is_some_and(|l| l.contains("GNU AFFERO GENERAL PUBLIC LICENSE") && l.contains("Version 3"));
    checks.push(CheckRow::new(
        "f: LICENSE ships (AGPL-3.0)",
        agpl,
        true,
        if agpl { "LICENSE AGPL-3.0" } else { "missing or not AGPL-3.0" },
    ));

    let majors_open = checks.iter().filter(|c| !c.ok && c.major).count();
    let minors_open = checks.iter().filter(|c| !c.ok && !c.major).count();
    let now_ts = UtcTimestamp::from_unix_parts(i64::try_from(now_secs).unwrap_or(i64::MAX), 0);
    let review_date = now_ts.map(UtcTimestamp::format_utc_date).unwrap_or_else(|| "1970-01-01".to_owned());
    let written_at = now_ts.map(UtcTimestamp::format_utc_seconds).unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());

    let owner = read_existing_owner(receipt)?;
    let doc = json!({
        "agent_loop": {
            "checks": checks.iter().map(CheckRow::to_json).collect::<Vec<_>>(),
            "date": review_date,
            "export": {
                "at": format_export_at(ct_epoch),
                "checker": { "blob": Value::Null, "path": PRODUCER, "source_blob": Value::Null },
                "files": shipped_paths.len(),
                "main": if public { &main_sha } else { short_oid(&main_sha) },
                "source": source_sha,
            },
            "findings": [],
            "how": if public {
                format!("native {PRODUCER}: matched the local checkout's commit and tree to public-cut.json; this review did not contact GitHub")
            } else {
                format!("native {PRODUCER}")
            },
            "majors_filed": [],
            "majors_fixed_in_source": [],
            "majors_open": majors_open,
            "minors_open": minors_open,
            "rounds": 1,
            "unverified": [],
            "walks": [],
        },
        "owner": owner,
    });

    let mut stored_ok = false;
    if let Some(dir) = receipts_dir.filter(|s| !s.is_empty() && is_hex40(target_sha)) {
        write_receipt(
            Path::new(dir),
            target_sha,
            "naive-review",
            &doc,
            &ReceiptWriteOpts {
                producer: PRODUCER,
                written_at: Some(&written_at),
                method_sha256: None,
                runner: None,
                command: None,
                input_digests: None,
            },
        )?;
        stored_ok = true;
    }

    let mut bytes = serde_json::to_vec_pretty(&doc).map_err(|e| format!("encode review receipt: {e}"))?;
    bytes.push(b'\n');
    let readonly_ok = |kind: ErrorKind| !public && stored_ok && matches!(kind, ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem);
    if let Some(parent) = receipt.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = fs::create_dir_all(parent) {
            if !readonly_ok(e.kind()) {
                return Err(format!("{}: {e}", parent.display()));
            }
        }
    }
    let mut readonly_tolerated = false;
    if let Err(e) = replace_atomic(receipt, &bytes, ReplaceOptions { mode: 0o644 }) {
        let io_err = match &e {
            ReplaceError::NotPublished(io) | ReplaceError::PublishedButNotSynced(io) => io,
        };
        if readonly_ok(io_err.kind()) {
            readonly_tolerated = true;
        } else {
            return Err(format!("{}: {e}", receipt.display()));
        }
    }
    let written = if public {
        stored_ok && receipt_source_sha(receipt).as_deref() == Some(target_sha)
            && receipt_main_sha(receipt).as_deref() == Some(&main_sha)
    } else {
        readonly_tolerated || receipt_source_sha(receipt).is_some_and(|s| sha_matches(&s, target_sha))
    };
    let rc = if majors_open == 0 { 0 } else { 1 };
    Ok((rc, written))
}

/// Run the native Rust naive-review pass against `export_repo`'s `refs/heads/main`.
pub(super) fn run_native_naive_review(
    export_repo: &Path,
    receipt: &Path,
    target: ReviewTarget<'_>,
    receipts_dir: Option<&str>,
    limits: &ResourceLimits,
    now_secs: u64,
) -> ReviewOutcome {
    let target_sha = target.source();
    match execute_native_review(export_repo, receipt, target, receipts_dir, limits, now_secs) {
        Ok((rc, written)) => {
            let why = (!written).then(|| {
                format!(
                    "exit {rc} but {} names no review of {}",
                    receipt.display(),
                    &target_sha[..target_sha.len().min(12)]
                )
            });
            ReviewOutcome { ran: true, rc: Some(rc), written, why }
        }
        Err(why) => ReviewOutcome { ran: true, rc: None, written: false, why: Some(why) },
    }
}
