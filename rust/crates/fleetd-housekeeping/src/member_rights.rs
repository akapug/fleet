
use std::path::{Path, PathBuf};

/// The one line a forget says about the rights its project's first test gave at fabd. Never fails: the forget has
/// already gone through by the time this is read, so the line only says what stayed and what to do next. Whether this
/// project ever had rights is fabd's own answer from its onboarded record, never a guess from what the calling machine
/// can see. `seat` is who asks, and fabd refuses an empty one: the front passes the caller its key proved, and the gc
/// loop the resident's own name.
pub fn member_rights_took_back(fleet_home: &Path, fab_home: &Path, name: &str, seat: &str) -> String {
    if seat.is_empty() {
        return "its rights at fabd: not asked, since this caller has no agent name, so they stay; the same forget by an agent takes them".to_owned();
    }
    let asked = member_onboard_root(fab_home, name)
        .map_err(|why| format!("not reached ({why})"))
        .and_then(|(box_root, prefix)| {
            fleetd_fab::fabd_node::take_back_member_project(fleet_home, &box_root, name, seat, &prefix)
                .map_err(|why| format!("not taken back ({why}), so they stay; the same forget asks again"))
        });
    match asked {
        Ok(Some(n)) if n > 0 => format!("its rights at fabd: {n} taken back"),
        // fabd's own record says no first test gave it rights: nothing of its is there to take back.
        Ok(Some(_)) => "its rights at fabd: none of a first test to take back (it was never onboarded this way)".to_owned(),
        Ok(None) => "its rights at fabd: fabd did not answer, so they stay; the same forget again once fabd is up".to_owned(),
        Err(why) => format!("its rights at fabd: {why}"),
    }
}

/// The identity-only subset of Go's `fabdName`/`boxName`. Records can veto, never select the name to grant.
pub fn member_onboard_root(fab_home: &Path, name: &str) -> Result<(PathBuf, String), String> {
    use fleetd_fab::route_read::{is_fabd_atom, literal_project};
    use fleetd_store::settings::catalog::Catalog;
    use fleetd_store::settings::products::{read_file_shared, Product, CONFIG};
    use std::path::Component;
    use std::{fs, io::ErrorKind};

    const PREFIX: &str = "fabd.reserved_project_prefix";
    const BOX_ROOT: &str = "fabd.box_client_root";
    let catalog = Catalog::shipped_fab();
    let settings = fab_home.join("_global").join(CONFIG);
    let (doc, fault) = read_file_shared(&settings);
    if let Some(why) = fault {
        return Err(format!("{} {why}", settings.display()));
    }
    let now = Product::now_secs();
    let host_text = |key: &str| -> Result<String, String> {
        let seen = doc.as_deref().map(|d| fleetd_store::settings::timed::view(d, key, now));
        if seen.as_ref().is_some_and(|s| s.malformed) {
            return Err(format!("{key} has a malformed timed override"));
        }
        seen.and_then(|s| s.value).as_ref().or_else(|| catalog.default_of(key)).and_then(fleetd_infra::pyjson::PyJson::as_str).map(str::to_owned)
            .ok_or_else(|| format!("{key} must be text in {}", settings.display()))
    };
    let prefix = host_text(PREFIX)?;
    if !literal_project(name, &prefix) {
        return Err(format!("routing must preserve {name:?}: use a raw fabd atom outside the reserved prefix {prefix:?}, and set {PREFIX} to a valid fabd atom of at most 12 bytes"));
    }
    let configured = host_text(BOX_ROOT)?;
    let box_root = if configured.is_empty() {
        fab_home.join("_global/fabd-client")
    } else {
        fleetd_infra::fs::configwrite::expand_path(&configured, None)
    };
    if !box_root.is_absolute() || box_root.components().any(|c| c == Component::ParentDir) || configured.starts_with("~//") {
        return Err(format!("{BOX_ROOT} must name an absolute path without '..' for member onboarding"));
    }
    let box_root = match fs::canonicalize(&box_root) {
        Ok(real) => real,
        Err(e) if e.kind() == ErrorKind::NotFound => box_root,
        Err(e) => return Err(format!("{} does not resolve ({e})", box_root.display())),
    };
    let root = box_root.to_str().ok_or("the box root is not UTF-8")?;

    for entry in fs::read_dir(fab_home).map_err(|e| format!("{} does not list ({e})", fab_home.display()))? {
        let entry = entry.map_err(|e| format!("{} does not list ({e})", fab_home.display()))?;
        let record = entry.path().join("fabd-onboarded.json");
        let bytes = match fleetd_infra::fs::read_no_follow(&record, 1 << 20, false) {
            Ok((bytes, false)) => bytes,
            Ok((_, true)) => return Err(format!("{} is too large to verify", record.display())),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => continue,
            Err(e) => return Err(format!("{} does not read ({e})", record.display())),
        };
        let held: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} does not read ({e})", record.display()))?;
        if held.get("root").and_then(serde_json::Value::as_str) != Some(root) {
            continue;
        }
        let target = held.get("project").and_then(serde_json::Value::as_str).filter(|s| is_fabd_atom(s))
            .ok_or_else(|| format!("{} holds no valid fabd project", record.display()))?;
        if (entry.file_name() == std::ffi::OsStr::new(name)) != (target == name) {
            return Err(format!("{} records a conflicting mapping to {target:?} for this box", record.display()));
        }
    }
    Ok((box_root, prefix))
}
