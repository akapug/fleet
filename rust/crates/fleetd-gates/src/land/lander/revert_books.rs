//! The bookkeeping a revert carries so the tree audit judges it green (`checks/run --base <the tip it lands on>`).
//!
//! 12-11: the hand revert of 4a1201f40c went red at the door twice, and the trunk keeper's own proven revert of that land
//! (c1680e4c5d) read the same two findings: the land's recorded admissions taken back (then BUDGET_HISTORY_MUTATED, a
//! plain revert taking back the DECISIONS.md rows its land appended) and TEST_MISSING (it removes the tests its land
//! added, and the audit fails a base test gone from the tip unless an admission the tip adds admits it). The admissions
//! are one file each since 12-11 (`<admissions_dir>/<kind>/<id>.json`, checks/admissions.go), and the audit holds every
//! admission file the base holds immutable (ADMISSION_CHANGED, *_ADMISSION_DELETED). So a revert keeps each admission
//! file the tip holds as the tip holds it, the land's admissions staying as history, and adds one test-presence admission
//! file per test identity it removes, under the tip's own checks/settings.json (`admissions_dir`, `test_presence`). A tip
//! with no admissions dir carries no bookkeeping: its repository runs no such audit.
//!
//! The identities are read as testpresence.go reads them: a Rust test attribute's fn, a Python `def test*`, a Go
//! `func Test*` in a _test.go file, under `test_presence.scan_prefixes`. A misread leaves the audit's own finding
//! standing at the door, where the revert is refused and never pushed past a red: a drift here is loud, never silent.

use super::git::{self, short};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// The audit's settings file, as checks/main.go reads it under the tree's root.
pub(crate) const SETTINGS: &str = "checks/settings.json";

/// The test-presence admissions' directory under the admissions dir (checks/admissions.go kindTestPresence).
const TEST_PRESENCE: &str = "test-presence";

/// A revert tree after its bookkeeping.
pub(crate) struct Books {
    pub tree: String,
    /// The `file::test` identities its new admissions admit.
    pub admitted: Vec<String>,
    /// How many admission files the revert would have taken back or changed, put back as the tip holds them.
    pub kept: usize,
}

/// The tip's audit settings (checks/settings.json): its admissions dir and its test-presence block.
pub(crate) struct Audit {
    dir: String,
    presence: Option<Presence>,
}

/// The test-presence block of checks/settings.json (checks/testpresence.go TestPresence).
struct Presence {
    prefixes: Vec<String>,
    rust: Vec<String>,
    python: Vec<String>,
    go: Vec<String>,
}

impl Presence {
    fn read(v: &Value) -> Option<Presence> {
        let words = |k: &str| -> Vec<String> {
            v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
        };
        let p = Presence { prefixes: words("scan_prefixes"), rust: words("rust_exts"), python: words("python_exts"), go: words("go_exts") };
        (!p.prefixes.is_empty()).then_some(p)
    }

    /// testpresence.go tpSources + tpWantFile: under a scan prefix, with an extension a scanner reads.
    fn wants(&self, f: &str) -> bool {
        let under = self.prefixes.iter().any(|p| f.starts_with(&format!("{}/", p.trim_end_matches('/'))));
        let ext = f.rfind('.').map_or("", |i| &f[i..]);
        under && (self.rust.iter().chain(&self.python).any(|e| e == ext) || (self.go.iter().any(|e| e == ext) && f.ends_with("_test.go")))
    }

    /// testpresence.go tpIdentities for one file.
    fn tests(&self, f: &str, src: &str) -> BTreeSet<String> {
        let ext = f.rfind('.').map_or("", |i| &f[i..]);
        let names = if self.rust.iter().any(|e| e == ext) {
            rust_tests(src)
        } else if self.python.iter().any(|e| e == ext) {
            python_tests(src)
        } else {
            go_tests(f, src)
        };
        names.into_iter().collect()
    }
}

/// The tip's audit settings, when it has an admissions dir.
pub(crate) fn audit(where_: &Path, onto: &str, bound: Duration) -> Result<Option<Audit>, String> {
    let Some(text) = blobs(where_, &[format!("{onto}:{SETTINGS}")], bound)?.pop().flatten() else { return Ok(None) };
    let settings: Value = serde_json::from_str(&text).map_err(|e| format!("{SETTINGS} at {} does not read: {e}", short(onto)))?;
    let Some(dir) = settings.get("admissions_dir").and_then(Value::as_str).map(|s| s.trim_end_matches('/')).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(Audit { dir: dir.to_owned(), presence: settings.get("test_presence").and_then(Presence::read) }))
}

