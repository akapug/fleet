//! Writes tests/settings_read.rs's cases: one `#[test]` per key the shipped Fleet and fab catalogs declare
//! (src/settings/shipped_fleet.json, shipped_fab.json), named by the key with each `.` written `__`. A key added to a
//! catalog is covered by the next build with no hand edit; ledger/row_checks.py binds each setting row to its case.
//! Each case is `#[ignore = "verdict-only"]`: it is a row verdict (a key no gen5 source reads FAILs by design until its
//! reader is wired or the setting dropped), so the land gate's workspace run skips it and the verdict run
//! (scripts/ledger-regen, run_named_tests) runs the target with --include-ignored.

use std::collections::BTreeMap;
use std::path::Path;
use std::{env, fs};

const CATALOGS: [&str; 2] = ["src/settings/shipped_fleet.json", "src/settings/shipped_fab.json"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut cases: BTreeMap<String, String> = BTreeMap::new();
    for rel in CATALOGS {
        println!("cargo:rerun-if-changed={rel}");
        let raw = fs::read_to_string(rel).unwrap_or_else(|e| panic!("{rel}: {e}")); // fail-open-allow: a build script, no fleetd-infra; an unreadable catalog stops the build
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let keys = doc
            .get("keys")
            .and_then(serde_json::Value::as_object)
            .unwrap_or_else(|| panic!("{rel} holds no keys object"));
        for key in keys.keys() {
            let name = case_name(key);
            if let Some(other) = cases.insert(name.clone(), key.clone()) {
                assert!(other == *key, "{rel}: keys {other} and {key} both name the case {name}");
            }
        }
    }
    let mut out = String::new();
    for (name, key) in &cases {
        out.push_str(&format!(
            "#[test]\n#[ignore = \"verdict-only\"]\n#[allow(non_snake_case)]\nfn {name}() {{\n    case({key:?});\n}}\n"
        ));
    }
    let dest = Path::new(&env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("settings_read_cases.rs");
    fs::write(&dest, out).unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
}

/// The case for a key: its `.` written `__`, which ledger/row_checks.py reverses. A key that would not round-trip (an
/// uppercase or other character, a leading digit, a `__` of its own) stops the build naming it.
fn case_name(key: &str) -> String {
    let ok = key.starts_with(|c: char| c.is_ascii_lowercase())
        && key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
        && !key.contains("__");
    assert!(ok, "catalog key {key:?} has no settings_read case name (lowercase, digits, '_' and '.', no '__')");
    key.replace('.', "__")
}
