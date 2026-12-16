//! Hard placement requirements. Only node-owned inventory evidence can satisfy a requirement.
use crate::{ErrorCode, FabError, compiler_use, engine::SubmitRequest, store::NodeRecord};
use fleetd_infra::child::capped;
use serde_json::Value;
use std::{collections::{BTreeMap, BTreeSet}, path::Path, process::Command, time::Duration};

pub(crate) const RUST_TARGET: &str = "rust_target";
pub(crate) const RUST_TOOLCHAIN_TARGET: &str = "rust_toolchain_target";
pub(crate) const BROWSER: &str = "browser";
pub(crate) const INSTALLED_TARGETS_LIMIT: usize = 16 * 1024;
/// Gen3 `fabd/server.py:104-119`: `--require` asks that widen sandbox authority and require explicit grants.
pub(crate) const USER_MANAGER_ASK: &str = "user_manager=bus";
const UNSANDBOXED_ASKS: &[&str] = &["sandbox=bwrap", "root=uid0", "userns=1"];
const SCRIPT_LIMIT: usize = 64 * 1024;
const MAX_REQUIREMENTS: usize = 64;

fn literal(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.as_bytes()[0].is_ascii_alphanumeric()
        && !s.contains("..") && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

pub(crate) fn installed_targets(output: &[u8], qualified: bool) -> Option<Vec<&str>> {
    if output.len() > INSTALLED_TARGETS_LIMIT { return None; }
    let targets = std::str::from_utf8(output).ok()?.lines().collect::<Vec<_>>();
    targets.iter().all(|s| {
        if qualified { literal(s) && s.split_once('+').is_some_and(|(channel, target)| valid_channel(channel) && literal(target) && target.contains('-')) }
        else { literal(s) && s.contains('-') }
    }).then_some(targets)
}

fn valid_channel(channel: &str) -> bool { literal(channel) && !channel.contains('+') && !channel.eq_ignore_ascii_case("unknown") }

fn parse(value: &Value, out: &mut BTreeSet<String>) -> Result<(), FabError> {
    let items = value.as_array().filter(|v| v.len() <= MAX_REQUIREMENTS)
        .ok_or_else(|| FabError::bad_request("requires must be an array of at most 64 KIND=VALUE strings"))?;
    for item in items {
        let valid = item.as_str().filter(|s| s.split_once('=').is_some_and(|(k, v)| literal(k) && literal(v)))
            .ok_or_else(|| FabError::bad_request("each requirement must be a literal KIND=VALUE"))?;
        out.insert(valid.to_owned());
    }
    Ok(())
}

pub(crate) fn validate(req: &SubmitRequest) -> Result<(), FabError> {
    reject_unreserved_pair(req)?;
    declared(req).map(|_| ())
}

pub(crate) fn has_pair_marker(extra: &BTreeMap<String, Value>) -> bool {
    ["pair_key", "pair_arm"].into_iter().any(|key| extra.contains_key(key)
        || extra.get("placement").is_some_and(|p| p.get(key).is_some()))
}

fn reject_unreserved_pair(req: &SubmitRequest) -> Result<(), FabError> {
    if has_pair_marker(&req.extra) {
        return Err(FabError::new(ErrorCode::Unavailable, "pair_reservation_unavailable: this scheduler cannot reserve both arms atomically"));
    }
    Ok(())
}

fn declared_extra(extra: &BTreeMap<String, Value>) -> Result<BTreeSet<String>, FabError> {
    let mut out = BTreeSet::new();
    for value in [extra.get("requires"), extra.get("placement").and_then(|p| p.get("requires"))].into_iter().flatten() {
        parse(value, &mut out)?;
    }
    Ok(out)
}

fn declared(req: &SubmitRequest) -> Result<BTreeSet<String>, FabError> {
    declared_extra(&req.extra)
}

pub(crate) fn declared_list(req: &SubmitRequest) -> Result<Vec<String>, FabError> {
    Ok(declared(req)?.into_iter().collect())
}

/// First unsandboxed `--require` ask present in `requires`, in gen3's refusal order
/// (`sandbox=bwrap`, `root=uid0`, `userns=1`).
pub(crate) fn unsandboxed_ask(requires: &[String]) -> Option<&'static str> {
    UNSANDBOXED_ASKS
        .iter()
        .copied()
        .find(|&ask| requires.iter().any(|r| r.as_str() == ask))
}

