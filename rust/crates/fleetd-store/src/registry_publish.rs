//! `fleetd tick registry_publish` (gen3 `fleetd/registrytick.py` + `fleetd/projectverbs.py` `publish`):
//! rebuilds `<fleet_home>/_global/registry.json` and every per-project mirror `<fleet_home>/<name>/registry.json`
//! from the strict merge of the projection and `<fab_home>/_global/registry-authored.json` under the shared
//! non-blocking registry flock (`<fleet_home>/_global/.state/registry.lock`), without ever writing the authored layer.

pub mod visibility;

use crate::registry_read::{
    apply_bindings, authority_record, checked_value, merge_in_place, name_is_malformed,
    py_error_name, Resolutions, AUTHORED_FIELDS,
};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};

const USAGE: &str = "usage: fleetd tick registry_publish run [--state-root DIR] [--json]";

#[derive(Default)]
struct Report {
    published: bool,
    busy: bool,
    generated_ts: Option<String>,
    projects: usize,
    error: Option<String>,
}

fn py_err(e: io::Error) -> String {
    format!("{}: {e}", py_error_name(&e))
}

fn val_err(e: impl std::fmt::Display) -> String {
    format!("ValueError: {e}")
}

/// `fleetd/registrytick.py run [--state-root DIR] [--json]` -> `(rc, stdout, stderr)`.
pub fn tick_main(
    args: &[String],
    default_global: Option<PathBuf>,
    fab_home: Option<PathBuf>,
) -> (i32, String, String) {
    let fail = |rc: i32, msg: String| (rc, String::new(), msg);
    if args.first().map(String::as_str) != Some("run") {
        return fail(2, format!("{USAGE}\n"));
    }
    let rest = &args[1..];
    let (mut state_root, mut as_json, mut i) = (None::<PathBuf>, false, 0usize);
    let mut scheduled = false;
    while i < rest.len() {
        match rest[i].as_str() {
            "--scheduled" => {
                scheduled = true;
                i += 1;
            }
            "--json" => {
                as_json = true;
                i += 1;
            }
            "--state-root" => {
                let Some(v) = rest.get(i + 1).filter(|s| !s.is_empty()) else {
                    return fail(2, "registrytick: --state-root needs a directory\n".into());
                };
                state_root = Some(PathBuf::from(v));
                i += 2;
            }
            other => return fail(2, format!("registrytick: unknown argument {other:?}\n{USAGE}\n")),
        }
    }
    let Some(root) = state_root.or(default_global) else {
        return fail(2, "registrytick: no fleet home: set FLEET_HOME or pass --state-root\n".into());
    };
    let Some(fab) = fab_home else {
        return fail(2, "registrytick: no fab home: set FAB_HOME\n".into());
    };
    let report = publish(
        &abs_path(&root).join("registry.json"),
        &abs_path(&fab).join("_global").join("registry-authored.json"),
    );
    // The hourly project pass already has both homes. Never hold registry.lock across a forge read,
    // or let an unavailable forge change the result of publishing the registry.
    let mut notes = String::new();
    if scheduled && report.published {
        if let Err(why) = visibility::refresh(&root, &fab) {
            notes = format!("registry publish: visibility refresh: {why}\n");
        }
    }
    if as_json {
        let val = serde_json::json!({
            "busy": report.busy,
            "error": report.error,
            "generated_ts": report.generated_ts,
            "projects": report.projects,
            "published": report.published,
        });
        return (
            i32::from(report.error.is_some()),
            format!("{}\n", pyjson::dumps_value(&val, Some(1), true)),
            notes,
        );
    }
    if let Some(err) = &report.error {
        return fail(1, format!("fleet projects publish: {err}\n"));
    }
    if report.busy {
        return fail(
            0,
            "fleet projects publish: the registry write lock is held by another duty \u{2014} not published this tick (the next tick retries)\n".into(),
        );
    }
    let s = if report.projects == 1 { "" } else { "s" };
    let ts = report.generated_ts.as_deref().unwrap_or("");
    (0, format!("fleet projects publish: {} project{s} published at {ts}\n", report.projects), notes)
}

fn abs_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

fn empty_registry() -> PyJson {
    PyJson::obj([("version", PyJson::int(1)), ("projects", PyJson::Object(Vec::new()))])
}

fn ensure_dir_0700(dir: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(py_err)
}

