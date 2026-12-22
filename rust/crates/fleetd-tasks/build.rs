//! Writes tests/suite.rs's module list: one `#[path] mod` for every `tests/*.rs` that no other test target claims, sorted by name, into OUT_DIR/suite_mods.rs, which suite.rs `include!`s.
//!
//! Every other [[test]] target the manifest declares is a binary of its own, and the `mod` lines in its file are a
//! deliberate placement: the sibling suites (suite_b, suite_c, suite_d) for cargo-test-par packing, and the lone
//! binaries (memory.rs, file_opens.rs) for a tooth that must be the only one in its process. build.rs reads every
//! declared target's file, collects the stems it names, and leaves those out of suite.rs's list, so a test lives in
//! exactly one binary. Reading only suite_*.rs put union_memory (its own allocator counting every thread's bytes)
//! and prior_hotfix_1bbc15b6df6c (an inotify count that is exact only with no other thread) into suite as well,
//! where they failed 20 of 20 while passing in their own binaries.
//!
//! checks/unwired.go and ledger/owed_census.py read a suite that includes suite_mods.rs as naming every tests/*.rs.

use std::collections::HashSet;
use std::path::Path;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=tests");
    let manifest_dir = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR")).to_path_buf();
    let dir = manifest_dir.join("tests");
    let targets = declared_targets(manifest_dir.as_path());
    let own_targets: HashSet<String> = targets.iter().map(|(name, _)| name.clone()).collect();
    let claimed = claimed_by_other_targets(manifest_dir.as_path(), &targets);
    let mut stems: Vec<String> = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap_or_else(|e| panic!("{}: {e}", dir.display())).path(); // fail-open-allow: a build script, no fleetd-infra; an unreadable tests/ stops the build
        if !path.is_file() || path.extension().and_then(|x| x.to_str()) != Some("rs") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_else(|| panic!("{}: not UTF-8", path.display()));
        // Skip this file's own name, every suite_* sibling and every file the manifest declares as its own [[test]]
        // target (each is its own binary), and every file one of those targets names as a module (the placement claims
        // read above). Only the files nothing declares and no other target claims belong in the generated list.
        if stem == "suite" || stem.starts_with("suite_") || own_targets.contains(stem) || claimed.contains(stem) {
            continue;
        }
        let ident = stem.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        assert!(ident, "tests/{stem}.rs: its stem is not a Rust module name; rename the file (letters, digits, '_')");
        stems.push(stem.to_owned());
    }
    stems.sort();
    let mut out = String::new();
    for stem in &stems {
        let file = dir.join(format!("{stem}.rs"));
        let file = file.to_str().unwrap_or_else(|| panic!("{}: not UTF-8", file.display()));
        out.push_str(&format!("#[path = {file:?}]\n"));
        // A settings tooth's file is ledger-bound to its key with each '.' written '__' (ledger/row_checks.py), which
        // is not snake case.
        if stem.contains("__") || stem.chars().any(|c| c.is_ascii_uppercase()) {
            out.push_str("#[allow(non_snake_case)]\n");
        }
        out.push_str(&format!("mod {stem};\n"));
    }
    let dest = Path::new(&env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("suite_mods.rs");
    fs::write(&dest, out).unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
}

/// The `name` and `path` of every `[[test]]` target the manifest declares: those files are compiled as their own binaries
/// and must not also be modules of this suite (a second `#[global_allocator]` cannot compile, and a duplicate `mod`
/// would run every test twice). A target with no `path` is `tests/<name>.rs`, as Cargo reads it.
fn declared_targets(manifest_dir: &Path) -> Vec<(String, String)> {
    let text = fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap_or_default(); // fail-open-allow: a build script, no fleetd-infra; an unreadable manifest just skips nothing
    let mut out: Vec<(String, String)> = Vec::new();
    let mut current: Option<(Option<String>, Option<String>)> = None;
    fn close(t: &mut Option<(Option<String>, Option<String>)>, out: &mut Vec<(String, String)>) {
        if let Some((Some(name), path)) = t.take() {
            let path = path.unwrap_or_else(|| format!("tests/{name}.rs"));
            out.push((name, path));
        }
    }
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            close(&mut current, &mut out);
            if t == "[[test]]" { current = Some((None, None)); }
            continue;
        }
        let Some((name, path)) = current.as_mut() else { continue };
        let value = || t.split_once('=').map(|(_, v)| v.trim().trim_matches('"').to_owned());
        if t.starts_with("name") && t[4..].trim_start().starts_with('=') {
            *name = value();
        } else if t.starts_with("path") && t[4..].trim_start().starts_with('=') {
            *path = value();
        }
    }
    close(&mut current, &mut out);
    out
}

/// Every stem a declared [[test]] target other than suite.rs names as a module: the deliberate placement suite.rs must
/// not repeat (a sibling suite's packing, or a lone binary's tooth that must have its process to itself).
/// A `#[path = "...rs"]` attribute claims its `mod` only when the path is the flat `<stem>.rs` file beside the target (a
/// path into a subdirectory names a helper, not a tests/ file); a bare `mod name;` claims `tests/name.rs`. Other
/// attributes between `#[path]` and its `mod` (`#[cfg(...)]`, `#[allow(...)]`) keep the pending path.
fn claimed_by_other_targets(manifest_dir: &Path, targets: &[(String, String)]) -> HashSet<String> {
    let mut out = HashSet::new();
    for (_, rel) in targets {
        let path = manifest_dir.join(rel);
        if path.file_stem().and_then(|s| s.to_str()) == Some("suite") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        let text = match fs::read_to_string(&path) { // fail-open-allow: a build script, no fleetd-infra; an unreadable target file claims nothing
            Ok(t) => t,
            Err(_) => continue,
        };
        let mut pending_path: Option<String> = None;
        for line in text.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("#[path") {
                if let Some(v) = rest.split('=').nth(1) {
                    pending_path = Some(v.trim().trim_end_matches(']').trim().trim_matches('"').to_owned());
                }
                continue;
            }
            if t.starts_with("#[") {
                continue;
            }
            if let Some(rest) = t.strip_prefix("mod ") {
                let ident = rest.trim_end_matches(';').trim();
                let flat = match &pending_path {
                    Some(p) => p.as_str() == format!("{ident}.rs"),
                    None => true,
                };
                if flat && !ident.is_empty() && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    out.insert(ident.to_owned());
                }
            }
            pending_path = None;
        }
    }
    out
}
