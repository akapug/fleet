//! Writes tests/suite.rs's module list: one `#[path] mod` for every `tests/*.rs` but suite.rs itself, sorted by name, into OUT_DIR/suite_mods.rs, which suite.rs `include!`s.

use std::path::Path;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=tests");
    let manifest_dir = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR")).to_path_buf();
    let dir = manifest_dir.join("tests");
    let own_targets = declared_targets(manifest_dir.as_path());
    let hand_named = hand_named_modules(&dir.join("suite.rs"));
    let mut stems: Vec<String> = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap_or_else(|e| panic!("{}: {e}", dir.display())).path(); // fail-open-allow: a build script, no fleetd-infra; an unreadable tests/ stops the build
        if !path.is_file() || path.extension().and_then(|x| x.to_str()) != Some("rs") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_else(|| panic!("{}: not UTF-8", path.display()));
        // Skip this file's own name AND every file the manifest declares as its own [[test]] target (quickjs_fact_leak
        // carries its own global allocator, so it cannot also live inside this binary; the others are declared for the
        // same reason). Only the files nothing declares belong in the generated list.
        // Skip, too, every stem suite.rs already names with its own `mod STEM;` line (a test main added to the hand list
        // while this list was being made generated): one module, never two, so no test runs twice.
        if stem == "suite" || own_targets.contains(stem) || hand_named.contains(stem) {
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

/// Every module suite.rs declares by hand at the start of a line (`mod STEM;`, after any `#[path]` line): the generated
/// list must not declare it again.
fn hand_named_modules(suite: &Path) -> std::collections::HashSet<String> {
    let text = fs::read_to_string(suite).unwrap_or_default(); // fail-open-allow: a build script, no fleetd-infra; an unreadable suite.rs names nothing by hand
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("mod ").and_then(|r| r.strip_suffix(';')).map(|s| s.trim().to_owned()))
        .collect()
}

/// The `name` of every `[[test]]` target the manifest declares: those files are compiled as their own binaries and must
/// not also be modules of this suite (a second `#[global_allocator]` cannot compile, and a duplicate `mod` would run
/// every test twice).
fn declared_targets(manifest_dir: &Path) -> std::collections::HashSet<String> {
    let text = fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap_or_default(); // fail-open-allow: a build script, no fleetd-infra; an unreadable manifest just skips nothing
    let mut out = std::collections::HashSet::new();
    let mut in_test = false;
    for line in text.lines() {
        let t = line.trim();
        if t == "[[test]]" { in_test = true; continue; }
        if t.starts_with('[') { in_test = false; continue; }
        if in_test {
            if let Some(rest) = t.strip_prefix("name") {
                if let Some(v) = rest.split('=').nth(1) {
                    out.insert(v.trim().trim_matches('"').to_owned());
                }
            }
        }
    }
    out
}