/// True when `requires` carries gen3's `user_manager=bus` ask.
pub(crate) fn has_user_manager_ask(requires: &[String]) -> bool {
    requires.iter().any(|r| r.as_str() == USER_MANAGER_ASK)
}

fn has_raw_requirement(extra: &BTreeMap<String, Value>, asks: &[&str]) -> bool {
    [extra.get("requires"), extra.get("placement").and_then(|p| p.get("requires"))]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .any(|item| asks.contains(&item))
}

/// Effective `unsandboxed` flag: explicit boolean OR `--require` ask (`sandbox=bwrap`, `root=uid0`, `userns=1`).
pub(crate) fn effective_unsandboxed(extra: &BTreeMap<String, Value>) -> bool {
    extra.get("unsandboxed").and_then(Value::as_bool).unwrap_or(false)
        || has_raw_requirement(extra, UNSANDBOXED_ASKS)
}

/// Effective `user_manager` flag: explicit boolean OR `--require user_manager=bus`.
pub(crate) fn effective_user_manager(extra: &BTreeMap<String, Value>) -> bool {
    extra.get("user_manager").and_then(Value::as_bool).unwrap_or(false)
        || has_raw_requirement(extra, &[USER_MANAGER_ASK])
}

fn add_target(out: &mut BTreeSet<String>, target: &str) {
    if literal(target) && target.contains('-') { out.insert(format!("{RUST_TARGET}={target}")); }
}

pub(crate) fn requested(req: &SubmitRequest, cfg: &compiler_use::CompilerUseCatalog, timeout: Duration) -> Result<Vec<String>, FabError> {
    reject_unreserved_pair(req)?;
    let mut out = declared(req)?;
    if let Some(target) = req.env.get("CARGO_BUILD_TARGET") { add_target(&mut out, target); }
    let argv: Vec<_> = req.command.iter().map(String::as_str).collect();
    compiler_use::visit_rust_targets(&argv, cfg, req.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("BUILD")), |t| add_target(&mut out, t));
    if let Some(script) = compiler_use::literal_inline_script(&argv, cfg).filter(|s| s.len() <= SCRIPT_LIMIT) {
        compiler_use::visit_script_rust_targets(script, cfg, |t| add_target(&mut out, t));
    } else if let (None, Some(bare), Some(tree), Some(path)) = (&req.workdir, &req.source_bare_dir,
        req.verified_tree.as_deref(), compiler_use::literal_script_path(&argv, cfg)) {
        if let Some(script) = source_blob(bare, tree, path, timeout)? {
            compiler_use::visit_script_rust_targets(&script, cfg, |t| add_target(&mut out, t));
        }
    }
    if out.len() > MAX_REQUIREMENTS { return Err(FabError::bad_request("more than 64 effective requirements")); }
    let prefix = "rust_target=";
    if out.iter().any(|r| r.starts_with(prefix)) {
        if let Some(channel) = toolchain_for_targets(req, timeout)? {
            return out.into_iter().map(|req| {
                let Some(target) = req.strip_prefix(prefix) else { return Ok(req); };
                let pair = format!("{channel}+{target}");
                if !literal(&pair) { return Err(FabError::bad_request("Rust toolchain and target name is too long")); }
                Ok(format!("{RUST_TOOLCHAIN_TARGET}={pair}"))
            }).collect();
        }
    }
    Ok(out.into_iter().collect())
}

/// A checkout's source-root Rustup pin overrides the node default. An explicit submit-env
/// override takes precedence over the source pin. Never inspect a mutable workdir.
fn toolchain_for_targets(req: &SubmitRequest, timeout: Duration) -> Result<Option<String>, FabError> {
    let validate = |channel: &str| -> Result<Option<String>, FabError> {
        if !valid_channel(channel) {
            return Err(FabError::new(ErrorCode::PlacementUnknown, "Rust toolchain pin is not a literal channel"));
        }
        Ok(Some(channel.to_owned()))
    };
    if let Some(channel) = req.env.get("RUSTUP_TOOLCHAIN").filter(|s| !s.is_empty()) { return validate(channel); }
    let (None, Some(bare), Some(tree)) = (&req.workdir, &req.source_bare_dir, req.verified_tree.as_deref()) else { return Ok(None); };
    // Rustup prefers the legacy spelling when both files exist. Both can contain TOML.
    for (path, legacy) in [("rust-toolchain", true), ("rust-toolchain.toml", false)] {
        let Some(text) = source_blob_with_mode(bare, tree, path, timeout, true)? else { continue; };
        if legacy && valid_channel(text.trim()) { return validate(text.trim()); }
        let doc = text.parse::<toml::Table>().ok();
        let channel = doc.as_ref().and_then(|d| d.get("toolchain")).and_then(|v| v.get("channel")).and_then(toml::Value::as_str);
        return validate(channel.unwrap_or_default());
    }
    Ok(None)
}

