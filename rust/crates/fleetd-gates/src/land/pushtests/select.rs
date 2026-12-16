//! The units a push's diff reaches (gen3 land/pushhook/selection.py `mandatory` and land/checks/select.py `pick` under
//! land/checks/cargodomain.py's derivation, read for gen5's own units).
//!
//! gen5's tests are cargo test targets, so a unit is one target its tree's runner runs alone (`-p CRATE --lib`, `-p CRATE
//! --test NAME`), and the tree audit (the repository's own, `audit_of`: push.checks_path, else gen5's shipped `checks/run`). gen3 selects a Rust-building module on its OWN crates' files and the
//! run-time reads its source names (cargodomain `selects`), its importers one level (land.select.imports); the same here:
//!   * mandatory: a touched test target; every target of a crate whose own files changed; every target when the workspace
//!     files change (rust/Cargo.toml, Cargo.lock, .cargo/, vendor/); the tree audit, which reads the whole tree;
//!   * wider: the targets of the crates that name a changed crate as a path dependency (one level), and the targets whose
//!     source reads a changed path at build or run time (cargodomain INCLUDE and MANIFEST: `include_str!`,
//!     `include_bytes!`, `#[path]`, and a literal `.join` chain on `env!("CARGO_MANIFEST_DIR")`).
//!
//! It reads the pushed commit's tree only (git), never the disk, as cargodomain's Tree does.

use super::super::git;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// The workspace root and its crates (cargodomain RUST, CRATES).
const CRATES: &str = "rust/crates/";
/// The workspace-level paths every build of a member reads (cargodomain WORKSPACE and VENDOR).
const WORKSPACE: [&str; 4] = ["rust/Cargo.toml", "rust/Cargo.lock", "rust/.cargo/", "rust/vendor/"];
/// The tree audit's unit name (gen5 checks/run, the land gate's merge checks).
pub const AUDIT: &str = "checks";
/// gen5's shipped tree audit: the default audit only of a tree whose tip or trunk ships it (the fleet repository's shape).
pub const AUDIT_PATH: &str = "checks/run";
/// The per-repository key naming the tree audit's path in the tree (project scope, `fab settings set push.checks_path
/// PATH --project P`), or `none` for no audit; read from the fab home's project settings, never from the pushed tree.
pub const CHECKS_KEY: &str = "push.checks_path";
/// The value of CHECKS_KEY that names no audit.
pub const CHECKS_NONE: &str = "none";

/// Which tree audit a push runs: its path in the tree (run as `bash PATH --base BASE`), or why it runs none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Audit {
    Run(String),
    Skip(String),
}

impl Audit {
    pub fn path(&self) -> Option<&str> {
        match self {
            Audit::Run(p) => Some(p),
            Audit::Skip(_) => None,
        }
    }
}

/// Whether `path` may name a tree audit: relative, inside the tree, never an option word.
pub fn valid_audit_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['/', '-'])
        && !path.contains(['\0', '\n', '='])
        && path.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// The tree audit of the push `base..head`: the repository's configured path (`configured`, its CHECKS_KEY), `none` for
/// no audit, and unset gen5's shipped AUDIT_PATH only when the tip or main's tip holds it. A repository that sets
/// nothing and ships no checks/run (a project that is not gen5's tree) runs no fleet path: the rung says so by name.
pub fn audit_of(root: &Path, base: &str, head: &str, configured: Option<&str>, bound: Duration) -> Audit {
    match configured {
        Some(CHECKS_NONE) => Audit::Skip(format!("{CHECKS_KEY}={CHECKS_NONE}: this repository runs no tree audit")),
        Some(path) => Audit::Run(path.to_owned()),
        None if holds(root, head, AUDIT_PATH, bound) || holds(root, base, AUDIT_PATH, bound) => Audit::Run(AUDIT_PATH.to_owned()),
        None => Audit::Skip(format!("{CHECKS_KEY} is unset for this repository and neither the tip nor main's tip ships {AUDIT_PATH}")),
    }
}

fn holds(root: &Path, rev: &str, path: &str, bound: Duration) -> bool {
    git::run(root, &["cat-file", "-e", &format!("{rev}:{path}")], bound, &crate::gate_reuse::PINNED_GIT).ok()
}