/// The bookkeeping for `tree`, the revert of `culprit` made on `onto` under `audit` (from `audit`): the tree to commit and
/// what it changed.
pub(crate) fn book(where_: &Path, onto: &str, tree: &str, culprit: &str, audit: Option<&Audit>, bound: Duration) -> Result<Books, String> {
    let Some(audit) = audit else { return Ok(Books { tree: tree.to_owned(), admitted: Vec::new(), kept: 0 }) };
    let diff = git::run(where_, &["diff-tree", "-r", "--no-renames", "--name-status", "-z", onto, tree], bound, &[]);
    if !diff.ok() {
        return Err(format!("git diff-tree {} {}: {}", short(onto), short(tree), diff.err.trim()));
    }
    let words: Vec<&str> = diff.out.split('\0').filter(|w| !w.is_empty()).collect();
    let changed: Vec<(&str, &str)> = words.chunks(2).filter(|c| c.len() == 2).map(|c| (c[0], c[1])).collect();
    let under = format!("{}/", audit.dir);
    // admissions.go: an admission file the base holds never changes and never goes, so each one the revert took back
    // or changed is put back as the tip holds it (its blob, its mode).
    let back: Vec<&str> = changed.iter().filter(|(s, f)| f.starts_with(&under) && *s != "A").map(|(_, f)| *f).collect();
    let mut entries = entries_at(where_, onto, &back, bound)?;
    let kept = entries.len();
    let mut admitted = Vec::new();
    if let Some(p) = &audit.presence {
        let files: Vec<&str> = changed.iter().map(|(_, f)| *f).filter(|f| p.wants(f)).collect();
        let specs: Vec<String> = files.iter().flat_map(|f| [format!("{onto}:{f}"), format!("{tree}:{f}")]).collect();
        let read = blobs(where_, &specs, bound)?;
        for (k, f) in files.iter().enumerate() {
            let before = p.tests(f, read[2 * k].as_deref().unwrap_or(""));
            let after = p.tests(f, read[2 * k + 1].as_deref().unwrap_or(""));
            admitted.extend(before.difference(&after).map(|t| format!("{f}::{t}")));
        }
        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let day = mmdd(now_s);
        let tag = &culprit[..culprit.len().min(12)];
        let taken = names_at(where_, onto, &format!("{under}{TEST_PRESENCE}/"), bound)?;
        let mut n = 0;
        for test in &admitted {
            let id = loop {
                n += 1;
                let candidate = format!("revert-{tag}-{n}");
                if !taken.contains(&format!("{candidate}.json")) {
                    break candidate;
                }
            };
            let why = format!("the revert of land {tag} removes this test, which that land added; it returns when the land is re-landed with its fix");
            let admission = serde_json::json!({"id": id, "test": test, "date": day, "why": why});
            let text = serde_json::to_string_pretty(&admission).map_err(|e| format!("admission {id}: {e}"))? + "\n";
            entries.push(("100644".to_owned(), blob(where_, &text, bound)?, format!("{under}{TEST_PRESENCE}/{id}.json")));
        }
    }
    if entries.is_empty() {
        return Ok(Books { tree: tree.to_owned(), admitted, kept });
    }
    let tree = with_entries(where_, tree, &entries, bound)?;
    Ok(Books { tree, admitted, kept })
}

/// The (mode, blob, path) of each of `paths` in `rev`, from one `git ls-tree`.
fn entries_at(where_: &Path, rev: &str, paths: &[&str], bound: Duration) -> Result<Vec<(String, String, String)>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["ls-tree", "-z", rev, "--"];
    args.extend_from_slice(paths);
    let ran = git::run(where_, &args, bound, &[]);
    if !ran.ok() {
        return Err(format!("git ls-tree {}: {}", short(rev), ran.err.trim()));
    }
    let mut out = Vec::new();
    for rec in ran.out.split('\0').filter(|r| !r.is_empty()) {
        let (meta, path) = rec.split_once('\t').ok_or_else(|| format!("git ls-tree answered {rec:?}"))?;
        let m: Vec<&str> = meta.split(' ').collect();
        if m.len() != 3 || m[1] != "blob" {
            return Err(format!("git ls-tree answered {rec:?}"));
        }
        out.push((m[0].to_owned(), m[2].to_owned(), path.to_owned()));
    }
    if out.len() != paths.len() {
        return Err(format!("git ls-tree {} found {} of the {} admission files", short(rev), out.len(), paths.len()));
    }
    Ok(out)
}