/// The first of `compiler_use::WORKSPACE_MANIFESTS` the job's verified source tree holds as a regular blob that
/// declares a Cargo workspace. A workdir job, an unverified tree or a failed git read has none: this default never
/// refuses a submit, it only leaves the job as none.
pub(crate) fn cargo_workspace(req: &SubmitRequest, timeout: Duration) -> Option<&'static str> {
    let (None, Some(bare), Some(tree)) = (&req.workdir, &req.source_bare_dir, req.verified_tree.as_deref()) else { return None };
    compiler_use::WORKSPACE_MANIFESTS.into_iter().find(|path| {
        source_blob(bare, tree, path, timeout).ok().flatten().is_some_and(|text| compiler_use::manifest_declares_workspace(&text))
    })
}

/// Inspect only a regular blob in the server's immutable source tree, never the working directory,
/// a symlink, an arbitrary executable, or an expansion from the request. No Git filters run.
/// Fails closed (`PlacementUnknown`) if git inspection times out or fails to spawn.
fn source_blob(bare: &Path, tree: &str, path: &str, timeout: Duration) -> Result<Option<String>, FabError> {
    source_blob_with_mode(bare, tree, path, timeout, false)
}

fn source_git(bare: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY").env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .arg("--git-dir").arg(bare);
    cmd
}

/// Gen3 testoptions.resolve: a named test asks for its module's facilities before grants are checked.
/// Only the server-bound source is evidence. Never inspect the caller's tree word or a workdir.
pub(crate) fn include_module_needs(req: &mut SubmitRequest, timeout: Duration) -> Result<(), FabError> {
    use crate::test_options::{argv_modules, declared_needs, id_modules, id_paths};
    let (None, Some(bare), Some(tree)) = (&req.workdir, &req.source_bare_dir, req.verified_tree.as_deref()) else { return Ok(()); };
    let named = argv_modules(&req.command);
    if named.is_empty() { return Ok(()); }
    let mut requires = declared(req)?;
    // Charge both candidate names (including argv terminators) at every prefix *before* id_paths
    // builds them. A single folded word can carry 906 modules, or one quadratically expanding ID.
    let (mut count, mut bytes) = (0, 0);
    for name in &named {
        for end in name.match_indices('.').map(|(i, _)| i).chain([name.len()]) {
            count += 2;
            bytes += 2 * end + ".py\0/__init__.py\0".len();
            if count > 16_384 || bytes > 768 * 1024 || end + "/__init__.py".len() > 512 {
                return Err(FabError::new(ErrorCode::TooLarge, "FAB_NEEDS module path expansion exceeds its bound"));
            }
        }
    }
    let paths = id_paths(&named);
    let entries = module_entries(bare, tree, &paths, timeout)?;
    let held = entries.keys().cloned().collect();
    let modules = id_modules(&req.command, &held);
    let mut sources = module_sources(bare, &entries, &modules, timeout)?;
    let needs = declared_needs(|_, path| sources.remove(path), tree, &modules, &held);
    if needs.is_empty() { return Ok(()); }
    requires.extend(needs.into_values().flatten());
    let merged = Value::Array(requires.into_iter().map(Value::String).collect());
    parse(&merged, &mut BTreeSet::new())?;
    req.extra.insert("requires".to_owned(), merged);
    Ok(())
}

fn module_read_error() -> FabError {
    FabError::new(ErrorCode::PlacementUnknown, "FAB_NEEDS inspection could not read the verified module tree within bounds")
}