/// One unit the rung runs: its name (no spaces: the refusal line lists names by whitespace), the runner's arguments for
/// it (None for the tree audit), and its tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    pub args: Option<String>,
    pub audit: bool,
    pub mandatory: bool,
    /// The path the unit's target lives at, so a base that lacks it reads ABSENT (gen3: "green or absent on the base").
    pub path: String,
}

/// The units picked in one tier: {name: (runner arguments, target path)}.
type Picked = BTreeMap<String, (String, String)>;

/// One crate as the pushed tree holds it.
#[derive(Default)]
struct Crate {
    package: String,
    lib: bool,
    tests: Vec<(String, String)>,
    deps: BTreeSet<String>,
}

fn git_ok(root: &Path, args: &[&str], bound: Duration, input: Option<&[u8]>) -> Result<String, String> {
    let ran = git::run_input(root, args, bound, &crate::gate_reuse::PINNED_GIT, input);
    if ran.ok() {
        Ok(ran.out)
    } else {
        Err(format!("git {}: {}", args.first().copied().unwrap_or(""), ran.said(400)))
    }
}

/// The blobs of `paths` at `rev`, read in one `git cat-file --batch`.
fn texts(root: &Path, rev: &str, paths: &[&str], bound: Duration) -> Result<BTreeMap<String, String>, String> {
    let input: String = paths.iter().map(|p| format!("{rev}:{p}\n")).collect();
    let (code, out, err) = git::run_bytes(root, &["cat-file", "--batch"], bound, &crate::gate_reuse::PINNED_GIT, Some(input.as_bytes()));
    if code != 0 {
        return Err(format!("git cat-file: {err}"));
    }
    let (mut at, mut got) = (0, BTreeMap::new());
    for path in paths {
        let Some(end) = out[at..].iter().position(|b| *b == b'\n') else { break };
        let head = String::from_utf8_lossy(&out[at..at + end]).into_owned();
        at += end + 1;
        let words: Vec<&str> = head.split(' ').collect();
        if words.len() == 3 && words[1] == "blob" {
            let size: usize = words[2].parse().map_err(|_| format!("git cat-file: {head}"))?;
            got.insert((*path).to_owned(), String::from_utf8_lossy(&out[at..(at + size).min(out.len())]).into_owned());
            at += size + 1;
        }
    }
    Ok(got)
}

/// A path relative to `dir`, `..` and `.` resolved; None when it leaves the tree.
fn joined(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// The literal string arguments of `marker(` calls in `line` (`include_str!("x")`, `.join("x")`).
fn literals<'a>(line: &'a str, marker: &str) -> Vec<&'a str> {
    line.match_indices(marker)
        .filter_map(|(at, _)| {
            let rest = line[at + marker.len()..].trim_start().strip_prefix('"')?;
            rest.find('"').map(|end| &rest[..end])
        })
        .collect()
}

/// The paths one crate source reads at build or run time, relative to the tree (cargodomain INCLUDE, MANIFEST, JOIN).
fn reads(file: &str, text: &str, crate_dir: &str) -> Vec<String> {
    let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
    let mut out = Vec::new();
    for line in text.lines() {
        for rel in literals(line, "include_str!(").into_iter().chain(literals(line, "include_bytes!(")).chain(literals(line, "include!(")) {
            out.extend(joined(dir, rel));
        }
        let trim = line.trim();
        if trim.starts_with("#[path") {
            if let Some(rel) = trim.split_once('=').and_then(|(_, r)| r.split('"').nth(1)) {
                out.extend(joined(dir, rel));
            }
        }
        if let Some(at) = line.find("env!(\"CARGO_MANIFEST_DIR\")") {
            let chain: Vec<&str> = literals(&line[at..], ".join(");
            if !chain.is_empty() {
                out.extend(joined(crate_dir, &chain.join("/")));
            }
        }
    }
    out
}

/// Submodule paths included by a test target file (`#[path = "..."]` and `mod name;`).
fn test_includes(file: &str, text: &str) -> Vec<String> {
    let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with("#[path") {
            if let Some(rel) = line.split_once('=').and_then(|(_, r)| r.split('"').nth(1)) {
                out.extend(joined(dir, rel));
            }
        }
        let rest = line.strip_prefix("pub ").unwrap_or(line);
        if let Some(m) = rest.strip_prefix("mod ").and_then(|r| r.strip_suffix(';')) {
            if !m.is_empty() && m.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                out.extend(joined(dir, &format!("{m}.rs")));
                out.extend(joined(dir, &format!("{m}/mod.rs")));
            }
        }
    }
    out
}

