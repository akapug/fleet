//! `fab preread` (gen3 `fleetd/prereadops.py` over `fleetd/prereadstore.py`): a configured council reads one
//! immutable commit's diff, a different model judges it, and the citation-checked reading is written as a
//! content-addressed artifact with a native `events.append` receipt. THIS IS NOT A VERDICT.
//!
//! Prepare and commit each recheck the signed identity, grant, physical repository binding and exact row tip.
//! No caller field supplies a model, endpoint, token, configuration path or artifact directory. The calculation
//! itself (gen3 `fleetd/preread.py`'s readers/judge/citation engine, duty 1's rewrite) is bound once through
//! [`crate::PrereadCompute`] on `Tasks::open_with_preread`; until a resident binds it the verb still answers —
//! the run refuses UNKNOWN naming the missing calculation, never `not_implemented`.

mod store;

/// gen3 `fleetd/preread.py`'s `run` — the configured readers/judge/citation calculation the verb binds
/// through [`crate::PrereadCompute`] (`Tasks::open_with_preread`).
pub mod engine;

use super::reviewrows::Rows;
use super::{py, repr, Say, Tasks};
use crate::git::Git;
use fleetd_infra::duty::{Call, Refusal};
use fleetd_infra::json::truthy;
use fleetd_infra::pyjson::PyJson;
use fleetd_seats::identity::store::shared::{self, Shared};
use fleetd_seats::identity::store::{Context, Driver, StoreError};
use fleetd_store::registry_bindings::{self, Binding};
use fleetd_store::registry_read::Registry;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// gen3 `prereadops.USAGE`.
pub const USAGE: &str = "usage: fab preread <dispatch-id> | --ref SHA --repo PATH [--no-dm] [--json]\nA configured council reads the diff; a different model judges it; citation-checked reading material is written and the recipient notified. THIS IS NOT A VERDICT. Configuration: reviews/preread/preread.json under the resident state root.";

/// gen3 `preread.CONFIG_NAME`: the configuration file's name under the native dir.
pub(super) const CONFIG_NAME: &str = "preread.json";
/// A pre-read config is a small authored file; the read is bounded like every other native source read.
const CONFIG_CAP: u64 = 1 << 20;
/// gen3 `preread.EXAMPLE`: the shipped example the missing-config sentence names.
const EXAMPLE: &str = "docs/fab/preread-config.example.json";
/// gen3 `preread.NOT_A_VERDICT`: the marker `facts` bounds its header read at.
const NOT_A_VERDICT: &str = "THIS IS NOT A VERDICT.";

/// The configured pre-read calculation is [`crate::PrereadCompute`], held per resident on `Tasks`
/// (`Tasks::open_with_preread`). If called directly without a binding, report the missing calculation
/// rather than falling back to another resident's engine.
fn compute(t: &Tasks, ref_: &str, repo: &Path, subject: &str, cfg: &Value) -> Result<Value, String> {
    match t.preread_compute() {
        Some(engine) => engine(ref_, repo, subject, cfg),
        None => Err("the pre-read calculation is not bound in this resident".to_owned()),
    }
}

/// A prepare/execute failure: gen3's `ArgumentError` (rc 2) or `Unknown`/`OSError` (rc 1).
enum Fail {
    Arg(String),
    Unknown(String),
}

type Prep<T> = Result<T, Fail>;

/// `config_path` (gen3 preread.py:133): `<dir>/preread.json`.
fn config_path(dir: &Path) -> PathBuf {
    dir.join(CONFIG_NAME)
}

