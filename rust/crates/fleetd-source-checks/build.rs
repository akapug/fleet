//! Stops a type check on a shipped settings catalog that does not parse, with serde_json's line and column.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for name in ["shipped_fleet.json", "shipped_fab.json"] {
        let at = format!("../fleetd-store/src/settings/{name}");
        println!("cargo:rerun-if-changed={at}");
        let raw = std::fs::read_to_string(&at).unwrap_or_else(|e| panic!("{at}: {e}")); // fail-open-allow: a build script, no fleetd-infra; an unreadable catalog stops the build
        serde_json::from_str::<serde_json::Value>(&raw).unwrap_or_else(|e| panic!("{at}: does not parse: {e}"));
    }
}