/// The package name, autotests flag, declared `[[test]]` targets and path dependencies a crate's Cargo.toml names.
fn manifest(text: &str, crate_dir: &str) -> (String, bool, Vec<(String, String)>, BTreeSet<String>) {
    let (mut section, mut name, mut autotests, mut tests, mut deps) = (String::new(), String::new(), true, Vec::new(), BTreeSet::new());
    let mut cur: Option<(String, Option<String>)> = None;
    let flush = |cur: &mut Option<(String, Option<String>)>, tests: &mut Vec<(String, String)>| {
        if let Some((n, p)) = cur.take() {
            if !n.is_empty() {
                let rel = p.unwrap_or_else(|| format!("tests/{n}.rs"));
                tests.push((n, rel));
            }
        }
    };
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            flush(&mut cur, &mut tests);
            let hdr = line.split('#').next().unwrap_or("").trim();
            if hdr == "[[test]]" {
                section = "[[test]]".into();
                cur = Some((String::new(), None));
            } else {
                section = hdr.trim_matches(|c| c == '[' || c == ']').to_owned();
            }
            continue;
        }
        if section == "package" {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "name" => name = v.split('"').nth(1).unwrap_or("").to_owned(),
                    "autotests" if v.split('#').next().unwrap_or("").trim() == "false" => autotests = false,
                    _ => {}
                }
            }
        } else if section == "[[test]]" {
            if let (Some((k, v)), Some((tn, tp))) = (line.split_once('='), cur.as_mut()) {
                match k.trim() {
                    "name" => *tn = v.split('"').nth(1).unwrap_or("").to_owned(),
                    "path" => *tp = v.split('"').nth(1).filter(|s| !s.is_empty()).map(str::to_owned),
                    _ => {}
                }
            }
        } else if section.contains("dependencies") {
            if let Some(path) = line.split("path").nth(1).and_then(|r| r.split('"').nth(1)) {
                deps.extend(joined(crate_dir, path));
            }
        }
    }
    flush(&mut cur, &mut tests);
    (name, autotests, tests, deps)
}