/// `load_config` (gen3 preread.py:144): the config or the one plain sentence naming what is missing. A pre-read
/// has no endpoint, model or key of its own by construction, so an absent config is not a degraded run.
fn load_config(path: &Path) -> Result<Value, String> {
    let p = path.display().to_string();
    if !path.exists() {
        return Err(format!(
            "no pre-read config at {p} — this verb carries no endpoint, model or key of its own; copy {EXAMPLE} there and edit it"
        ));
    }
    // gen3 `open(p, encoding="utf-8")`: NotFound already answered above; every other read failure is
    // gen3's `except (OSError, ValueError)` "did not read", and undecodable bytes its UnicodeError arm.
    let bytes = fleetd_infra::fs::read_no_follow(path, CONFIG_CAP, false)
        .map(|(bytes, _)| bytes)
        .map_err(|e| format!("the pre-read config at {p} did not read: {e}"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("the pre-read config at {p} is not UTF-8"))?;
    let cfg: Value = serde_json::from_str(&text)
        .map_err(|e| format!("the pre-read config at {p} did not read: {e}"))?;
    if !cfg.is_object() {
        return Err(format!("the pre-read config at {p} is not an object"));
    }
    let readers = cfg["readers"].as_array();
    if readers.is_none_or(|r| r.is_empty()) {
        return Err(format!("the pre-read config at {p} declares no readers"));
    }
    for reader in readers.map(Vec::as_slice).unwrap_or_default() {
        // gen3 `not reader.get("url") or not reader.get("model")`: Python truthiness, not stringness.
        if !truthy(&reader["url"]) || !truthy(&reader["model"]) {
            return Err(format!(
                "a reader in the pre-read config at {p} is missing its url or its model"
            ));
        }
    }
    let judge = &cfg["judge"];
    if !truthy(&judge["url"]) || !truthy(&judge["model"]) {
        return Err(format!(
            "the pre-read config at {p} declares no judge url and model — a council judged by one of its own readers keeps the false findings it made"
        ));
    }
    Ok(cfg)
}

/// `reviewrows._take`: the flag's one value among the option words (before a literal `--`), or its ArgumentError.
fn take(rest: &mut Vec<String>, flag: &str) -> Prep<Option<String>> {
    let end = rest.iter().position(|w| w == "--").unwrap_or(rest.len());
    if rest[..end].iter().filter(|w| w.as_str() == flag).count() > 1 {
        return Err(Fail::Arg(format!("{flag} repeated")));
    }
    let Some(i) = rest[..end].iter().position(|w| w.as_str() == flag) else {
        return Ok(None);
    };
    if i + 1 >= end || rest[i + 1].starts_with("--") {
        return Err(Fail::Arg(format!("{flag} needs a value")));
    }
    let value = rest.remove(i + 1);
    rest.remove(i);
    Ok(Some(value))
}

/// `reviewrows._flag`: the switch among the option words, or its ArgumentError when repeated.
fn flag(rest: &mut Vec<String>, flag_: &str) -> Prep<bool> {
    let end = rest.iter().position(|w| w == "--").unwrap_or(rest.len());
    if rest[..end].iter().filter(|w| w.as_str() == flag_).count() > 1 {
        return Err(Fail::Arg(format!("{flag_} repeated")));
    }
    if let Some(i) = rest[..end].iter().position(|w| w.as_str() == flag_) {
        rest.remove(i);
        return Ok(true);
    }
    Ok(false)
}

/// The state root's reviews dir and the legacy fab global dir, as gen3's ownerops composed them:
/// `Preread(state_root/reviews/preread, ..., legacy_dir=fab_global)`.
fn dirs(t: &Tasks) -> (PathBuf, PathBuf) {
    (t.state_root().join("reviews").join("preread"), legacy_dir(t.root()))
}

/// `fab_global` (the `_global` dir under the fab home `fabhome::for_global` resolves): the same expression the
/// dispatch book reads (`dispatch.rs`), so the import's legacy source is the file `fab dispatch` folds.
fn legacy_dir(root: &Path) -> PathBuf {
    fleetd_infra::fabhome::for_global(root).join("_global")
}

fn store_at(t: &Tasks) -> Prep<Arc<Shared>> {
    shared::at(&t.state_root()).map_err(|e| Fail::Unknown(store_text(e)))
}

fn store_text(e: StoreError) -> String {
    e.detail.unwrap_or_else(|| e.code.to_owned())
}

fn context_of(caller: &Value) -> Prep<Context> {
    Context::from_caller(caller).map_err(|e| Fail::Unknown(store_text(e)))
}

/// `reviewrows.FULL_TIP.fullmatch`: 40 or 64 lowercase hex digits.
pub(super) fn full_tip(text: &str) -> bool {
    let n = text.len();
    (n == 40 || n == 64) && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `Repositories.resolve` (gen3 fleetd/reviewrepo.py:23): the signed project's explicit binding wins; a
/// single-project estate without bindings may use its canonical registry. Paths identify a repository only by
/// its common Git directory, so linked lane checkouts stay usable.
#[allow(clippy::too_many_lines)]
fn resolve_repo(
    t: &Tasks,
    shared_store: &Shared,
    context: &Context,
    requested: Option<&str>,
    row: Option<&Value>,
    cwd: Option<&str>,
) -> Prep<(String, String)> {
    let unknown = |why: &str| Fail::Unknown(why.to_owned());
    let state_root = t.state_root();
    let bindings = registry_bindings::load(&state_root)
        .map_err(|_| unknown("review repository UNKNOWN: registry or physical binding unavailable"))?;
    let (registry_path, authored_path) =
        registry_bindings::registry_paths(&state_root, t.root());
    let registry = Registry::new(&registry_path, &authored_path)
        .map_err(|_| unknown("review repository UNKNOWN: registry or physical binding unavailable"))?;
    // candidates: (registry key, record path, repo_id)
    let candidates: Vec<(String, Option<String>, Option<String>)> = if !bindings.is_empty() {
        let bound: Vec<&Binding> = bindings
            .iter()
            .filter(|b| {
                b.project_id == context.project_id
                    && Some(b.repo_id.as_str()) == context.repo_id.as_deref()
            })
            .collect();
        if bound.is_empty() {
            return Err(unknown("review repository is outside this signed project's binding"));
        }
        let keys: Vec<String> = bound.iter().map(|b| b.key.clone()).collect();
        let records = registry
            .records(&keys)
            .map_err(|_| unknown("review repository UNKNOWN: registry or physical binding unavailable"))?;
        let by_key: BTreeMap<String, &PyJson> =
            records.iter().map(|(k, r)| (k.clone(), r)).collect();
        if bound
            .iter()
            .any(|b| by_key.get(&b.key).is_none_or(|record| !b.check(record)))
        {
            return Err(unknown("review repository binding changed"));
        }
        bound
            .iter()
            .map(|b| {
                let path = by_key
                    .get(&b.key)
                    .and_then(|r| r.get("path"))
                    .and_then(PyJson::as_str)
                    .map(str::to_owned);
                (b.key.clone(), path, Some(b.repo_id.clone()))
            })
            .collect()
    } else {
        let count = shared_store
            .read(|s| {
                s.driver.query_one("SELECT COUNT(*) FROM projects", &[]).map(|row| {
                    row.and_then(|r| {
                        r.first()
                            .and_then(fleetd_seats::identity::store::Sql::as_int)
                    })
                    .unwrap_or(0)
                })
            })
            .map_err(|e| Fail::Unknown(store_text(e)))?;
        if count != 1 {
            return Err(unknown(
                "review repository UNKNOWN: multiple projects require explicit bindings",
            ));
        }
        let fold = registry
            .fold()
            .map_err(|_| unknown("review repository UNKNOWN: registry or physical binding unavailable"))?;
        match fold.projects {
            PyJson::Object(pairs) => pairs
                .iter()
                .map(|(key, record)| {
                    (
                        key.clone(),
                        record.get("path").and_then(PyJson::as_str).map(str::to_owned),
                        None,
                    )
                })
                .collect(),
            _ => Vec::new(),
        }
    };
    // gen3 `path = requested or row.repo_root or cwd`, then `isinstance(path, str) and path`: the first TRUTHY
    // candidate wins, and a truthy non-string (a malformed row's repo_root) refuses rather than falling through.
    let mut raw: Option<Value> = None;
    for candidate in [
        requested.map(Value::from),
        row.map(|r| r["repo_root"].clone()),
        cwd.map(Value::from),
    ]
    .into_iter()
    .flatten()
    {
        if truthy(&candidate) {
            raw = Some(candidate);
            break;
        }
    }
    let Some(path) = raw.and_then(|v| v.as_str().map(str::to_owned)) else {
        return Err(unknown("name --repo PATH in a registered checkout"));
    };
    let path = if Path::new(&path).is_absolute() {
        path
    } else {
        match cwd.filter(|c| Path::new(c).is_absolute()) {
            Some(cwd) => Path::new(cwd).join(&path).to_string_lossy().into_owned(),
            None => {
                return Err(unknown(
                    "a relative --repo needs the caller's absolute checkout directory",
                ))
            }
        }
    };
    let path = std::fs::canonicalize(&path).map_err(|_| {
        unknown("review repository UNKNOWN: the checkout's common Git directory is unreadable")
    })?;
    let Some(common) = fleetd_infra::routeread::common_gitdir(&path) else {
        return Err(unknown(
            "review repository UNKNOWN: the checkout's common Git directory is unreadable",
        ));
    };
    let common_str = common.to_string_lossy().into_owned();
    let matches: Vec<&(String, Option<String>, Option<String>)> = candidates
        .iter()
        .filter(|(_, root, _)| {
            root.as_deref().is_some_and(|r| {
                Path::new(r).is_absolute()
                    && fleetd_infra::routeread::common_gitdir(Path::new(r))
                        .is_some_and(|c| c == common)
            })
        })
        .collect();
    if matches.is_empty() {
        return Err(unknown(
            "review repository is not registered in this signed project's scope",
        ));
    }
    let mut selectors = std::collections::BTreeSet::new();
    for (key, root, repo_id) in &matches {
        for value in [
            Some(key.clone()),
            root.clone(),
            repo_id.clone(),
            Some(common_str.clone()),
            root.as_deref().map(|r| fleetd_infra::routeread::project_identity(Path::new(r))),
        ]
        .into_iter()
        .flatten()
        {
            if !value.is_empty() {
                selectors.insert(value);
            }
        }
    }
    if let Some(row) = row {
        let root_ok = row["repo_root"].as_str().is_some_and(|r| {
            Path::new(r).is_absolute()
                && fleetd_infra::routeread::common_gitdir(Path::new(r)).is_some_and(|c| c == common)
        });
        if !root_ok {
            return Err(unknown("review row has missing or foreign repository provenance"));
        }
        // gen3 `if repo_id`: any truthy value must be a selector or an absolute path on this common dir.
        let rid = &row["repo_id"];
        if truthy(rid) {
            let known = rid.as_str().is_some_and(|s| selectors.contains(s));
            let path_ok = rid.as_str().is_some_and(|s| {
                Path::new(s).is_absolute()
                    && fleetd_infra::routeread::common_gitdir(Path::new(s)).is_some_and(|c| c == common)
            });
            if !known && !path_ok {
                return Err(unknown("review row repository identity disagrees with its root"));
            }
        }
    }
    Ok((path.to_string_lossy().into_owned(), common_str))
}

/// `prepare` (gen3 prereadops.py:27): resolve the row or the explicit ref+repo, bind the repository, verify the
/// immutable commit, run the one-time import, and load+check the configuration.
struct Plan {
    row: Option<Value>,
    ref_: String,
    repo: String,
    common: String,
    subject: String,
    cfg: Value,
    no_dm: bool,
    as_json: bool,
}

fn prepare(t: &Tasks, call: &Call<'_>, args: &[String], cwd: Option<&str>) -> Prep<Plan> {
    // gen3 pops the token first: the first word when it does not start with '-'.
    let mut rest: Vec<String> = args.to_vec();
    let token = if rest.first().is_some_and(|w| !w.starts_with('-')) {
        Some(rest.remove(0))
    } else {
        None
    };
    let ref_ = take(&mut rest, "--ref")?;
    let repo = take(&mut rest, "--repo")?;
    let no_dm = flag(&mut rest, "--no-dm")?;
    let as_json = flag(&mut rest, "--json")?;
    // `reviewrows._no_rest`: any leftover word (a second positional, a stray flag, or the `--` itself) refuses.
    if let Some(word) = rest.first() {
        return Err(Fail::Arg(format!("unknown argument {}", repr(word))));
    }
    if token.as_ref().is_some_and(|t| t.trim().is_empty()) {
        return Err(Fail::Arg("name a nonempty dispatch id".to_owned()));
    }
    if token.is_none() && (ref_.is_none() || repo.is_none()) {
        return Err(Fail::Arg("name a dispatch id, or both --ref and --repo".to_owned()));
    }
    let caller = call
        .caller
        .ok_or_else(|| Fail::Unknown("a pre-read needs an enrolled seat".to_owned()))?;
    let context = context_of(caller)?;
    let shared_store = store_at(t)?;
    let (native_dir, legacy) = dirs(t);
    let mut row: Option<Value> = None;
    let mut current: Option<Arc<Rows>> = None;
    let (mut ref_, mut repo) = (ref_, repo);
    if let Some(token) = &token {
        let snapshot = store::rows(&shared_store, t.root(), &legacy)
            .map_err(Fail::Unknown)?;
        let hits: Vec<&Value> = snapshot
            .iter()
            .filter(|(rid, _)| rid.starts_with(token.trim()))
            .map(|(_, r)| r)
            .collect();
        if hits.len() != 1 {
            return Err(Fail::Unknown(
                "the requested imported dispatch row is absent or ambiguous".to_owned(),
            ));
        }
        let found = hits[0].clone();
        // gen3 `row.get("tip") or row.get("ref")`: Python truthiness on the raw value; a truthy non-string
        // survives to the FULL_TIP check and refuses there, exactly as gen3's `not isinstance(ref, str)` does.
        ref_ = Some(if truthy(&found["tip"]) {
            found["tip"].as_str().unwrap_or_default().to_owned()
        } else {
            found["ref"].as_str().unwrap_or_default().to_owned()
        });
        // Row references always retain their recorded root, not an override.
        repo = found["repo_root"].as_str().map(str::to_owned);
        row = Some(found);
        current = Some(snapshot);
    }
    let (repo, common) = resolve_repo(
        t,
        &shared_store,
        &context,
        repo.as_deref(),
        row.as_ref(),
        cwd,
    )?;
    let ref_ = ref_.unwrap_or_default();
    if !full_tip(&ref_) {
        return Err(Fail::Unknown("pre-read needs a full immutable commit id".to_owned()));
    }
    let git = Git {
        timeout: Duration::from_secs(60),
    };
    let commit = git.run(
        Path::new(&repo),
        &["rev-parse", "--verify", &format!("{ref_}^{{commit}}")],
    );
    if commit.code != 0 || commit.out != ref_ {
        return Err(Fail::Unknown(
            "the requested immutable commit is unavailable in the bound repository".to_owned(),
        ));
    }
    store::import_once(&shared_store, t.root(), &context, &native_dir, &legacy, current)
        .map_err(Fail::Unknown)?;
    let cfg = load_config(&config_path(&native_dir)).map_err(Fail::Arg)?;
    let judge = cfg["judge"]["model"].as_str().unwrap_or_default();
    if cfg["readers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .any(|r| r["model"].as_str() == Some(judge))
    {
        return Err(Fail::Arg(
            "the judge must be a different model from every reader".to_owned(),
        ));
    }
    let subject = row
        .as_ref()
        .and_then(|r| r["id"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| ref_.clone());
    Ok(Plan {
        row,
        ref_: ref_.clone(),
        repo,
        common,
        subject,
        cfg,
        no_dm,
        as_json,
    })
}

/// `render` (gen3 preread.py:653): the pre-read file. The `- name: value` header block is the ONE place these
/// counts are written, and [`facts`] reads them back out of it.
fn render(result: &Value) -> String {
    let join = |key: &str| -> String {
        result[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let len = |key: &str| result[key].as_array().map_or(0, Vec::len);
    let cost = match result["cost"].as_f64() {
        Some(c) => format!("{c:.6}"),
        None => "UNKNOWN (the judge reported no usage cost)".to_owned(),
    };
    let mut out: Vec<String> = vec![
        format!("# pre-read: {}", result["subject"].as_str().unwrap_or_default()),
        String::new(),
        format!("- ref: {}", result["ref"].as_str().unwrap_or_default()),
        format!("- repo: {}", result["repo"].as_str().unwrap_or_default()),
        format!("- trunk: {}", result["trunk"].as_str().unwrap_or_default()),
        format!("- ts: {}", py(Some(&result["ts"]))),
        format!("- readers: {}", join("readers")),
        format!(
            "- seeds: {}",
            result["seeds"]
                .as_array()
                .map(|a| a.iter().map(|s| py(Some(s))).collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        ),
        format!("- judge: {}", result["judge"].as_str().unwrap_or_default()),
        format!("- drafts: {}", py(Some(&result["drafts"]))),
        format!("- kept: {}", len("kept")),
        format!("- dropped: {}", len("dropped")),
        format!("- cost: {cost}"),
        format!("- wall_s: {}", py(Some(&result["wall_s"]))),
        format!("- files: {}", len("files")),
        format!("- not_read: {}", {
            let j = join("not_read");
            if j.is_empty() { "none".into() } else { j }
        }),
        format!("- not_judged: {}", {
            let j = join("not_judged");
            if j.is_empty() { "none".into() } else { j }
        }),
        format!(
            "- judged_files: {}",
            result["judged_files"].as_i64().unwrap_or(0)
        ),
        format!(
            "- merge_empty: {}",
            if result["merge_empty"].as_bool().unwrap_or(false) {
                "yes"
            } else {
                "no"
            }
        ),
        String::new(),
        format!("{NOT_A_VERDICT} A pre-read is an open, non-authoritative reading by models that may not approve anything; every finding below is a candidate a reviewer checks against the line itself."),
        String::new(),
    ];
    if let Some(truncated) = result["truncated"].as_array().filter(|a| !a.is_empty()) {
        out.push(format!(
            "Sent truncated (only the first bytes of the file were read): {}",
            truncated
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
        out.push(String::new());
    }
    out.push("## kept (the quoted line is in the diff)".into());
    out.push(String::new());
    let kept: Vec<String> = result["kept"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| format!("{s}\n"))
                .collect()
        })
        .unwrap_or_default();
    if kept.is_empty() {
        out.push("none\n".into());
    } else {
        out.extend(kept);
    }
    out.push("## dropped by the citation check (the quoted line is NOT in the diff)".into());
    out.push(String::new());
    let dropped: Vec<String> = result["dropped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| format!("{s}\n"))
                .collect()
        })
        .unwrap_or_default();
    if dropped.is_empty() {
        out.push("none\n".into());
    } else {
        out.extend(dropped);
    }
    if let Some(failures) = result["failures"].as_array().filter(|a| !a.is_empty()) {
        out.push("## legs that failed".into());
        out.push(String::new());
        for f in failures {
            out.push(format!(
                "- {} {} ({}): {}",
                f["leg"].as_str().unwrap_or_default(),
                f["file"].as_str().unwrap_or_default(),
                f["model"].as_str().filter(|m| !m.is_empty()).unwrap_or("?"),
                f["why"].as_str().unwrap_or_default()
            ));
        }
        out.push(String::new());
    }
    if result["merge_empty"].as_bool().unwrap_or(false) {
        out.push("THE MERGE CALL CARRIED NOTHING — it answered with no numbered finding while the per-file judgements did, so the findings above are the per-file union and the merge below is only evidence about the merge.".into());
        out.push(String::new());
    }
    if let Some(notes) = result["notes"].as_array().filter(|a| !a.is_empty()) {
        out.push("## what the judge said that was not a numbered finding".into());
        out.push(String::new());
        for n in notes.iter().filter_map(Value::as_str) {
            out.push(format!("{n}\n"));
        }
    }
    out.push("## the judge's per-file answers, verbatim".into());
    out.push(String::new());
    out.push(
        result["per_file_text"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("(no file was judged)")
            .to_owned(),
    );
    out.push(String::new());
    out.push("## the judge's merged answer, verbatim".into());
    out.push(String::new());
    out.push(
        result["judge_text"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("(the judge answered nothing)")
            .to_owned(),
    );
    out.join("\n")
}

/// `facts` (gen3 preread.py:711): the header block of a written pre-read, as {name: value}, or {}. BOUNDED AT THE
/// HEADER: a finding's own prose can carry a `- name: value` line, so only the text before NOT_A_VERDICT counts.
fn facts(path: &str) -> Map<String, Value> {
    let mut got = Map::new();
    let Ok(bytes) = fleetd_infra::fs::read_no_follow(Path::new(path), 8192, false).map(|(b, _)| b)
    else {
        return got;
    };
    let text = String::from_utf8_lossy(&bytes);
    let head = text.split(NOT_A_VERDICT).next().unwrap_or("");
    for line in head.lines() {
        if let Some((key, value)) = line.strip_prefix("- ").and_then(|rest| rest.split_once(": ")) {
            if !key.is_empty() && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                got.insert(key.to_owned(), Value::String(value.trim().to_owned()));
            }
        }
    }
    got
}

/// `coverage_phrase` (gen3 preread.py:726): "read N of M files" from a written header, and NOTHING WAS READ when
/// N is zero — a file nobody read and a file nobody found anything in are different facts.
fn coverage_phrase(got: &Map<String, Value>) -> String {
    let get = |key: &str| got.get(key).and_then(Value::as_str).unwrap_or_default();
    let files: i64 = get("files").parse().unwrap_or(-1);
    if files < 0 {
        return "coverage unknown".to_owned();
    }
    let not_read: Vec<&str> = get("not_read")
        .split(", ")
        .filter(|x| !x.is_empty() && *x != "none")
        .collect();
    let read = files - not_read.len() as i64;
    if files > 0 && read <= 0 {
        return format!("NOTHING WAS READ (0 of {files} files)");
    }
    match get("judged_files").parse::<i64>() {
        Ok(judged) if judged < read => format!("read {read} of {files} files, judged {judged}"),
        _ => format!("read {read} of {files} files"),
    }
}

/// `execute` (gen3 prereadops.py:62): authorize, prepare, calculate outside every store lock, re-authorize,
/// re-prepare and compare provenance, publish the receipt before exposing the report, then answer or DM.
/// `pub` so the fixture test drives the verb's own path; the owner dispatch reaches it through `owner::mod`.
pub fn run(t: &Tasks, call: &Call<'_>, args: &[String]) -> Result<Say, Refusal> {
    // gen3 ownerops: `fab preread` takes no body, and a cwd only as an absolute string.
    if call.request.get("body").is_some_and(|b| !b.is_null()) {
        return Err(Refusal::with("invalid_request", "fab preread takes no body"));
    }
    let cwd = match call.request.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) if Path::new(c).is_absolute() => Some(c.as_str()),
        Some(_) => {
            return Err(Refusal::with(
                "invalid_request",
                "fab preread's cwd must be an absolute path",
            ))
        }
    };
    let denied = || Refusal::with("AUTH_DENIED", "a pre-read needs an enrolled seat");
    let caller = call.caller.ok_or_else(denied)?;
    call.roster.authorize(caller, "events.append")?;
    let context = match context_of(caller) {
        Ok(c) => c,
        Err(Fail::Unknown(why)) => return Err(Refusal::with("AUTH_DENIED", why)),
        Err(Fail::Arg(why)) => return Err(Refusal::with("invalid_request", why)),
    };
    let mut say = Say::default();
    let ran = (|| -> Result<(), Fail> {
        let plan = prepare(t, call, args, cwd)?;
        // The calculation runs with no store lock held (gen3 `preread.run` outside `current_identity_scope`).
        let result = compute(t, &plan.ref_, Path::new(&plan.repo), &plan.subject, &plan.cfg)
            .map_err(Fail::Unknown)?;
        // The publication recheck: identity, grant, binding and row tip are read again, and moved
        // provenance refuses before anything is written.
        call.roster
            .authorize(caller, "events.append")
            .map_err(|r| Fail::Unknown(r.detail.unwrap_or_else(|| r.reason.to_owned())))?;
        let latest = prepare(t, call, args, cwd)?;
        if plan.ref_ != latest.ref_
            || plan.repo != latest.repo
            || plan.common != latest.common
            || plan.row != latest.row
            || plan.cfg != latest.cfg
        {
            return Err(Fail::Unknown(
                "review provenance or configuration moved during the pre-read; nothing published".to_owned(),
            ));
        }
        let shared_store = store_at(t)?;
        let (native_dir, _legacy) = dirs(t);
        let (path, line) = store::publish(&shared_store, &context, &native_dir, &result, &render)
            .map_err(Fail::Unknown)?;
        if plan.as_json {
            // gen3 `json.dumps(line, ensure_ascii=False, sort_keys=True)`: the port's spelling is
            // `dumps_value(.., None, true)` — sorted, Python's default separators (taskmirror/lanes/goalcriteria).
            say.out(&fleetd_infra::pyjson::dumps_value(&line, None, true));
        } else {
            say.out(&format!(
                "fab preread: {path} — {} kept, {} dropped, {} drafts over {} file(s), judge {}, {}s",
                result["kept"].as_array().map_or(0, Vec::len),
                result["dropped"].as_array().map_or(0, Vec::len),
                py(Some(&result["drafts"])),
                result["files"].as_array().map_or(0, Vec::len),
                result["judge"].as_str().unwrap_or_default(),
                py(Some(&result["wall_s"])),
            ));
            for name in result["not_read"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                say.out(&format!("  NOT READ: {name}"));
            }
            for name in result["not_judged"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                say.out(&format!("  READ BUT NOT JUDGED (the judge leg failed): {name}"));
            }
        }
        if let Some(row) = &plan.row {
            if !plan.no_dm {
                let recipient = row["recipient"].as_str().unwrap_or_default();
                let kept = result["kept"].as_array().map_or(0, Vec::len);
                let text = format!(
                    "pre-read ready for your review row {}: {path} ({kept} candidate findings, {}, NOT a verdict — check each against the line)",
                    row["id"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(12)
                        .collect::<String>(),
                    coverage_phrase(&facts(&path)),
                );
                if t.chat.dm(recipient, &text, "preread").is_err() {
                    say.err("fab preread: the pre-read is written; the recipient was not told; confirm the artifact in the recipient's DM before any hand delivery");
                }
            }
        }
        Ok(())
    })();
    match ran {
        Ok(()) => Ok(say),
        Err(Fail::Arg(why)) => Ok(say.fail(2, &format!("fab preread: {why}"))),
        Err(Fail::Unknown(why)) => Ok(say.fail(1, &format!("fab preread: {why}"))),
    }
}

/// The verified import snapshot `fab owed` reads (gen3 owedops.py:18-24 through prereadstore.review_rows):
/// the accepted import's compact projection, never the live ledger and never a second copy of its row map.
/// When no import receipt exists yet, migration is a native write, not authority implicit in a read —
/// `events.append` is rechecked first, then `import_once` runs; an error answers UNKNOWN, never an empty
/// placeholder. The error is the bare reason; `owed_with` says the UNKNOWN.
pub(crate) fn owed_snapshot(
    t: &Tasks,
    call: &Call<'_>,
) -> Result<Arc<super::dispatchread::Snapshot>, String> {
    let caller = call
        .caller
        .ok_or_else(|| "a review snapshot needs an enrolled seat".to_owned())?;
    let context = Context::from_caller(caller)
        .map_err(|e| e.detail.unwrap_or_else(|| e.code.to_owned()))?;
    let shared_store = shared::at(&t.state_root())
        .map_err(|e| e.detail.unwrap_or_else(|| e.code.to_owned()))?;
    let (native_dir, legacy) = dirs(t);
    let receipt = match store::import_receipt(&shared_store)? {
        Some(receipt) => receipt,
        None => {
            call.roster
                .authorize(caller, "events.append")
                .map_err(|r| r.detail.unwrap_or_else(|| r.reason.to_owned()))?;
            store::import_once(&shared_store, t.root(), &context, &native_dir, &legacy, None)?;
            store::import_receipt(&shared_store)?.ok_or_else(|| "no import receipt".to_owned())?
        }
    };
    t.owed
        .get_or_load(&shared_store, &receipt, || store::load_verified_rows(&receipt))
}