/// One literal listing establishes mode, oid and size together. Missing candidates are normal
/// (test IDs name classes/methods too); truncation or a failed listing is not an empty selection.
fn module_entries(bare: &Path, tree: &str, paths: &[String], timeout: Duration) -> Result<BTreeMap<String, (String, usize)>, FabError> {
    const LIMIT: usize = 2 * 1024 * 1024;
    if fleetd_gates::GitOid::from_hex(tree).is_none() { return Err(module_read_error()); }
    let listing = capped(source_git(bare).args(["--literal-pathspecs", "ls-tree", "-zl", tree, "--"]).args(paths), None, timeout, LIMIT + 1)
        .map_err(|_| module_read_error())?;
    if !listing.ok() || !listing.err.is_empty() || listing.out.len() > LIMIT { return Err(module_read_error()); }
    let text = std::str::from_utf8(&listing.out).map_err(|_| module_read_error())?;
    if !text.is_empty() && !text.ends_with('\0') { return Err(module_read_error()); }
    let mut entries = BTreeMap::new();
    for row in text.split_terminator('\0') {
        let (head, path) = row.split_once('\t').ok_or_else(module_read_error)?;
        let fields: Vec<_> = head.split_ascii_whitespace().collect();
        match fields.as_slice() {
            ["100644" | "100755", "blob", oid, size] if fleetd_gates::GitOid::from_hex(oid).is_some() => {
                let size = size.parse::<usize>().map_err(|_| module_read_error())?;
                entries.insert(path.to_owned(), ((*oid).to_owned(), size));
            }
            ["120000" | "040000" | "160000", ..] => continue, // never follow a link or submodule
            _ => return Err(module_read_error()),
        }
    }
    Ok(entries)
}

/// Batch just the longest held modules, in declared_needs' .py-before-package order. Read raw
/// object IDs, never filtered content. Check every frame, including its trailing newline.
fn module_sources(bare: &Path, entries: &BTreeMap<String, (String, usize)>, modules: &[String], timeout: Duration) -> Result<BTreeMap<String, String>, FabError> {
    let mut sources = BTreeMap::new();
    if modules.is_empty() { return Ok(sources); }
    let mut input = String::new();
    let mut frames = Vec::new();
    let mut total = 0usize;
    for module in modules {
        let stem = module.replace('.', "/");
        let (path, (oid, size)) = [format!("{stem}.py"), format!("{stem}/__init__.py")].iter()
            .find_map(|p| entries.get_key_value(p)).ok_or_else(module_read_error)?;
        if *size > 1024 * 1024 || total + size > 32 * 1024 * 1024 {
            return Err(FabError::new(ErrorCode::TooLarge, "FAB_NEEDS exceeds 1 MiB per module or 32 MiB total"));
        }
        total += size;
        input.push_str(oid);
        input.push('\n');
        frames.push((path, format!("{oid} blob {size}\n"), *size));
    }
    let cap = total + frames.iter().map(|(_, header, _)| header.len() + 1).sum::<usize>();
    let batch = capped(source_git(bare).args(["cat-file", "--batch"]), Some(input.as_bytes()), timeout, cap + 1)
        .map_err(|_| module_read_error())?;
    if !batch.ok() || !batch.err.is_empty() || batch.out.len() != cap { return Err(module_read_error()); }
    let mut rest = batch.out.as_slice();
    for (path, header, size) in frames {
        let (body, tail) = rest.strip_prefix(header.as_bytes()).and_then(|data| data.split_at_checked(size)).ok_or_else(module_read_error)?;
        rest = tail.strip_prefix(b"\n").ok_or_else(module_read_error)?;
        // gen3 declared_needs decodes with surrogateescape: a Latin-1 comment never refuses the job.
        sources.insert(path.clone(), String::from_utf8_lossy(body).into_owned());
    }
    Ok(sources)
}