/// The file names directly under `dir` (ending in '/') in `rev`.
fn names_at(where_: &Path, rev: &str, dir: &str, bound: Duration) -> Result<BTreeSet<String>, String> {
    let ran = git::run(where_, &["ls-tree", "-z", "--name-only", rev, "--", dir], bound, &[]);
    if !ran.ok() {
        return Err(format!("git ls-tree {} {dir}: {}", short(rev), ran.err.trim()));
    }
    Ok(ran.out.split('\0').filter_map(|p| p.strip_prefix(dir)).filter(|n| !n.is_empty()).map(str::to_owned).collect())
}

/// `text` written as a blob; its oid.
fn blob(where_: &Path, text: &str, bound: Duration) -> Result<String, String> {
    let ran = git::run_input(where_, &["hash-object", "-w", "--stdin"], bound, &[], Some(text.as_bytes()));
    let oid = git::py_strip(&ran.out).to_owned();
    if !ran.ok() || !git::is_oid(&oid) {
        return Err(format!("git hash-object: {}", ran.err.trim()));
    }
    Ok(oid)
}

/// `tree` with each (mode, blob, path) entry set, through a private index so no checkout is touched.
fn with_entries(where_: &Path, tree: &str, entries: &[(String, String, String)], bound: Duration) -> Result<String, String> {
    let index = std::env::temp_dir().join(format!("revert-books-{}-{}.index", std::process::id(), &entries[0].1[..12]));
    let index_s = index.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", index_s.as_str())];
    let info: String = entries.iter().map(|(mode, oid, path)| format!("{mode} {oid}\t{path}\n")).collect();
    let steps: [(&[&str], Option<&[u8]>); 3] =
        [(&["read-tree", tree], None), (&["update-index", "--index-info"], Some(info.as_bytes())), (&["write-tree"], None)];
    let mut out = String::new();
    for (args, input) in steps {
        let ran = git::run_input(where_, args, bound, &env, input);
        if !ran.ok() {
            let _ = std::fs::remove_file(&index);
            return Err(format!("git {}: {}", args[0], ran.err.trim()));
        }
        out = git::py_strip(&ran.out).to_owned();
    }
    let _ = std::fs::remove_file(&index);
    if !git::is_oid(&out) {
        return Err(format!("git write-tree answered {out:?}"));
    }
    Ok(out)
}

/// Each `rev:path` blob from one `git cat-file --batch`: its text, or None where it is missing or no blob.
fn blobs(where_: &Path, specs: &[String], bound: Duration) -> Result<Vec<Option<String>>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let input = specs.iter().map(|s| format!("{s}\n")).collect::<String>();
    let (code, out, err) = git::run_bytes(where_, &["cat-file", "--batch"], bound, &[], Some(input.as_bytes()));
    if code != 0 {
        return Err(format!("git cat-file --batch: {}", err.trim()));
    }
    let mut got = Vec::with_capacity(specs.len());
    let mut at = 0;
    for spec in specs {
        let end = out[at..].iter().position(|&b| b == b'\n').map(|i| at + i).ok_or_else(|| format!("git cat-file --batch ended before {spec}"))?;
        let head = String::from_utf8_lossy(&out[at..end]).into_owned();
        at = end + 1;
        let words: Vec<&str> = head.split(' ').collect();
        if words.len() != 3 {
            got.push(None); // "<spec> missing" / "ambiguous"
            continue;
        }
        let size: usize = words[2].parse().map_err(|_| format!("git cat-file --batch header {head:?}"))?;
        let body = out.get(at..at + size).ok_or_else(|| format!("git cat-file --batch cut {spec} short"))?;
        got.push((words[1] == "blob").then(|| String::from_utf8_lossy(body).into_owned()));
        at += size + 1;
    }
    Ok(got)
}

/// "MM-DD" of a UTC instant: an admission's date (checks/admissions.go, ^\d{2}-\d{2}).
fn mmdd(now_s: i64) -> String {
    let (_, m, d) = fleetd_infra::time::civil_from_days(now_s.div_euclid(86_400));
    format!("{m:02}-{d:02}")
}

