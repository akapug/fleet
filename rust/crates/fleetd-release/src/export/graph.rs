//! The graph half of a Gen3 export check (scripts/export.py graph_checks): the reach ratchet over the tree the export
//! ships (projected_reach_problems, REACH_DECLARATION_MISSING), the gated omissions a false setting proves
//! (graph_gated_imports, GRAPH_DECLARATION_MISSING, GATE_DRIFT, UNPROVEN_GATED_IMPORT), and the projection of the
//! source's reach.json onto the shipped paths (project_reach_declaration).
//!
//! The census itself is the source tree's own reachability program, land/reach.py, the program gen3's export imports:
//! it reads the Python ast (imports, settings gates, re-exports), which no Rust parser here does. It runs once per
//! check, in one interpreter fed the tree's texts on stdin, under the export's resource limits and a deadline, and
//! writes nothing. A tree with no reach.json and no gated omission never starts it (gen3's declaration-free fixture
//! case). A census that cannot run refuses (REACH_UNAVAILABLE): a graph nobody read is not a clean graph.

use super::scrub::{ScrubClass, ScrubFinding, TreeEntry};
use super::{ExportManifest, ResourceLimits, MANIFEST_PATH};
use fleetd_infra::child;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Gen3 land/reach.py DECLARATION.
pub const DECLARATION: &str = "reach.json";
/// The source tree's census program (gen3 scripts/export.py `from land import reach`).
pub const REACH_PROGRAM: &str = "land/reach.py";
/// The interpreter the census runs under, isolated (`-I`: no environment, no user site, no cwd on sys.path).
pub const REACH_PYTHON: &str = "python3";
/// The census deadline when the caller names none: gen3 export.py git()'s own timeout=600.
pub const REACH_TIMEOUT: Duration = Duration::from_secs(600);
/// Maximum bytes read from the reach census's stdout or stderr before closing the pipe and refusing.
pub const REACH_OUTPUT_MAX: usize = 16 * 1024 * 1024;
/// Fallback PATH when the host environment carries none.
const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Gen3 land/reach.py TEXT_MAX: a blob past it, or with a NUL in its first 8 KiB, has no text for the census.
const TEXT_MAX: usize = 2 * 1024 * 1024;
/// Gen3 land/reach.py UNPARSEABLE.
const UNPARSEABLE: &str = "cannot be parsed, so nothing can import it: ";
/// Where a census failure's own words are cut: the last stderr line, never a traceback that could quote the tree.
const SAID_MAX: usize = 300;
/// The key the projected declaration is fed to the census under: no blob id, so it can never collide with one.
const PROJECTED_KEY: &str = "projected:reach.json";

/// One census pass over two trees: gen3 graph_gated_imports (the source) and projected_reach_problems (the export).
const DRIVER: &str = r#"
import json, sys, types

def main():
    stream = sys.stdin.buffer
    head = json.loads(stream.readline())
    blobs = {}
    while True:
        line = stream.readline()
        if not line:
            break
        oid, size = line.decode().split()
        size = int(size)
        body = stream.read(size)
        if len(body) != size or stream.read(1) != b"\n":
            raise SystemExit("reach driver: torn blob stream at %s" % oid)
        blobs[oid] = body
    reach = types.ModuleType("land.reach")
    reach.__file__ = head["program"]
    sys.modules["land.reach"] = reach
    exec(compile(blobs[head["reach"]].decode("utf-8"), head["program"], "exec"), reach.__dict__)

    class Facts:
        made = 0
        def present(self, keys):
            return set()
        def get(self, key, make):
            if make is None:
                return None
            self.made += 1
            return make()
        def save(self):
            pass

    def tree(label):
        shas = head["trees"][label]
        def read_many(paths):
            return {p: blobs[shas[p]].decode("utf-8", "replace") for p in paths if p in shas and shas[p] in blobs}
        return reach.Tree(shas, read_many, label)

    out = {}
    if "source" in head["trees"]:
        t = tree("source")
        decl = reach.declaration(t)
        if decl is None:
            out["gated"] = None
        else:
            pairs, problems = reach.gated_imports(t, decl, head["gated_omissions"], cache=Facts())
            out["gated"] = {"pairs": sorted([a, b] for a, b in pairs), "problems": problems}
    if "export" in head["trees"]:
        t = tree("export")
        decl = reach.declaration(t)
        if decl is None:
            out["export"] = None
        else:
            out["export"] = {"unreachable": reach.unreachable(reach.census(t, decl, None, Facts()))}
    sys.stdout.write(json.dumps(out))

