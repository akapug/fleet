//! Writes tests/settings_read.rs's cases: one `#[test]` per key the shipped Fleet and fab catalogs declare (src/settings/shipped_fleet.json, shipped_fab.json), named by the key with each `.` written `__`.

use std::collections::BTreeMap;
use std::path::Path;
use std::{env, fs};

const CATALOGS: [&str; 2] = ["src/settings/shipped_fleet.json", "src/settings/shipped_fab.json"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FLEET_SETTINGS_CASES");
    let want_cases = env::var_os("FLEET_SETTINGS_CASES").is_some();
    let mut cases: BTreeMap<String, String> = BTreeMap::new();
    for rel in CATALOGS.into_iter().filter(|_| want_cases) {
        println!("cargo:rerun-if-changed={rel}");
        let doc = parse(rel);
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
    // A build without cases still names what they call, or every helper of theirs is dead code to it.
    let mut out = String::from("const _: fn(&str) = case;\n");
    for (name, key) in &cases {
        out.push_str(&format!(
            "#[test]\n#[ignore = \"verdict-only\"]\n#[allow(non_snake_case)]\nfn {name}() {{\n    case({key:?});\n}}\n"
        ));
    }
    let dest = Path::new(&env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("settings_read_cases.rs");
    fs::write(&dest, out).unwrap_or_else(|e| panic!("{}: {e}", dest.display()));
}

fn parse(rel: &str) -> serde_json::Value {
    let raw = fs::read_to_string(rel).unwrap_or_else(|e| panic!("{rel}: {e}")); // fail-open-allow: a build script, no fleetd-infra; an unreadable catalog stops the build
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{rel}: does not parse: {e}"))
}

/// The case for a key: its `.` written `__`, which ledger/row_checks.py reverses. A key that would not round-trip (an
/// uppercase or other character, a leading digit, a `__` of its own) stops the build naming it; the test
/// `every_shipped_key_has_a_case_name` says so in every run.
fn case_name(key: &str) -> String {
    let ok = key.starts_with(|c: char| c.is_ascii_lowercase())
        && key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
        && !key.contains("__");
    assert!(ok, "catalog key {key:?} has no settings_read case name (lowercase, digits, '_' and '.', no '__')");
    key.replace('.', "__")
}