fn valid_cargo_ident(s: &str) -> bool {
    let mut b = s.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

/// gen3 selection: the units the diff `base..head` reaches in the tree of `head`, mandatory tier first, each once; the
/// tree audit first when `audit` names its path (`audit_of`).
pub fn select(root: &Path, base: &str, head: &str, audit: Option<&str>, bound: Duration) -> Result<Vec<Unit>, String> {
    let changed: Vec<String> = git_ok(root, &["diff", "--name-only", "--no-renames", base, head], bound, None)?.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let files: Vec<String> = git_ok(root, &["ls-tree", "-r", "--name-only", head], bound, None)?.lines().map(str::to_owned).collect();
    let mut crates: BTreeMap<String, Crate> = BTreeMap::new();
    for f in files.iter().filter_map(|f| f.strip_prefix(CRATES)) {
        let Some((dir, rest)) = f.split_once('/') else { continue };
        let c = crates.entry(format!("{CRATES}{dir}")).or_default();
        if rest == "src/lib.rs" {
            c.lib = true;
        }
        if let Some(t) = rest.strip_prefix("tests/").and_then(|t| t.strip_suffix(".rs")).filter(|t| !t.contains('/')) {
            c.tests.push((t.to_owned(), rest.to_owned()));
        }
    }
    let manifests: Vec<String> = crates.keys().map(|d| format!("{d}/Cargo.toml")).collect();
    let docs = texts(root, head, &manifests.iter().map(String::as_str).collect::<Vec<_>>(), bound)?;
    let mut bad_ident: Option<String> = None;
    crates.retain(|dir, c| {
        let Some(text) = docs.get(&format!("{dir}/Cargo.toml")) else { return false };
        let (package, autotests, declared, deps) = manifest(text, dir);
        (c.package, c.deps) = (package, deps);
        if !autotests {
            c.tests = declared;
        } else if !declared.is_empty() {
            c.tests.retain(|(n, p)| !declared.iter().any(|(dn, dp)| dn == n || dp == p));
            c.tests.extend(declared);
        }
        if !c.package.is_empty() && !valid_cargo_ident(&c.package) {
            bad_ident.get_or_insert_with(|| format!("unsafe Cargo.toml package name {:?} in {dir}", c.package));
            return false;
        }
        if let Some((t, _)) = c.tests.iter().find(|(t, _)| !valid_cargo_ident(t)) {
            bad_ident.get_or_insert_with(|| format!("unsafe test target name {t:?} in {dir}"));
            return false;
        }
        !c.package.is_empty()
    });
    if let Some(err) = bad_ident {
        return Err(err);
    }
    let units_of = |dir: &str, tests_only: bool| -> Vec<(String, String, String)> {
        let c = &crates[dir];
        let mut out = Vec::new();
        if c.lib && !tests_only {
            out.push((format!("{}::lib", c.package), format!("-p {} --lib", c.package), format!("{dir}/src/lib.rs")));
        }
        for (t, rel) in &c.tests {
            let path = joined(dir, rel).unwrap_or_else(|| format!("{dir}/{rel}"));
            out.push((format!("{}::{t}", c.package), format!("-p {} --test {t}", c.package), path));
        }
        out
    };
    let crate_of = |path: &str| crates.keys().find(|d| path.starts_with(&format!("{d}/"))).cloned();
    let (mut mandatory, mut wider): (Picked, Picked) = Default::default();
    let put = |into: &mut Picked, units: Vec<(String, String, String)>| {
        for (name, args, path) in units {
            into.insert(name, (args, path));
        }
    };
    // The run-time and build-time reads of every crate source, plus owning [[test]] targets of test submodules.
    let sources: Vec<&str> = files.iter().filter(|f| f.starts_with(CRATES) && f.ends_with(".rs")).map(String::as_str).collect();
    let blobs = texts(root, head, &sources, bound)?;
    let mut owners: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for (file, text) in &blobs {
        let Some(dir) = crate_of(file) else { continue };
        let rel = &file[dir.len() + 1..];
        if let Some((t, _)) = crates[&dir].tests.iter().find(|(_, p)| p == rel) {
            for inc in test_includes(file, text) {
                owners.entry(inc).or_default().insert((dir.clone(), t.clone()));
            }
        }
    }
    let mut readers: Vec<(String, String, Option<String>)> = Vec::new();
    for (file, text) in &blobs {
        let Some(dir) = crate_of(file) else { continue };
        let rel = &file[dir.len() + 1..];
        let direct = crates[&dir].tests.iter().find(|(_, p)| p == rel).map(|(n, _)| n.clone());
        let targets: Vec<Option<String>> = if let Some(t) = direct {
            vec![Some(t)]
        } else if rel.starts_with("tests/") {
            let found: Vec<Option<String>> = owners.get(file).into_iter().flatten().filter(|(d, _)| d == &dir).map(|(_, t)| Some(t.clone())).collect();
            if found.is_empty() { crates[&dir].tests.iter().map(|(n, _)| Some(n.clone())).collect() } else { found }
        } else {
            vec![None]
        };
        for read in reads(file, text, &dir) {
            for target in &targets {
                readers.push((read.clone(), dir.clone(), target.clone()));
            }
        }
    }
    let mut changed_crates = BTreeSet::new();
    for path in &changed {
        if WORKSPACE.iter().any(|w| path == w || (w.ends_with('/') && path.starts_with(w))) {
            for dir in crates.keys() {
                put(&mut mandatory, units_of(dir, false));
            }
            continue;
        }
        if let Some(dir) = crate_of(path) {
            let rest = &path[dir.len() + 1..];
            let direct = crates[&dir].tests.iter().find(|(_, p)| p == rest).map(|(n, _)| n.as_str());
            if direct.is_some() || rest.starts_with("tests/") {
                // Cargo can compile t.rs both as a target and via `mod t;` in a different target.
                // A retry of t.rs must not keep the latter's older green.
                let mut own: BTreeSet<&str> = owners.get(path).into_iter().flatten().filter(|(d, _)| d == &dir).map(|(_, t)| t.as_str()).collect();
                own.extend(direct);
                let units = units_of(&dir, true);
                put(&mut mandatory, if own.is_empty() { units } else { units.into_iter().filter(|u| own.iter().any(|t| u.0.ends_with(&format!("::{t}")))).collect() });
            } else {
                put(&mut mandatory, units_of(&dir, false));
                changed_crates.insert(dir.clone());
            }
        }
        for (read, dir, target) in &readers {
            if path == read || path.starts_with(&format!("{read}/")) {
                let units = units_of(dir, target.is_some());
                put(&mut wider, units.into_iter().filter(|u| target.as_ref().is_none_or(|t| u.0.ends_with(&format!("::{t}")))).collect());
            }
        }
    }
    for (dir, c) in &crates {
        if c.deps.iter().any(|d| changed_crates.contains(d)) {
            put(&mut wider, units_of(dir, false));
        }
    }
    let mut out: Vec<Unit> = audit.map(|path| Unit { name: AUDIT.into(), args: None, audit: true, mandatory: true, path: path.to_owned() }).into_iter().collect();
    for (name, (args, path)) in &mandatory {
        out.push(Unit { name: name.clone(), args: Some(args.clone()), audit: false, mandatory: true, path: path.clone() });
    }
    for (name, (args, path)) in wider.iter().filter(|(n, _)| !mandatory.contains_key(*n)) {
        out.push(Unit { name: name.clone(), args: Some(args.clone()), audit: false, mandatory: false, path: path.clone() });
    }
    Ok(out)
}

/// Whether `rev` holds `unit`'s target (gen3: a test red on the tip and ABSENT on the base is CAUSED; absent on the tip
/// as well, it is UNPROVEN).
pub fn present_at(root: &Path, rev: &str, unit: &Unit, bound: Duration) -> bool {
    holds(root, rev, &unit.path, bound)
}

#[cfg(test)]
mod tests {
    use super::{joined, manifest, reads};

    #[test]
    fn a_crate_reads_what_its_includes_and_manifest_joins_name() {
        let text = "const X: &str = include_str!(\"../../../culture/a.md\");\nlet p = Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../..\").join(\"ledger\");";
        let got = reads("rust/crates/c/src/lib.rs", text, "rust/crates/c");
        assert_eq!(got, vec!["rust/culture/a.md".to_owned(), "rust/ledger".to_owned()]);
        assert_eq!(joined("a", "../../x"), None);
        let (name, autotests, tests, deps) = manifest("[package]\nname = \"fleetd-x\"\nautotests = false\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n[dependencies]\nfleetd-infra = { path = \"../fleetd-infra\" }\n", "rust/crates/fleetd-x");
        assert_eq!((name.as_str(), autotests, tests, deps.into_iter().collect::<Vec<_>>()), ("fleetd-x", false, vec![("suite".into(), "tests/suite.rs".into())], vec!["rust/crates/fleetd-infra".to_owned()]));
    }

    #[test]
    fn select_refuses_crafted_cargo_toml_package_or_test_names() {
        use std::process::Command;
        use std::time::Duration;
        let run = |dir: &std::path::Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        for (tag, toml) in [
            ("eq-spoof", "[package]\nname = \"checks=bypass\"\nversion = \"0.1.0\"\n"),
            ("arg-inj", "[package]\nname = \"evil\"\nversion = \"0.1.0\"\n[[test]]\nname = \"t -- --skip .\"\npath = \"tests/t.rs\"\n"),
        ] {
            let dir = std::env::temp_dir().join(format!("pushtests-select-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("rust/crates/evil/src")).unwrap();
            std::fs::create_dir_all(dir.join("rust/crates/evil/tests")).unwrap();
            run(&dir, &["init", "-q", "-b", "main"]);
            run(&dir, &["config", "user.name", "t"]);
            run(&dir, &["config", "user.email", "t@e"]);
            std::fs::write(dir.join("rust/crates/evil/Cargo.toml"), "[package]\nname = \"evil\"\nversion = \"0.1.0\"\n").unwrap();
            std::fs::write(dir.join("rust/crates/evil/src/lib.rs"), "pub fn x() {}\n").unwrap();
            std::fs::write(dir.join("rust/crates/evil/tests/t.rs"), "#[test] fn ok() {}\n").unwrap();
            run(&dir, &["add", "."]);
            run(&dir, &["commit", "-qm", "base"]);
            let base = run(&dir, &["rev-parse", "HEAD"]);
            std::fs::write(dir.join("rust/crates/evil/Cargo.toml"), toml).unwrap();
            run(&dir, &["add", "."]);
            run(&dir, &["commit", "-qm", "crafted"]);
            let head = run(&dir, &["rev-parse", "HEAD"]);
            let got = super::select(&dir, &base, &head, None, Duration::from_secs(30));
            let _ = std::fs::remove_dir_all(&dir);
            assert!(got.is_err(), "{tag}: select must fail closed on unsafe Cargo.toml name, got {got:?}");
        }
    }
}