main()
"#;

/// What the graph half found: the import pairs a false gate proves, its refusals, and the reach.json the export ships.
#[derive(Debug, Default)]
pub(crate) struct GraphOutcome {
    pub gated: BTreeSet<(String, String)>,
    pub refusals: Vec<ScrubFinding>,
    /// The projected declaration (gen3 kept["reach.json"] after the ratchet): None when the export ships no reach.json.
    pub shipped_declaration: Option<Vec<u8>>,
}

/// Gen3 reach.Tree's text rule: what a census may read as text.
fn is_text(body: &[u8]) -> bool {
    body.len() <= TEXT_MAX && !body[..body.len().min(8192)].contains(&0)
}

use fleetd_infra::json::truthy;
use fleetd_infra::pyjson::dumps_value;

/// Python `json.dumps(value, indent=1) + "\n"`: one-space indent, `ensure_ascii` escapes. Keys sort (serde_json's map
/// is a BTreeMap here); gen3 keeps insertion order, so the bytes differ there and the document does not.
pub(crate) fn dumps_indent1(value: &Value) -> Vec<u8> {
    format!("{}\n", dumps_value(value, Some(1), true)).into_bytes()
}

/// Gen3 project_reach_declaration: the source's declaration carried to the shipped paths. A replace row moves a root to
/// the path it ships at; a root, doc or bin the export leaves out goes; `gated` keeps only rows that ship as themselves;
/// with `surviving` (the census's unreachable set) the baseline keeps only the rows still unreachable in what ships.
pub(crate) fn project_declaration(
    text: &[u8],
    manifest: &ExportManifest,
    kept: &BTreeSet<String>,
    surviving: Option<&BTreeSet<String>>,
) -> Result<Vec<u8>, String> {
    let mut decl: Value = serde_json::from_slice(text).map_err(|e| format!("is not JSON: {e}"))?;
    let obj = decl.as_object_mut().ok_or_else(|| "is not a JSON object".to_owned())?;
    let target = |path: &str| -> Option<String> {
        for row in &manifest.replace {
            if path == row.from {
                return kept.contains(&row.path).then(|| row.path.clone());
            }
            let from_trimmed = row.from.trim_end_matches('/');
            if from_trimmed.is_empty() { continue; }
            let prefix = format!("{from_trimmed}/");
            if let Some(rest) = path.strip_prefix(&prefix) {
                let dst = row.path.trim_end_matches('/');
                return Some(if dst.is_empty() { rest.to_owned() } else { format!("{dst}/{rest}") });
            }
        }
        Some(path.to_owned())
    };
    let ships = |t: &Option<String>| t.as_ref().is_some_and(|p| kept.contains(p));
    for field in ["docs", "bins"] {
        let mut paths = BTreeSet::new();
        for p in obj.get(field).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            let t = target(p);
            if ships(&t) || p.contains('*') {
                if let Some(t) = t { paths.insert(t); }
            }
        }
        obj.insert(field.to_owned(), Value::Array(paths.into_iter().map(Value::String).collect()));
    }
    let mut roots = Vec::new();
    for row in obj.get("roots").and_then(Value::as_array).into_iter().flatten() {
        let Some(p) = row.get("path").and_then(Value::as_str) else { continue };
        let t = target(p);
        if ships(&t) || p.contains('*') {
            let mut row = row.clone();
            if let Some(m) = row.as_object_mut() {
                m.insert("path".to_owned(), t.map_or(Value::Null, Value::String));
            }
            roots.push(row);
        }
    }
    obj.insert("roots".to_owned(), Value::Array(roots));
    if let Some(gated) = obj.get("gated").cloned() {
        let kept_rows: Map<String, Value> = gated.as_object().into_iter().flatten()
            .filter(|(p, _)| target(p).as_deref() == Some(p.as_str()) && kept.contains(p.as_str()))
            .map(|(p, row)| (p.clone(), row.clone()))
            .collect();
        obj.insert("gated".to_owned(), Value::Object(kept_rows));
    }
    if let Some(surviving) = surviving {
        let base = obj.get("baseline").and_then(Value::as_object).cloned().unwrap_or_default();
        let rows: Map<String, Value> = surviving.iter()
            .filter(|p| base.contains_key(p.as_str()) && target(p).as_deref() == Some(p.as_str()))
            .map(|p| (p.clone(), base[p.as_str()].clone()))
            .collect();
        obj.insert("baseline".to_owned(), Value::Object(rows));
    }
    Ok(dumps_indent1(&decl))
}