/// Rust source with comments and literal contents blanked, line for line (checks scanRust's Code): a commented-out
/// `#[test]` is no test, and a bracket inside a string moves no attribute depth.
fn rust_code(src: &str) -> Vec<String> {
    let c: Vec<char> = src.chars().collect();
    let (mut out, mut line) = (Vec::new(), String::new());
    let mut i = 0;
    let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            out.push(std::mem::take(&mut line));
            i += 1;
        } else if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 1;
            i += 2;
            while i < c.len() && depth > 0 {
                if c[i] == '\n' {
                    out.push(std::mem::take(&mut line));
                } else if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 1;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 1;
                }
                i += 1;
            }
        } else if ch == 'r' && (i == 0 || !ident(c[i - 1])) && matches!(c.get(i + 1), Some('"') | Some('#')) {
            let mut j = i + 1;
            while c.get(j) == Some(&'#') {
                j += 1;
            }
            if c.get(j) != Some(&'"') {
                line.push(ch);
                i += 1;
                continue;
            }
            let hashes = j - i - 1;
            line.push_str("r\"");
            i = j + 1;
            while i < c.len() {
                if c[i] == '"' && (0..hashes).all(|k| c.get(i + 1 + k) == Some(&'#')) {
                    i += 1 + hashes;
                    break;
                }
                if c[i] == '\n' {
                    out.push(std::mem::take(&mut line));
                }
                i += 1;
            }
            line.push('"');
        } else if ch == '"' {
            line.push('"');
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' {
                    i += 1;
                } else if c[i] == '\n' {
                    out.push(std::mem::take(&mut line));
                }
                i += 1;
            }
            line.push('"');
            i += 1;
        } else if ch == '\'' && c.get(i + 1) == Some(&'\\') {
            // An escaped char literal ('\'' or '\n'): blank it to its closing quote.
            let mut j = i + 2;
            while j < c.len() && c[j] != '\'' && c[j] != '\n' {
                j += 1;
            }
            line.push_str("' '");
            i = j + 1;
        } else if ch == '\'' && c.get(i + 2) == Some(&'\'') {
            line.push_str("' '");
            i += 3;
        } else {
            line.push(ch);
            i += 1;
        }
    }
    out.push(line);
    out
}

/// checks skipvacuity.go svFn: an optionally pub, const or async fn's name at the start of a code line.
fn fn_name(code: &str) -> Option<String> {
    let mut s = code.trim_start();
    if let Some(rest) = s.strip_prefix("pub") {
        if let Some(r) = rest.strip_prefix('(') {
            s = r.split_once(')')?.1.trim_start();
        } else if rest.starts_with(char::is_whitespace) {
            s = rest.trim_start();
        }
    }
    for word in ["const", "async"] {
        if let Some(rest) = s.strip_prefix(word).filter(|r| r.starts_with(char::is_whitespace)) {
            s = rest.trim_start();
        }
    }
    let rest = s.strip_prefix("fn").filter(|r| r.starts_with(char::is_whitespace))?.trim_start();
    let name: String = rest.chars().take_while(|ch| ch.is_alphanumeric() || *ch == '_').collect();
    (!name.is_empty() && !name.starts_with(|ch: char| ch.is_ascii_digit())).then_some(name)
}

/// checks credittooth.go splitLeadingAttrs: the code after zero or more leading `#[...]` attributes.
fn after_attrs(s: &str) -> &str {
    let b = s.as_bytes();
    let mut i = 0;
    loop {
        while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            i += 1;
        }
        if i + 1 >= b.len() || b[i] != b'#' || b[i + 1] != b'[' {
            return &s[i..];
        }
        let (mut depth, mut in_str, mut j) = (0i32, false, i + 1);
        let mut closed = false;
        while j < b.len() {
            let ch = b[j];
            if in_str {
                if ch == b'\\' {
                    j += 1;
                } else if ch == b'"' {
                    in_str = false;
                }
            } else if ch == b'"' {
                in_str = true;
            } else if ch == b'[' {
                depth += 1;
            } else if ch == b']' {
                depth -= 1;
                if depth == 0 {
                    j += 1;
                    closed = true;
                    break;
                }
            }
            j += 1;
        }
        if !closed {
            return &s[i..];
        }
        i = j;
    }
}

