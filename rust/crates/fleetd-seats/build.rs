//! Writes tests/suite.rs's module list: one `#[path] mod` for every `tests/*.rs` but suite.rs itself, sorted by name, into OUT_DIR/suite_mods.rs, which suite.rs `include!`s.

use std::path::Path;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=tests");
    let dir = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR")).join("tests");
    let mut stems: Vec<String> = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.unwrap_or_else(|e| panic!("{}: {e}", dir.display())).path(); // fail-open-allow: a build script, no fleetd-infra; an unreadable tests/ stops the build
        if !path.is_file() || path.extension().and_then(|x| x.to_str()) != Some("rs") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_else(|| panic!("{}: not UTF-8", path.display()));
        if stem == "suite" {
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