/// Gen3 land/reach.py say_added.
pub(crate) fn say_added(added: &BTreeMap<String, String>) -> String {
    let lines: Vec<String> = added.iter().map(|(p, w)| {
        if w.starts_with(UNPARSEABLE) {
            format!("{p}: {w}")
        } else {
            format!("{p}: reached by nothing the present configuration starts ({w})")
        }
    }).collect();
    format!(
        "the land adds {} unreachable mechanism(s), so it raises the unreachable count (unreachable-mechanism-is-drift):\n  {}\n\
         Wire each from a root and name the root, or delete it (a port or proof only its own test reaches is deleted or moved \
         beside its proof). A module that does not parse is fixed or deleted: nothing can import it. A root this census \
         cannot see is declared in {DECLARATION} `roots` with why. The baseline only shrinks.",
        added.len(),
        lines.join("\n  ")
    )
}

/// Gen3 land/reach.py ratchet's `added`: each unreachable path the declaration's baseline does not hold.
fn ratchet_added(unreachable: &BTreeMap<String, String>, decl: &Value) -> BTreeMap<String, String> {
    let baseline = decl.get("baseline").filter(|b| truthy(b));
    let holds = |p: &str| match baseline {
        Some(Value::Object(m)) => m.contains_key(p),
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(p)),
        _ => false,
    };
    unreachable.iter().filter(|(p, _)| !holds(p)).map(|(p, w)| (p.clone(), w.clone())).collect()
}

fn unavailable(detail: impl Into<String>) -> ScrubFinding {
    ScrubFinding::new(ScrubClass::ReachUnavailable, DECLARATION, detail)
}

/// A gen3 graph problem line (`GATE_DRIFT: ...`, `UNPROVEN_GATED_IMPORT: ...`) as a finding.
fn gated_problem(line: &str) -> ScrubFinding {
    let (class, rest) = match line.split_once(": ") {
        Some(("GATE_DRIFT", rest)) => (ScrubClass::GateDrift, rest),
        Some(("UNPROVEN_GATED_IMPORT", rest)) => (ScrubClass::UnprovenGatedImport, rest),
        _ => (ScrubClass::ReachUnavailable, line),
    };
    ScrubFinding::new(class, format!("{MANIFEST_PATH} gated_omissions"), rest)
}

/// The census's two trees, written as gen3 builds them: `source` every non-symlink blob of the source commit
/// (graph_gated_imports), `export` every kept blob with reach.json as the export ships it (projected_reach_problems).
struct CensusAsk<'a> {
    program_oid: &'a str,
    source: Option<BTreeMap<&'a str, &'a str>>,
    export: Option<BTreeMap<&'a str, &'a str>>,
    projected: Option<&'a [u8]>,
}