/// testpresence.go tpRustTestAttr: `#[test]`, `#[tokio::test]`, any path ending in `test` with optional arguments; the rest of
/// the line after it.
fn test_attr(code: &str) -> Option<&str> {
    let mut s = code.strip_prefix("#[")?;
    loop {
        let n = s.find(|ch: char| !(ch.is_alphanumeric() || ch == '_')).unwrap_or(s.len());
        if n == 0 || s.starts_with(|ch: char| ch.is_ascii_digit()) {
            return None;
        }
        let (word, rest) = s.split_at(n);
        if let Some(r) = rest.strip_prefix("::") {
            s = r;
            continue;
        }
        if word != "test" {
            return None;
        }
        let mut rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix('(') {
            rest = r.split_once(')')?.1.trim_start();
        }
        return rest.strip_prefix(']').map(str::trim_start);
    }
}

fn bracket_delta(code: &str) -> i32 {
    code.matches('[').count() as i32 - code.matches(']').count() as i32
}

/// testpresence.go tpRustTests: each test attribute's fn, on the attribute line or the next code line.
fn rust_tests(src: &str) -> Vec<String> {
    if !src.contains("test") {
        return Vec::new();
    }
    let all = rust_code(src);
    let mut out = Vec::new();
    for i in 0..all.len() {
        let Some(rest) = test_attr(all[i].trim()) else { continue };
        let mut depth = 0;
        if !rest.is_empty() {
            let tail = after_attrs(rest).trim();
            if !tail.is_empty() {
                if let Some(f) = fn_name(tail) {
                    out.push(f);
                    continue;
                }
                if !tail.starts_with("#[") {
                    continue;
                }
                depth = bracket_delta(&all[i]).max(0);
            }
        }
        for line in all.iter().take((i + 17).min(all.len())).skip(i + 1) {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if depth > 0 {
                depth = (depth + bracket_delta(line)).max(0);
                continue;
            }
            if t.starts_with("#[") {
                let tail = after_attrs(line).trim();
                if !tail.is_empty() {
                    if let Some(f) = fn_name(tail) {
                        out.push(f);
                        break;
                    }
                    depth = bracket_delta(line).max(0);
                }
                continue;
            }
            if let Some(f) = fn_name(line) {
                out.push(f);
            }
            break;
        }
    }
    out
}

/// testpresence.go tpPythonTests: each `def test*(` at any indent.
fn python_tests(src: &str) -> Vec<String> {
    src.lines()
        .filter_map(|l| {
            let rest = l.trim_start().strip_prefix("def")?;
            let rest = rest.strip_prefix(char::is_whitespace)?.trim_start();
            let name: String = rest.chars().take_while(|ch| ch.is_alphanumeric() || *ch == '_').collect();
            (name.starts_with("test") && rest[name.len()..].trim_start().starts_with('(')).then_some(name)
        })
        .collect()
}

/// testpresence.go tpGoTests: each `func Test*(` in a _test.go file.
fn go_tests(f: &str, src: &str) -> Vec<String> {
    if !f.ends_with("_test.go") {
        return Vec::new();
    }
    src.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("func")?.strip_prefix(char::is_whitespace)?.trim_start();
            let name: String = rest.chars().take_while(|ch| ch.is_alphanumeric() || *ch == '_').collect();
            (name.starts_with("Test") && rest[name.len()..].trim_start().starts_with('(')).then_some(name)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scanner_reads_test_identities_as_testpresence_go_does() {
        let src = "#[test]\nfn plain() {}\n// #[test]\n// fn commented() {}\n#[tokio::test]\nasync fn asynced() {}\n#[test] fn one_line() {}\n#[test]\n#[ignore = \"slow ] [\"]\npub fn attributed() {}\n#[test]\n#[cfg_attr(\n    x,\n    ignore\n)]\nfn multi_line_attr() {}\nfn helper() {}\n/* #[test]\nfn blocked() {} */\nconst S: &str = \"#[test]\\nfn in_string() {}\";\n";
        assert_eq!(rust_tests(src), ["plain", "asynced", "one_line", "attributed", "multi_line_attr"]);
        assert_eq!(python_tests("def test_a(x):\n    pass\n  def test_b (self):\ndef helper():\n# def test_c():\n"), ["test_a", "test_b"]);
        assert_eq!(go_tests("x_test.go", "func TestA(t *testing.T) {}\nfunc helper() {}\n"), ["TestA"]);
        assert!(go_tests("x.go", "func TestA(t *testing.T) {}\n").is_empty());
        assert_eq!(mmdd(1_797_008_858), "12-11");
    }
}