fn source_blob_with_mode(bare: &Path, tree: &str, path: &str, timeout: Duration, strict: bool) -> Result<Option<String>, FabError> {
    let path = path.strip_prefix("./").unwrap_or(path);
    if fleetd_gates::GitOid::from_hex(tree).is_none() || path.len() > 512
        || path.split('/').any(|part| part.is_empty() || part == "." || part == ".." || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))) {
        return Ok(None);
    }
    let git = || source_git(bare);
    let fail = |why: &str| FabError::new(ErrorCode::PlacementUnknown, format!("source script inspection {why} for '{path}'"));
    let row = capped(git().args(["ls-tree", "-z", tree, "--", &format!(":(literal){path}")]), None, timeout, 1024).map_err(|_| fail("failed"))?;
    if !row.finished() { return Err(fail("timed out")); }
    let unreadable = || if strict { Err(fail("could not read a bounded regular blob")) } else { Ok(None) };
    if row.code() != Some(0) { return unreadable(); }
    if row.out.is_empty() { return Ok(None); }
    let Some((head, _)) = std::str::from_utf8(&row.out).ok().and_then(|s| s.split_once('\t')) else { return unreadable(); };
    let Some(oid) = head.strip_prefix("100644 blob ").or_else(|| head.strip_prefix("100755 blob ")) else { return unreadable(); };
    if fleetd_gates::GitOid::from_hex(oid).is_none() { return unreadable(); }
    let blob = capped(git().args(["cat-file", "blob", oid]), None, timeout, SCRIPT_LIMIT + 1).map_err(|_| fail("failed"))?;
    if !blob.finished() { return Err(fail("timed out")); }
    if blob.code() != Some(0) || blob.out.len() > SCRIPT_LIMIT { return unreadable(); }
    match String::from_utf8(blob.out) {
        Ok(text) => Ok(Some(text)),
        Err(_) => unreadable(),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Evidence { Supported, Unsupported, Unknown }

pub(crate) fn evidence(node: &NodeRecord, requirement: &str) -> Evidence {
    let Some((kind, value)) = requirement.split_once('=') else { return Evidence::Unsupported; };
    // An inventory declaration cannot speak for a job's mount namespace. The current local
    // executor has no runner-owned, profile-bound witness producer, so this never claims proof.
    if kind == "mount_propagation" {
        return if value == "private" { Evidence::Unknown } else { Evidence::Unsupported };
    }
    let cap = node.extra.get("capabilities").and_then(|doc| doc.get(kind));
    match cap {
        Some(Value::String(s)) if !s.eq_ignore_ascii_case("unknown") && literal(s) => {
            if s == value { Evidence::Supported } else { Evidence::Unsupported }
        }
        Some(Value::Array(values)) if values.iter().all(|v| v.as_str().is_some_and(|s| !s.eq_ignore_ascii_case("unknown") && literal(s))) => {
            if values.iter().any(|v| v.as_str() == Some(value)) { Evidence::Supported } else { Evidence::Unsupported }
        }
        _ => Evidence::Unknown,
    }
}

/// What the node's inventory names of `kind`, for the words of a refusal.
pub(crate) fn held<'a>(node: &'a NodeRecord, kind: &str) -> Vec<&'a str> {
    match node.extra.get("capabilities").and_then(|doc| doc.get(kind)) {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(values)) => values.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn supports(node: &NodeRecord, requires: &[String]) -> bool {
    requires.iter().all(|r| evidence(node, r) == Evidence::Supported)
}

pub(crate) fn recorded(extra: &std::collections::BTreeMap<String, Value>) -> Vec<String> {
    let Some(value) = extra.get("requires") else { return Vec::new(); };
    let mut out = BTreeSet::new();
    if parse(value, &mut out).is_err() { return vec!["invalid_recorded_requirement".to_owned()]; }
    out.into_iter().collect()
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn effective_unsandboxed_not_masked_by_invalid_sibling_requirement() {
        let mut extra = BTreeMap::new();
        extra.insert("requires".to_owned(), serde_json::json!(["sandbox=bwrap", "bad requirement!"]));
        assert!(effective_unsandboxed(&extra));

        let mut placement_extra = BTreeMap::new();
        placement_extra.insert("requires".to_owned(), serde_json::json!(["root=uid0"]));
        placement_extra.insert("placement".to_owned(), serde_json::json!({"requires": ["not-kv"]}));
        assert!(effective_unsandboxed(&placement_extra));
    }

    #[test]
    fn effective_user_manager_not_masked_by_invalid_sibling_requirement() {
        let mut extra = BTreeMap::new();
        extra.insert("requires".to_owned(), serde_json::json!(["user_manager=bus", "bad requirement!"]));
        assert!(effective_user_manager(&extra));
    }
}