fn run_census(ask: &CensusAsk<'_>, manifest: &ExportManifest, blobs: &BTreeMap<String, Vec<u8>>, limits: &ResourceLimits) -> Result<Value, String> {
    let mut trees = Map::new();
    let mut wanted: BTreeSet<&str> = BTreeSet::from([ask.program_oid]);
    for (label, tree) in [("source", &ask.source), ("export", &ask.export)] {
        if let Some(t) = tree {
            wanted.extend(t.values().copied().filter(|oid| *oid != PROJECTED_KEY));
            trees.insert(label.to_owned(), json!(t));
        }
    }
    let rows: Vec<Value> = manifest.gated_omissions.iter()
        .map(|r| json!({"path": r.path, "key": r.key, "expected": r.expected, "why": r.why}))
        .collect();
    let head = json!({"program": REACH_PROGRAM, "reach": ask.program_oid, "trees": trees, "gated_omissions": rows});
    let mut payload = serde_json::to_vec(&head).map_err(|e| format!("the census request did not encode: {e}"))?;
    payload.push(b'\n');
    let mut frame = |key: &str, body: &[u8]| {
        payload.extend_from_slice(format!("{key} {}\n", body.len()).as_bytes());
        payload.extend_from_slice(body);
        payload.push(b'\n');
    };
    for oid in wanted {
        if let Some(body) = blobs.get(oid).filter(|b| is_text(b) || oid == ask.program_oid) {
            frame(oid, body);
        }
    }
    if let Some(body) = ask.projected {
        frame(PROJECTED_KEY, body);
    }
    let mut cmd = limits.build_command(REACH_PYTHON, &["-I", "-c", DRIVER]);
    cmd.current_dir("/").env_clear();
    match std::env::var_os("PATH") {
        Some(path) => { cmd.env("PATH", path); }
        None => { cmd.env("PATH", SAFE_PATH); }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("LC_ALL", "C.UTF-8");
    if let Some(tmp) = &limits.tmp_dir {
        cmd.env("TMPDIR", tmp).env("TMP", tmp).env("TEMP", tmp);
    }
    let timeout = limits.timeout_s.map_or(REACH_TIMEOUT, Duration::from_secs);
    let ran = child::capped(&mut cmd, Some(&payload), timeout, REACH_OUTPUT_MAX + 1)
        .map_err(|e| format!("the reach census did not start ({REACH_PYTHON} -I): {e}"))?;
    if !ran.finished() {
        return Err(format!("the reach census did not finish within {}s", timeout.as_secs()));
    }
    if ran.out.len() > REACH_OUTPUT_MAX {
        return Err(format!("the reach census ({REACH_PROGRAM}) stdout exceeded {REACH_OUTPUT_MAX} bytes"));
    }
    if !ran.ok() {
        let err = ran.err_text();
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no error text");
        let last: String = last.chars().take(SAID_MAX).collect();
        return Err(format!("the reach census ({REACH_PROGRAM}) exited {:?}: {last}", ran.code()));
    }
    if ran.out.is_empty() {
        return Err(format!("the reach census ({REACH_PROGRAM}) answered empty stdout"));
    }
    serde_json::from_slice(&ran.out).map_err(|e| format!("the reach census answered no JSON: {e}"))
}

/// Gen3 graph_checks over the kept tree (with its synthetic blobs already in `kept` and `blobs`): the gated import pairs
/// DANGLING_IMPORT waives, and the refusals of the gated omissions and the reach ratchet.
pub(crate) fn graph_checks(
    by_path: &BTreeMap<String, TreeEntry>,
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
    manifest: &ExportManifest,
    full: &str,
    limits: &ResourceLimits,
) -> GraphOutcome {
    let mut out = GraphOutcome::default();
    let gated_rows = !manifest.gated_omissions.is_empty();
    let kept_paths: BTreeSet<String> = kept.keys().cloned().collect();

    // The declaration the export ships, projected as gen3 does: once as the export reads it (export.py:1721), once more
    // before the census (projected_reach_problems).
    let mut projected: Option<Vec<u8>> = None;
    if let Some(entry) = kept.get(DECLARATION) {
        if entry.kind != "blob" || entry.mode == "120000" {
            out.refusals.push(ScrubFinding::new(
                ScrubClass::ReachDeclarationMissing,
                DECLARATION,
                format!("the export cannot read its {DECLARATION}: it is not a regular file (kind {}, mode {})", entry.kind, entry.mode),
            ));
            return out;
        }
        let first = blobs.get(&entry.oid).ok_or_else(|| "has no bytes".to_owned())
            .and_then(|b| project_declaration(b, manifest, &kept_paths, None))
            .and_then(|b| project_declaration(&b, manifest, &kept_paths, None));
        match first {
            Ok(b) => projected = Some(b),
            Err(e) => {
                out.refusals.push(ScrubFinding::new(ScrubClass::ReachDeclarationMissing, DECLARATION, format!("the export cannot read its {DECLARATION}: it {e}")));
                return out;
            }
        }
    }

    let source_declared = by_path.get(DECLARATION)
        .is_some_and(|e| e.kind == "blob" && e.mode != "120000" && blobs.get(&e.oid).is_some_and(|b| is_text(b)));
    let export_declared = projected.as_deref().is_some_and(is_text);
    if !source_declared && gated_rows {
        out.refusals.push(ScrubFinding::new(ScrubClass::GraphDeclarationMissing, DECLARATION, format!("could not be read from {full}")));
    }
    if !export_declared && gated_rows {
        out.refusals.push(ScrubFinding::new(ScrubClass::ReachDeclarationMissing, DECLARATION, format!("the export cannot read its {DECLARATION}")));
    }
    let ask_source = source_declared && gated_rows;
    if !ask_source && !export_declared {
        out.shipped_declaration = projected;
        return out;
    }

    let program = by_path.get(REACH_PROGRAM)
        .filter(|e| e.kind == "blob" && e.mode != "120000" && blobs.get(&e.oid).is_some_and(|b| is_text(b)));
    let Some(program) = program else {
        out.refusals.push(unavailable(format!("the source declares {DECLARATION} but carries no readable {REACH_PROGRAM}, so no census can read its graph")));
        return out;
    };
    let source: BTreeMap<&str, &str> = by_path.iter()
        .filter(|(_, e)| e.kind == "blob" && e.mode != "120000")
        .map(|(p, e)| (p.as_str(), e.oid.as_str()))
        .collect();
    let export: BTreeMap<&str, &str> = kept.iter()
        .filter(|(_, e)| e.kind == "blob")
        .map(|(p, e)| (p.as_str(), if p == DECLARATION { PROJECTED_KEY } else { e.oid.as_str() }))
        .collect();
    let ask = CensusAsk {
        program_oid: &program.oid,
        source: ask_source.then_some(source),
        export: export_declared.then_some(export),
        projected: projected.as_deref(),
    };
    let answer = match run_census(&ask, manifest, blobs, limits) {
        Ok(v) => v,
        Err(why) => {
            out.refusals.push(unavailable(why));
            return out;
        }
    };

    let Some(answer_obj) = answer.as_object() else {
        out.refusals.push(unavailable("the reach census answered a non-object JSON value"));
        return out;
    };

    if ask_source {
        match answer_obj.get("gated") {
            Some(Value::Object(g)) => {
                let (Some(probs_arr), Some(pairs_arr)) = (
                    g.get("problems").and_then(Value::as_array),
                    g.get("pairs").and_then(Value::as_array),
                ) else {
                    out.refusals.push(unavailable("the reach census gated answer lacked problems/pairs arrays"));
                    return out;
                };
                let mut problems = Vec::with_capacity(probs_arr.len());
                for item in probs_arr {
                    let Some(s) = item.as_str() else {
                        out.refusals.push(unavailable("the reach census gated problems contained a non-string entry"));
                        return out;
                    };
                    problems.push(s);
                }
                out.refusals.extend(problems.iter().map(|l| gated_problem(l)));
                if problems.is_empty() {
                    for pair in pairs_arr {
                        let Some(arr) = pair.as_array() else {
                            out.refusals.push(unavailable("the reach census gated pairs contained a non-array entry"));
                            return out;
                        };
                        let (Some(a), Some(b)) = (arr.first().and_then(Value::as_str), arr.get(1).and_then(Value::as_str)) else {
                            out.refusals.push(unavailable("the reach census gated pairs contained a malformed pair"));
                            return out;
                        };
                        if arr.len() != 2 {
                            out.refusals.push(unavailable("the reach census gated pairs contained a malformed pair"));
                            return out;
                        }
                        out.gated.insert((a.to_owned(), b.to_owned()));
                    }
                }
            }
            Some(Value::Null) => out.refusals.push(ScrubFinding::new(ScrubClass::GraphDeclarationMissing, DECLARATION, format!("could not be read from {full}"))),
            _ => {
                out.refusals.push(unavailable("the reach census answer lacked a valid gated result"));
                return out;
            }
        }
    }

    if export_declared {
        let e = match answer_obj.get("export") {
            Some(Value::Object(e)) => e,
            Some(Value::Null) if gated_rows => {
                out.refusals.push(ScrubFinding::new(ScrubClass::ReachDeclarationMissing, DECLARATION, format!("the export cannot read its {DECLARATION}")));
                out.shipped_declaration = projected;
                return out;
            }
            _ => {
                out.refusals.push(unavailable("the reach census answer lacked a valid export result"));
                out.shipped_declaration = projected;
                return out;
            }
        };
        let Some(unreach_obj) = e.get("unreachable").and_then(Value::as_object) else {
            out.refusals.push(unavailable("the reach census export answer lacked an unreachable object"));
            out.shipped_declaration = projected;
            return out;
        };
        let unreachable: BTreeMap<String, String> = unreach_obj.iter()
            .map(|(p, w)| (p.clone(), w.as_str().map_or_else(|| if w.is_null() { "None".to_owned() } else { w.to_string() }, str::to_owned)))
            .collect();
        let mut shipped = projected.clone().unwrap_or_default();
        let mut decl: Value = serde_json::from_slice(&shipped).unwrap_or(Value::Null);
        if decl.get("baseline").is_some_and(truthy) {
            // The baseline filter rewrites reach.json: ratchet against the declaration the export SHIPS (gen3 litany #23).
            let surviving: BTreeSet<String> = unreachable.keys().cloned().collect();
            match project_declaration(&shipped, manifest, &kept_paths, Some(&surviving)) {
                Ok(b) => {
                    decl = serde_json::from_slice(&b).unwrap_or(Value::Null);
                    shipped = b;
                }
                Err(e) => out.refusals.push(ScrubFinding::new(ScrubClass::ReachDeclarationMissing, DECLARATION, format!("the export cannot read its {DECLARATION}: it {e}"))),
            }
        }
        let added = ratchet_added(&unreachable, &decl);
        if !added.is_empty() {
            out.refusals.push(ScrubFinding::new(ScrubClass::ReachAdded, DECLARATION, say_added(&added)));
        }
        out.shipped_declaration = Some(shipped);
    } else {
        out.shipped_declaration = projected;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(replace: Value) -> ExportManifest {
        ExportManifest::parse(&json!({
            "author": {"name": "a", "email": "a@example.com"}, "max_file_bytes": 10,
            "include": [], "exclude": [], "replace": replace,
        }).to_string()).unwrap()
    }

    #[test]
    fn the_projection_moves_a_replaced_root_and_drops_a_private_one_as_gen3_does() {
        // gen3 tests/test_export_manifest.py test_shipped_reach_reads_the_projected_document_root_and_kept_tree.
        let decl = json!({"schema": 1, "docs": ["old/README.md"], "roots": [{"path": "gui.py", "why": "private-only"}], "baseline": {}});
        let kept: BTreeSet<String> = ["reach.json", "README.md"].iter().map(|s| (*s).to_owned()).collect();
        let m = manifest(json!([{"path": "README.md", "from": "old/README.md", "why": "w"}]));
        let got: Value = serde_json::from_slice(&project_declaration(decl.to_string().as_bytes(), &m, &kept, None).unwrap()).unwrap();
        assert_eq!(got, json!({"schema": 1, "docs": ["README.md"], "bins": [], "roots": [], "baseline": {}}));
    }

    #[test]
    fn the_baseline_keeps_only_surviving_rows_that_ship_as_themselves() {
        let decl = json!({"schema": 1, "baseline": {"app/known.py": "private tests only", "app/gone.py": "excluded", "app/new.py": "moved"}});
        let kept: BTreeSet<String> = ["reach.json", "app/known.py", "app/renamed.py"].iter().map(|s| (*s).to_owned()).collect();
        let m = manifest(json!([{"path": "app/renamed.py", "from": "app/new.py", "why": "moved"}]));
        let surviving: BTreeSet<String> = ["app/known.py", "app/new.py"].iter().map(|s| (*s).to_owned()).collect();
        let got: Value = serde_json::from_slice(&project_declaration(decl.to_string().as_bytes(), &m, &kept, Some(&surviving)).unwrap()).unwrap();
        assert_eq!(got["baseline"], json!({"app/known.py": "private tests only"}));
        let added = ratchet_added(&BTreeMap::from([("app/new.py".to_owned(), "no root at all".to_owned())]), &got);
        assert!(say_added(&added).contains("app/new.py: reached by nothing the present configuration starts (no root at all)"));
    }

    #[test]
    fn dumps_matches_pythons_indent_one_and_ascii_escapes() {
        assert_eq!(dumps_indent1(&json!({"a": [1, "é"], "b": {}})), b"{\n \"a\": [\n  1,\n  \"\\u00e9\"\n ],\n \"b\": {}\n}\n".to_vec());
    }

    #[test]
    fn project_declaration_handles_trailing_slashes_and_non_ascii_paths() {
        let decl = json!({
            "schema": 1,
            "docs": ["old/guide.md", "old/\u{00e9}.md", "dir/a.md", "src/b.md", "/abs.md"],
            "roots": [{"path": "old/app.py", "why": "entry"}],
            "baseline": {}
        });
        let kept: BTreeSet<String> = [
            "reach.json",
            "new/guide.md",
            "new/\u{00e9}.md",
            "new/app.py",
            "dst/a.md",
            "out/b.md",
            "/abs.md",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let m = manifest(json!([
            {"path": "new", "from": "old//", "why": "double slash"},
            {"path": "dst", "from": "dir/", "why": "from trailing slash"},
            {"path": "out/", "from": "src", "why": "path trailing slash"},
            {"path": "root", "from": "//", "why": "slash-only"}
        ]));
        let got: Value = serde_json::from_slice(
            &project_declaration(decl.to_string().as_bytes(), &m, &kept, None).unwrap(),
        )
        .unwrap();
        assert_eq!(
            got["docs"],
            json!(["/abs.md", "dst/a.md", "new/guide.md", "new/\u{00e9}.md", "out/b.md"])
        );
        assert_eq!(got["roots"], json!([{"path": "new/app.py", "why": "entry"}]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hung_reach_census_times_out_and_kills_process_group() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let pid_file = std::env::temp_dir().join(format!("g5-reach-hang-{}-{n}.pid", std::process::id()));
        let hang_py = format!(
            "import subprocess, time\np = subprocess.Popen(['sleep', '600'])\nwith open({:?}, 'w') as f:\n    f.write(str(p.pid))\ntime.sleep(600)\n",
            pid_file.to_string_lossy()
        );
        let decl = json!({"schema": 1, "docs": [], "roots": [], "baseline": {}}).to_string();
        let by_path = BTreeMap::from([
            (DECLARATION.to_owned(), TreeEntry { mode: "100644".to_owned(), kind: "blob".to_owned(), oid: "d1".to_owned() }),
            (REACH_PROGRAM.to_owned(), TreeEntry { mode: "100644".to_owned(), kind: "blob".to_owned(), oid: "p1".to_owned() }),
        ]);
        let kept = BTreeMap::from([(DECLARATION.to_owned(), by_path[DECLARATION].clone())]);
        let blobs = BTreeMap::from([("d1".to_owned(), decl.into_bytes()), ("p1".to_owned(), hang_py.into_bytes())]);
        let limits = ResourceLimits { timeout_s: Some(1), ..Default::default() };
        let started = std::time::Instant::now();
        let out = graph_checks(&by_path, &kept, &blobs, &manifest(json!([])), "deadbeef", &limits);
        assert!(started.elapsed() < Duration::from_secs(5), "hung census exceeded bound: {:?}", started.elapsed());
        assert_eq!(out.refusals.len(), 1, "{:?}", out.refusals);
        assert_eq!(out.refusals[0].class, ScrubClass::ReachUnavailable);
        assert!(out.refusals[0].detail.contains("did not finish within 1s"), "{:?}", out.refusals[0]);
        let raw = std::fs::read_to_string(&pid_file).expect("grandchild pid file written before timeout");
        let pid: i32 = raw.trim().parse().expect("valid grandchild pid");
        let until = std::time::Instant::now() + Duration::from_secs(2);
        let mut dead = false;
        while std::time::Instant::now() < until {
            let st = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, r)| r.chars().next()));
            if matches!(st, None | Some('Z') | Some('X')) { dead = true; break; }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !dead { let _ = std::process::Command::new("kill").arg("-9").arg(pid.to_string()).status(); }
        let _ = std::fs::remove_file(&pid_file);
        assert!(dead, "grandchild sleep {pid} outlived reach census timeout");
    }
}