fn publish(projection: &Path, authored: &Path) -> Report {
    let err_report = |error: String| Report { error: Some(error), ..Default::default() };
    // A front's state root carries gen3's registry.json as a link: its lock, layers and mirrors are the file it names.
    let projection = &match fleetd_infra::fs::shared_target(projection) {
        Ok(p) => p,
        Err(e) => return err_report(py_err(e)),
    };
    let Some(global_dir) = projection.parent() else {
        return err_report("OSError: projection path has no parent directory".into());
    };
    let state_dir = global_dir.join(".state");
    if let Err(e) = ensure_dir_0700(&state_dir) {
        return err_report(e);
    }
    let _guard = match LockGuard::try_exclusive(&state_dir.join("registry.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Report { busy: true, ..Default::default() },
        Err(e) => return err_report(py_err(e)),
    };
    match publish_locked(projection, authored) {
        Ok((ts, projects)) => Report { published: true, generated_ts: Some(ts), projects, ..Default::default() },
        Err(e) => err_report(e),
    }
}

fn read_layer(path: &Path) -> Result<PyJson, String> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(empty_registry()),
        Err(e) => return Err(py_err(e)),
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("UnicodeDecodeError: {e}"))?;
    let doc = pyjson::loads_strict(text)
        .ok_or_else(|| "ValueError: registry JSON is invalid or has duplicate keys".to_string())?;
    checked_value(&doc).map_err(val_err)?;
    Ok(doc)
}

fn projected_record(rec: &PyJson, prior: Option<&PyJson>) -> PyJson {
    let PyJson::Object(pairs) = rec else { return rec.clone() };
    PyJson::Object(
        pairs
            .iter()
            .filter(|(k, v)| {
                !(AUTHORED_FIELDS.contains(&k.as_str())
                    && (prior.is_some_and(|p| p.get(k).is_some()) || matches!(v, PyJson::Null)))
            })
            .cloned()
            .collect(),
    )
}

fn write_json(path: &Path, doc: &PyJson) -> Result<(), String> {
    let mut body = pyjson::dumps_indented_utf8(doc, 2);
    body.push('\n');
    replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("OSError: {e}"))
}

fn publish_locked(projection: &Path, authored: &Path) -> Result<(String, usize), String> {
    let auth = read_layer(authored)?;
    let mut reg = read_layer(projection)?;
    let mut auth_for_merge = auth.clone();
    let mut deps = Resolutions::default();
    merge_in_place(&mut reg, &mut auth_for_merge, &mut deps).map_err(val_err)?;

    let mut projects = Vec::new();
    if let Some(PyJson::Object(reg_projects)) = reg.get("projects") {
        for (name, rec) in reg_projects {
            let path = rec.get("path").and_then(PyJson::as_str);
            let (_key, prior) = authority_record(&auth, name, path, &mut deps).map_err(val_err)?;
            projects.push((name.clone(), projected_record(rec, prior)));
        }
    }

    apply_bindings(&mut PyJson::Object(projects.clone()), &auth, &mut deps).map_err(val_err)?;

    let generated_ts = UtcTimestamp::now()
        .ok_or_else(|| "ValueError: wall clock outside UTC range".to_string())?
        .format_utc_seconds();
    let count = projects.len();
    let mut proj = reg.clone();
    proj.set("projects", PyJson::Object(projects));
    proj.set("generated_ts", PyJson::str(&generated_ts));

    write_json(projection, &proj)?;
    write_mirrors(projection, &reg)?;
    Ok((generated_ts, count))
}

fn write_mirrors(projection: &Path, reg: &PyJson) -> Result<(), String> {
    let Some(home_root) = projection.parent().and_then(Path::parent) else { return Ok(()) };
    let Ok(home_real) = std::fs::canonicalize(home_root) else { return Ok(()) };
    let Some(PyJson::Object(reg_projects)) = reg.get("projects") else { return Ok(()) };
    for (name, rec) in reg_projects {
        if name_is_malformed(Some(name)) {
            continue;
        }
        let path = home_root.join(name);
        if path.parent() != Some(home_root)
            || !std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir())
            || !std::fs::canonicalize(&path).is_ok_and(|r| r != home_real && r.starts_with(&home_real))
        {
            continue;
        }
        write_json(&path.join("registry.json"), rec)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn binding_conflict_refuses_before_writing_any_byte() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("regpub-bind-{}-{n}", std::process::id()));
        let global = root.join("fleet/_global");
        let fab_global = root.join("fab/_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        let proj_path = global.join("registry.json");
        let auth_path = fab_global.join("registry-authored.json");
        let orig = json!({"version": 1, "projects": {"a": {"name": "a", "path": "/srv/a"}}}).to_string();
        std::fs::write(&proj_path, &orig).unwrap();
        // Malformed binding (empty transitions) fails apply_bindings before write.
        let bad_auth = json!({
            "version": 1,
            "projects": {},
            "project_bindings": {"a": {"path": "/srv/a", "locations": {}, "transitions": []}}
        })
        .to_string();
        std::fs::write(&auth_path, &bad_auth).unwrap();

        let (rc, out, err) = tick_main(
            &["run".into(), "--state-root".into(), global.to_string_lossy().into_owned()],
            None,
            Some(root.join("fab")),
        );
        assert_eq!((rc, out.as_str()), (1, ""));
        assert!(err.contains("ValueError: project binding history is malformed"), "{err}");
        assert_eq!(std::fs::read_to_string(&proj_path).unwrap(), orig);
        let _ = std::fs::remove_dir_all(&root);
    }
}
