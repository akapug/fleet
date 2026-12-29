//! Hard placement requirements. Only node-owned inventory evidence can satisfy a requirement.
use crate::{ErrorCode, FabError, compiler_use, engine::SubmitRequest, store::NodeRecord};
use fleetd_infra::child::capped;
use serde_json::Value;
use std::{collections::{BTreeMap, BTreeSet}, path::Path, process::Command, time::Duration};

pub(crate) const RUST_TARGET: &str = "rust_target";
pub(crate) const RUST_TOOLCHAIN_TARGET: &str = "rust_toolchain_target";
/// `rust_toolchain=CHANNEL`: the node's Rustup holds CHANNEL. No probe line of its own: the evidence is the channel half of
/// the node's measured rust_toolchain_target list (node_runner.rs RUST_TARGET_SH), so a node with no reading is unknown.
pub(crate) const RUST_TOOLCHAIN: &str = "rust_toolchain";
pub(crate) const BROWSER: &str = "browser";
pub(crate) const INSTALLED_TARGETS_LIMIT: usize = 16 * 1024;
/// Gone: it kept the node's own processes in a job's sight, so one signal to all from it ended the login's programs.
pub(crate) const USER_MANAGER_ASK: &str = "user_manager=bus";
pub(crate) const USER_MANAGER_GONE: &str = "user_manager is gone: no job gets the node login's user manager or its processes. Way on: give the test a stand-in for systemctl, or run what needs a system of its own under --require probe=own-kernel";
/// What an unsandboxed job needs of its node: it sees every process of the account it runs as, so that account must be the jobs' own.
pub(crate) const OWN_ACCOUNT_ASK: &str = "host_fact=fab_account";
/// What a job given docker needs of its node, whether it asked (`fab test --docker`) or the grant alone put it on.
pub(crate) const DOCKER_ASK: &str = "docker=socket";
pub(crate) const USERNS_ASK: &str = "userns=1";
/// The ask whose job keeps fabd's sandbox and may start a sandbox of its own inside it, as a browser does. Needs the
/// explicit grant job.userns; only that door sets the job's `userns` flag, so a need a job's source declares never does.
pub(crate) const USERNS_SANDBOXED_ASK: &str = "userns=sandboxed";
const USERNS_HELPER_FACT: &str = "host_fact=userns_helper";
/// The node's program that runs bwrap where its children keep user-namespace capabilities (empty: no job gets one).
pub(crate) const USERNS_HELPER_SETTING: &str = "node.userns_helper";
pub(crate) const DEFAULT_USERNS_HELPER: &str = "/usr/local/libexec/fab-userns";
/// Who can give a grant one of these asks needs: named by each refusal.
pub(crate) const GRANT_GIVEN_BY: &str = "a domain admin gives it (admin.grant.add)";
const UNSANDBOXED_ASKS: &[&str] = &["sandbox=bwrap", "root=uid0", USERNS_ASK];
pub(crate) const UNSANDBOXED_USERNS_WHY: &str = "--require userns=1 puts its job in the unsandboxed class (no sandbox around it, the node login's authority), and this fabd never hands an unsandboxed job a namespace of its own: it publishes no FAB_USERNS, so the ask cannot be honoured";
/// What a caller may do instead, named by the same refusal.
pub(crate) const UNSANDBOXED_USERNS_WAY: &str = "drop --require userns=1 and run without the namespace, or ask --require sandbox=bwrap to stay inside Fab's own sandbox (where the helper was measured refused, so it gives no namespace either); a job that must have a user and net namespace needs the site to publish the helper's path into its env first, as the old fabd's FAB_USERNS did";
const SCRIPT_LIMIT: usize = 64 * 1024;
const MAX_REQUIREMENTS: usize = 64;

pub(crate) fn known_literal(s: &str) -> bool { !s.eq_ignore_ascii_case("unknown") && literal(s) }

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

/// Add `ask` to what a submit declares, as if its caller had said `--require ask`.
pub(crate) fn require(req: &mut SubmitRequest, ask: &str) -> Result<(), FabError> {
    if declared(req)?.contains(ask) { return Ok(()); }
    let list = req.extra.entry("requires".to_owned()).or_insert_with(|| Value::Array(Vec::new()));
    if list.is_null() { *list = Value::Array(Vec::new()); }
    if let Some(list) = list.as_array_mut() { list.push(Value::from(ask)); }
    Ok(())
}

pub(crate) fn declared_list(req: &SubmitRequest) -> Result<Vec<String>, FabError> {
    Ok(declared(req)?.into_iter().collect())
}

pub(crate) fn unsandboxed_ask(requires: &[String]) -> Option<&'static str> {
    UNSANDBOXED_ASKS
        .iter()
        .copied()
        .find(|&ask| requires.iter().any(|r| r.as_str() == ask))
}

/// An ask that widens what the job may do: only the sender's own ask, under its grant, ever counts.
fn widens(ask: &str) -> bool {
    UNSANDBOXED_ASKS.contains(&ask) || ask == USER_MANAGER_ASK || ask == USERNS_SANDBOXED_ASK
}

/// Whether the job may start a sandbox of its own inside fabd's: the flag set by the submit door after job.userns, never the ask.
pub(crate) fn effective_userns(extra: &BTreeMap<String, Value>) -> bool {
    extra.get("userns").and_then(Value::as_bool).unwrap_or(false)
}

/// `--require probe=own-kernel`: the job's command runs in a small virtual machine of its own (the program `own-kernel`,
/// scripts/own-kernel), where a browser's sandbox, namespaces and mounts work as on a whole computer. The probe
/// (capabilitydefaults.json) places it on a node that has the program and opens /dev/kvm to the job login. No grant: the
/// machine's own user and files are the job's, and the node's sandbox stays around it.
pub(crate) const OWN_KERNEL_ASK: &str = "probe=own-kernel";
const OWN_KERNEL: &str = "own-kernel";

pub(crate) fn effective_own_kernel(extra: &BTreeMap<String, Value>) -> bool { has_raw_requirement(extra, &[OWN_KERNEL_ASK]) }

/// The command as such a job runs it. One that calls the program itself (`own-kernel -r -- CMD`: root of the machine) stays as it is.
pub(crate) fn in_own_kernel(command: &mut Vec<String>) {
    if command.first().is_some_and(|c| fleetd_infra::shell::basename(c) != OWN_KERNEL) {
        // The machine's own shell starts at umask 022; a plain job's is 077, and a test of a private folder read the two apart.
        command.splice(..0, [OWN_KERNEL, "--", "sh", "-c", r#"umask 077; exec "$@""#, "sh"].map(str::to_owned));
    }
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

fn add_target(out: &mut BTreeSet<String>, target: &str, added: impl FnOnce(String)) {
    if literal(target) && target.contains('-') {
        let ask = format!("{RUST_TARGET}={target}");
        if out.insert(ask.clone()) { added(ask); }
    }
}

/// What put a requirement in a submit's ask.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Added { Caller, RepoToolchain, TestNeeds, CommandTarget, SourceScript, EnvTarget }

impl Added {
    /// The words a job's refusal gives for what put the requirement there, or "" for the caller's own.
    pub(crate) fn said(self) -> &'static str {
        match self {
            Added::Caller => "",
            Added::RepoToolchain => "this repo's source pins the toolchain",
            Added::TestNeeds => "this repo's source declares it for the tests it may run",
            Added::CommandTarget | Added::EnvTarget => "the command builds that target",
            Added::SourceScript => "a script this repo runs reads it from its source",
        }
    }
}

/// What a submit's requirements are, and what put each of them there (engine.rs names both in a refusal that leaves one out).
pub(crate) type AddedAsks = Vec<(String, Added)>;

/// `repo_toolchain` (engine.rs REQUIRE_REPO_TOOLCHAIN, on for a Rust job): the toolchains its source pins join the requirements.
/// `test_needs` (engine.rs REQUIRE_TEST_NEEDS): so do the needs its source declares for the packages whose tests it may run.
pub(crate) fn requested(req: &SubmitRequest, cfg: &compiler_use::CompilerUseCatalog, timeout: Duration, repo_toolchain: bool, test_needs: bool) -> Result<(Vec<String>, AddedAsks), FabError> {
    reject_unreserved_pair(req)?;
    let mut out = declared(req)?;
    let mut added: Vec<(String, Added)> = out.iter().cloned().map(|r| (r, Added::Caller)).collect();
    let extend = |out: &mut BTreeSet<String>, added: &mut Vec<(String, Added)>, by: Added, rs: Vec<String>| {
        for r in rs { if out.insert(r.clone()) { added.push((r, by)); } }
    };
    let target = |out: &mut BTreeSet<String>, added: &mut Vec<(String, Added)>, by: Added, t: &str| add_target(out, t, |r| added.push((r, by)));
    if repo_toolchain {
        extend(&mut out, &mut added, Added::RepoToolchain, repo_toolchains(req, timeout));
    }
    if test_needs {
        let needs = selected_test_needs(req, cfg, timeout);
        // The submit door judged the sender's asks against their grants, and `requires` also says whether a job is sandboxed.
        if let Some(ask) = needs.iter().find(|n| widens(n)) {
            return Err(FabError::bad_request(format!("the source's Cargo.toml asks for {ask} in [workspace.metadata.fab.test_needs]: a source says what a node must have, never what its job may do. Take it out there; the sender asks for it with --require {ask}, under its own grant")));
        }
        extend(&mut out, &mut added, Added::TestNeeds, needs.into_iter().collect());
    }
    if let Some(t) = req.env.get("CARGO_BUILD_TARGET") { target(&mut out, &mut added, Added::EnvTarget, t); }
    let argv: Vec<_> = req.command.iter().map(String::as_str).collect();
    compiler_use::visit_rust_targets(&argv, cfg, req.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("BUILD")), |t| target(&mut out, &mut added, Added::CommandTarget, t));
    if let Some(script) = compiler_use::literal_inline_script(&argv, cfg).filter(|s| s.len() <= SCRIPT_LIMIT) {
        compiler_use::visit_script_rust_targets(script, cfg, |t| target(&mut out, &mut added, Added::SourceScript, t));
    } else if let (None, Some(bare), Some(tree), Some(path)) = (&req.workdir, &req.source_bare_dir,
        req.verified_tree.as_deref(), compiler_use::literal_script_path(&argv, cfg)) {
        if let Some(script) = source_blob(bare, tree, path, timeout)? {
            compiler_use::visit_script_rust_targets(&script, cfg, |t| target(&mut out, &mut added, Added::SourceScript, t));
        }
    }
    if out.len() > MAX_REQUIREMENTS { return Err(FabError::bad_request("more than 64 effective requirements")); }
    let prefix = "rust_target=";
    if out.iter().any(|r| r.starts_with(prefix)) {
        if let Some(channel) = toolchain_for_targets(req, timeout)? {
            let moved = out.into_iter().map(|req| {
                let Some(target) = req.strip_prefix(prefix) else { return Ok(req); };
                let pair = format!("{channel}+{target}");
                if !literal(&pair) { return Err(FabError::bad_request("Rust toolchain and target name is too long")); }
                Ok(format!("{RUST_TOOLCHAIN_TARGET}={pair}"))
            }).collect::<Result<Vec<_>, _>>()?;
            // Carry each requirement's origin across the rename: a pair the caller asked stays the caller's. Read the origins
            // BEFORE the retain drops the very keys it looks them up by: a pair the pin made of a target the command builds is
            // the command's, not the caller's.
            let origin = added.iter().map(|(r, b)| (r.clone(), *b)).collect::<BTreeMap<_, _>>();
            added.retain(|(r, _)| !r.starts_with(prefix));
            added.extend(moved.iter().map(|ask| {
                let target = ask.split_once('+').map(|(_, t)| t).unwrap_or_default();
                (ask.clone(), origin.get(&format!("{prefix}{target}")).copied().unwrap_or(Added::Caller))
            }));
            return Ok((moved, added));
        }
    }
    Ok((out.into_iter().collect(), added))
}

/// A checkout's source-root Rustup pin overrides the node default. An explicit submit-env
/// override takes precedence over the source pin. Never inspect a mutable workdir.
fn toolchain_for_targets(req: &SubmitRequest, timeout: Duration) -> Result<Option<String>, FabError> {
    Ok(source_toolchain(req, timeout)?.map(|(channel, _)| channel))
}

/// The channel Rustup selects for this job, with the targets the source's toolchain file lists for it (none under an
/// env override, which names no targets): rustup adds a listed target on the job's first cargo call.
fn source_toolchain(req: &SubmitRequest, timeout: Duration) -> Result<Option<(String, Vec<String>)>, FabError> {
    let validate = |channel: &str, targets: Vec<String>| -> Result<Option<(String, Vec<String>)>, FabError> {
        if !valid_channel(channel) {
            return Err(FabError::new(ErrorCode::PlacementUnknown, "Rust toolchain pin is not a literal channel"));
        }
        Ok(Some((channel.to_owned(), targets)))
    };
    if let Some(channel) = req.env.get("RUSTUP_TOOLCHAIN").filter(|s| !s.is_empty()) { return validate(channel, Vec::new()); }
    let (None, Some(bare), Some(tree)) = (&req.workdir, &req.source_bare_dir, req.verified_tree.as_deref()) else { return Ok(None); };
    // Rustup prefers the legacy spelling when both files exist. Both can contain TOML.
    for (path, legacy) in [("rust-toolchain", true), ("rust-toolchain.toml", false)] {
        let Some(text) = source_blob_with_mode(bare, tree, path, timeout, true)? else { continue; };
        if legacy && valid_channel(text.trim()) { return validate(text.trim(), Vec::new()); }
        let doc = text.parse::<toml::Table>().ok();
        let toolchain = doc.as_ref().and_then(|d| d.get("toolchain"));
        let channel = toolchain.and_then(|v| v.get("channel")).and_then(toml::Value::as_str);
        let targets = toolchain.and_then(|v| v.get("targets")).and_then(toml::Value::as_array).into_iter().flatten()
            .filter_map(toml::Value::as_str).filter(|t| literal(t) && t.contains('-')).map(str::to_owned).collect();
        return validate(channel.unwrap_or_default(), targets);
    }
    Ok(None)
}

/// The toolchains, and pinned targets, a Rust job of this source needs installed on its node, as
/// `rust_toolchain=CHANNEL` and `rust_toolchain_target=CHANNEL+TARGET` requirements, since a job sees the node's
/// Rustup home read-only and so cannot install one. The channel Rustup selects (RUSTUP_TOOLCHAIN, else the source's
/// rust-toolchain or rust-toolchain.toml) with the targets that file lists, and the rust-version the root
/// Cargo.toml states for its workspace or package: the floor an MSRV leg builds with. The node provisioning census
/// (fab-suite registered_rust_pins, cargo_msrv) installs each node's toolchains by the same rule; the components a
/// toolchain file lists have no probe yet, so they are not required. A pin that cannot be read adds nothing, so the
/// job places as it did before.
fn repo_toolchains(req: &SubmitRequest, timeout: Duration) -> Vec<String> {
    let mut pins = Vec::new();
    if let Ok(Some((channel, targets))) = source_toolchain(req, timeout) {
        pins.extend(targets.iter().map(|t| format!("{channel}+{t}")).filter(|pair| literal(pair)).map(|pair| format!("{RUST_TOOLCHAIN_TARGET}={pair}")));
        pins.push(format!("{RUST_TOOLCHAIN}={channel}"));
    }
    if let (None, Some(bare), Some(tree)) = (&req.workdir, &req.source_bare_dir, req.verified_tree.as_deref()) {
        if let Some(msrv) = source_blob(bare, tree, "Cargo.toml", timeout).ok().flatten().as_deref().and_then(cargo_msrv) {
            pins.push(format!("{RUST_TOOLCHAIN}={msrv}"));
        }
    }
    pins
}

/// The needs a job's source declares for the tests it may run on its node, from the workspace manifest's
/// `[workspace.metadata.fab.test_needs]` (PACKAGE = ["KIND=VALUE",...]): the Rust analogue of a Python module's
/// FAB_NEEDS (test_options.rs), declared where the package's tests live, so fabd holds no test or package names. A
/// package's needs join when the job may run its tests (TestSelection). A workdir job, an unverified tree, a
/// manifest that does not read or declares none adds nothing, so the job places as it did before.
fn selected_test_needs(req: &SubmitRequest, cfg: &compiler_use::CompilerUseCatalog, timeout: Duration) -> BTreeSet<String> {
    let argv: Vec<_> = req.command.iter().map(String::as_str).collect();
    let test_kind = req.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("TEST"));
    let selections = test_selections(&argv, test_kind, cfg);
    let (false, None, Some(bare), Some(tree)) = (selections.is_empty(), &req.workdir, &req.source_bare_dir, req.verified_tree.as_deref()) else {
        return BTreeSet::new();
    };
    let Some(manifest) = compiler_use::WORKSPACE_MANIFESTS.into_iter()
        .filter_map(|path| source_blob(bare, tree, path, timeout).ok().flatten())
        .find(|text| compiler_use::manifest_declares_workspace(text)) else { return BTreeSet::new() };
    manifest_test_needs(&manifest).into_iter()
        .filter(|(package, _)| selections.iter().any(|s| s.selects(package)))
        .flat_map(|(_, needs)| needs).collect()
}

/// `[workspace.metadata.fab.test_needs]`: each package's literal KIND=VALUE needs; anything else in the table states none.
/// `requested` refuses one that would widen what the job may do.
fn manifest_test_needs(text: &str) -> BTreeMap<String, Vec<String>> {
    let Ok(doc) = text.parse::<toml::Table>() else { return BTreeMap::new() };
    let table = doc.get("workspace").and_then(|w| w.get("metadata")).and_then(|m| m.get("fab")).and_then(|f| f.get("test_needs"));
    table.and_then(toml::Value::as_table).into_iter().flatten().filter_map(|(package, needs)| {
        let needs: Vec<String> = needs.as_array()?.iter().filter_map(toml::Value::as_str)
            .filter(|s| s.split_once('=').is_some_and(|(k, v)| literal(k) && literal(v))).map(str::to_owned).collect();
        (!needs.is_empty()).then(|| (package.clone(), needs))
    }).collect()
}

/// The packages whose tests one command of a job may run.
#[derive(Debug, PartialEq, Eq)]
enum TestSelection {
    /// `cargo test -p A -p B`: those packages only.
    Packages(BTreeSet<String>),
    /// `cargo test` with no -p (its working directory is not read), `--workspace` or `--all`, less each `--exclude`; and a
    /// test job's opaque step: a script of the tree, or a shell script that does not read as words.
    Workspace { exclude: BTreeSet<String> },
}

impl TestSelection {
    fn selects(&self, package: &str) -> bool {
        match self {
            Self::Packages(packages) => packages.contains(package),
            Self::Workspace { exclude } => !exclude.contains(package),
        }
    }
}

/// What the job's commands may test: each `cargo test`, `cargo t` or `cargo nextest` in the argv or its literal shell
/// script (a wrapper before cargo, such as timeout or env, is read through), and, for a TEST job, the whole workspace when
/// a step is opaque: a script of the tree (a relative program path, or a shell given one, as the land gate's
/// `bash scripts/land-gate` is), or a shell script the classifier's words cannot read. A job that runs no test of the tree
/// (a plain shell read, a build) selects nothing.
fn test_selections(argv: &[&str], test_kind: bool, cfg: &compiler_use::CompilerUseCatalog) -> Vec<TestSelection> {
    let (mut out, mut opaque) = (Vec::new(), false);
    let mut visit = |cmd: &[&str]| {
        if let Some(selection) = cargo_test_selection(cmd, cfg) { out.push(selection); }
        else if runs_tree_script(cmd, cfg) { opaque = true; }
    };
    match compiler_use::literal_inline_script(argv, cfg) {
        Some(script) => match compiler_use::script_commands(script) {
            Some(commands) => for cmd in &commands { visit(&compiler_use::command_words(cmd)); },
            None => opaque = true,
        },
        None => visit(argv),
    }
    if opaque && test_kind { out.push(TestSelection::Workspace { exclude: BTreeSet::new() }); }
    out
}

fn runs_tree_script(cmd: &[&str], cfg: &compiler_use::CompilerUseCatalog) -> bool {
    let relative = |p: &str| p.contains('/') && !p.starts_with('/');
    cmd.first().is_some_and(|&prog| relative(prog)) || compiler_use::literal_script_path(cmd, cfg).is_some_and(|p| !p.starts_with('/'))
}

/// The selection of a cargo test command: the first `cargo` word, its leading options and `+toolchain`, then a test
/// subcommand, then its -p/--package, --workspace/--all and --exclude up to `--`. A package spec's `@version` is dropped; a
/// glob or unexpanded shell variable may match any package, so it selects the workspace.
fn cargo_test_selection(cmd: &[&str], cfg: &compiler_use::CompilerUseCatalog) -> Option<TestSelection> {
    let at = cmd.iter().position(|w| w.rsplit('/').next() == Some("cargo"))?;
    let args = &cmd[at + 1..];
    let values = cfg.value_options.get("cargo").map_or(&[][..], Vec::as_slice);
    let mut i = usize::from(args.first().is_some_and(|a| a.starts_with('+')));
    while let Some(&a) = args.get(i) {
        if values.iter().any(|v| v == a) { i += 2; } else if a.starts_with('-') { i += 1; } else { break; }
    }
    if !matches!(args.get(i).copied(), Some("test" | "t" | "nextest")) { return None; }
    let (mut packages, mut exclude, mut workspace) = (BTreeSet::new(), BTreeSet::new(), false);
    let spec = |s: &str| s.split('@').next().unwrap_or(s).to_owned();
    let mut words = args[i + 1..].iter().copied().take_while(|&w| w != "--");
    while let Some(w) = words.next() {
        match w {
            "-p" | "--package" => packages.extend(words.next().map(spec)),
            "--exclude" => exclude.extend(words.next().map(spec)),
            "--workspace" | "--all" => workspace = true,
            _ => if let Some(p) = w.strip_prefix("--package=").or_else(|| w.strip_prefix("-p=")).or_else(|| w.strip_prefix("-p")) {
                packages.insert(spec(p));
            } else if let Some(p) = w.strip_prefix("--exclude=") {
                exclude.insert(spec(p));
            },
        }
    }
    if workspace || packages.is_empty() || packages.iter().any(|p| p.contains(['*', '?', '[', '$', '{'])) {
        return Some(TestSelection::Workspace { exclude });
    }
    Some(TestSelection::Packages(packages))
}

/// fab-suite cargo_msrv: the first of [workspace.package] and [package] whose rust-version is a literal N.N or N.N.N. An
/// inherited one (rust-version.workspace = true) or a manifest that does not parse states none.
fn cargo_msrv(text: &str) -> Option<String> {
    let doc = text.parse::<toml::Table>().ok()?;
    let literal = |v: &&str| { let parts: Vec<_> = v.split('.').collect(); (2..=3).contains(&parts.len()) && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) };
    let msrv = [doc.get("workspace").and_then(|w| w.get("package")), doc.get("package")].into_iter().flatten()
        .find_map(|table| table.get("rust-version")?.as_str().filter(literal).map(str::to_owned));
    msrv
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

#[cfg(test)]
thread_local! { static GIT_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub(crate) fn source_git(bare: &Path) -> Command {
    #[cfg(test)]
    GIT_STARTS.with(|n| n.set(n.get() + 1));
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY").env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .arg("--git-dir").arg(bare);
    cmd
}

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
    if fleetd_judge::GitOid::from_hex(tree).is_none() { return Err(module_read_error()); }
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
            ["100644" | "100755", "blob", oid, size] if fleetd_judge::GitOid::from_hex(oid).is_some() => {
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
    let batch = capped(source_git(bare).args(["cat-file", "--batch"]), Some(input.as_bytes()), timeout, frames_len(&frames) + 1)
        .map_err(|_| module_read_error())?;
    if !batch.ok() || !batch.err.is_empty() { return Err(module_read_error()); }
    for (path, body) in batch_bodies(&batch.out, frames).ok_or_else(module_read_error)? {
        sources.insert(path.clone(), String::from_utf8_lossy(body).into_owned());
    }
    Ok(sources)
}

/// What `git cat-file --batch` prints for `frames`: each blob's header line, its bytes and a newline.
fn frames_len<P>(frames: &[(P, String, usize)]) -> usize { frames.iter().map(|(_, header, size)| header.len() + size + 1).sum() }

/// The bodies of one `cat-file --batch` answer, in the asked order; None unless it is those blobs whole and nothing else.
fn batch_bodies<P>(out: &[u8], frames: Vec<(P, String, usize)>) -> Option<Vec<(P, &[u8])>> {
    let (mut rest, mut bodies) = (out, Vec::with_capacity(frames.len()));
    for (path, header, size) in frames {
        let (body, tail) = rest.strip_prefix(header.as_bytes())?.split_at_checked(size)?;
        rest = tail.strip_prefix(b"\n")?;
        bodies.push((path, body));
    }
    rest.is_empty().then_some(bodies)
}

/// The files of a source tree every Rust submit asks for, some by several of its checks: read together, once per tree.
const STANDING_FILES: [&str; 4] = ["Cargo.toml", "rust/Cargo.toml", "rust-toolchain", "rust-toolchain.toml"];
/// How many files of source trees are kept, each at most SCRIPT_LIMIT bytes.
const SOURCE_FILES_KEPT: usize = 256;

/// What a tree holds at a path. The tree's id names it for good, so a read one is kept (`source_file`).
#[derive(Clone)]
enum SourceFile {
    Absent,
    Text(std::sync::Arc<str>),
    /// A link, a directory, or a blob past SCRIPT_LIMIT or not UTF-8.
    Unreadable,
}

type KeptFile = ((std::path::PathBuf, String, String), SourceFile);
static SOURCE_FILES: std::sync::Mutex<std::collections::VecDeque<KeptFile>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// `path` in `tree`: kept from an earlier read, or read now by one listing and one `cat-file --batch` for all it
/// asks. Ok(None): git answered no such tree or not those blobs whole. That, and an error (no git, a timeout), is
/// never kept.
fn source_file(bare: &Path, tree: &str, path: &str, timeout: Duration) -> Result<Option<SourceFile>, &'static str> {
    let is = |k: &KeptFile, p: &str| k.0.0 == bare && k.0.1 == tree && k.0.2 == p;
    if let Some((_, held)) = SOURCE_FILES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|k| is(k, path)) { return Ok(Some(held.clone())); }
    let asked = if STANDING_FILES.contains(&path) { STANDING_FILES.to_vec() } else { vec![path] };
    let listing = capped(source_git(bare).args(["--literal-pathspecs", "ls-tree", "-zl", tree, "--"]).args(&asked), None, timeout, 8 * 1024).map_err(|_| "failed")?;
    if !listing.finished() { return Err("timed out"); }
    if listing.code() != Some(0) { return Ok(None); }
    let Ok(rows) = std::str::from_utf8(&listing.out) else { return Ok(None) };
    let mut found: BTreeMap<&str, SourceFile> = asked.iter().map(|p| (*p, SourceFile::Absent)).collect();
    let (mut input, mut frames) = (String::new(), Vec::new());
    for row in rows.split_terminator('\0') {
        let Some((head, name)) = row.split_once('\t') else { return Ok(None) };
        let Some(slot) = found.get_mut(name) else { return Ok(None) };
        *slot = SourceFile::Unreadable;
        let ["100644" | "100755", "blob", oid, size] = head.split_ascii_whitespace().collect::<Vec<_>>()[..] else { continue };
        let Ok(size) = size.parse::<usize>() else { return Ok(None) };
        if fleetd_judge::GitOid::from_hex(oid).is_none() { return Ok(None); }
        if size > SCRIPT_LIMIT { continue; }
        input.push_str(oid);
        input.push('\n');
        frames.push((name, format!("{oid} blob {size}\n"), size));
    }
    if !frames.is_empty() {
        let batch = capped(source_git(bare).args(["cat-file", "--batch"]), Some(input.as_bytes()), timeout, frames_len(&frames) + 1).map_err(|_| "failed")?;
        if !batch.finished() { return Err("timed out"); }
        let Some(bodies) = batch_bodies(&batch.out, frames).filter(|_| batch.ok()) else { return Ok(None) };
        for (name, body) in bodies {
            if let Ok(text) = std::str::from_utf8(body) { found.insert(name, SourceFile::Text(text.into())); }
        }
    }
    let wanted = found.get(path).cloned();
    let mut kept = SOURCE_FILES.lock().unwrap_or_else(|e| e.into_inner());
    for (name, file) in found {
        if kept.iter().any(|k| is(k, name)) { continue; }
        if kept.len() >= SOURCE_FILES_KEPT { kept.pop_front(); }
        kept.push_back(((bare.to_owned(), tree.to_owned(), name.to_owned()), file));
    }
    Ok(wanted)
}

fn source_blob_with_mode(bare: &Path, tree: &str, path: &str, timeout: Duration, strict: bool) -> Result<Option<String>, FabError> {
    let path = path.strip_prefix("./").unwrap_or(path);
    if fleetd_judge::GitOid::from_hex(tree).is_none() || path.len() > 512
        || path.split('/').any(|part| part.is_empty() || part == "." || part == ".." || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))) {
        return Ok(None);
    }
    let fail = |why: &str| FabError::new(ErrorCode::PlacementUnknown, format!("source script inspection {why} for '{path}'"));
    match source_file(bare, tree, path, timeout).map_err(fail)? {
        Some(SourceFile::Text(text)) => Ok(Some(text.as_ref().to_owned())),
        Some(SourceFile::Absent) => Ok(None),
        _ if strict => Err(fail("could not read a bounded regular blob")),
        _ => Ok(None),
    }
}

/// `--require probe=NAME`: a node holds NAME while its periodic probe, run as the job login, finds every path and program
/// `node.capability_probes` lists for NAME. The probe measures it each pass; no inventory word stands in for it.
pub(crate) const PROBE: &str = "probe";
/// The setting: `{ NAME: { rw: [PATH], present: [PATH], programs: [PROGRAM], versions: [PROGRAM@VERSION] } }`. `rw`: the
/// job login can read and write PATH (a device such as /dev/kvm, a socket); `present`: PATH exists (/run/systemd/system:
/// systemd is PID 1); `programs`: on the job PATH (`~/.cargo/bin:~/.elan/bin:~/.local/bin` ahead of the login's);
/// `versions`: PROGRAM reports exactly VERSION (scripts/package-release --needs prints the compilers a release build
/// needs in this form, so a package job places only on a box that has those exact versions).
pub(crate) const CAPABILITY_PROBES_SETTING: &str = "node.capability_probes";
/// `host_fact=FACT`: a fact of the node's host that a test reading the real host needs, measured by the probe's
/// `host_fact FACT...` line (`-` for none), printed beside the `probe` line whatever the setting names, so it is the only
/// evidence and a node with no reading is unknown. The facts (HOST_FACTS_SH):
/// - `fab_account`: the job login is `fab`, an account that is the jobs' own; a person's account never holds it.
/// - `user_slice_cpu`: user.slice delegates cpu and at least one user-*.slice has a readable numeric cpu.weight
///   (fleetd-fab's node_probe_sensor real-host test reads it).
/// - `unix_sock_diag`: unix_diag is loaded, built in or installed for possible autoload. Presence does not guarantee
///   that the live NETLINK_SOCK_DIAG dump read by fleetd-infra and fleetd-bones will succeed.
pub(crate) const HOST_FACT: &str = "host_fact";
/// FAB_PROBE_ROOT (unset on a node) roots the host paths for a test.
const HOST_FACTS_SH: &str = r#"  P="${FAB_PROBE_ROOT:-}"; F=
  U="$P/sys/fs/cgroup/user.slice"
  if grep -qsE '(^|[[:space:]])cpu([[:space:]]|$)' "$U/cgroup.subtree_control"; then
    for W in "$U"/user-*.slice/cpu.weight; do
      [[ -f $W && -r $W ]] || continue
      weight=$(<"$W") 2>/dev/null || continue
      if [[ $weight =~ ^0*([0-9]{1,10})$ ]] && (( 10#${BASH_REMATCH[1]} <= 4294967295 )); then
        F="$F user_slice_cpu"; break
      fi
    done
  fi
  M="$P/lib/modules/$(uname -r 2>/dev/null)"
  if [[ -d $P/sys/module/unix_diag ]] || grep -qsE '(^|/)unix_diag[.]ko$' "$M/modules.builtin"; then
    F="$F unix_sock_diag"
  elif ! grep -qsE '^[1-9][0-9]*$' "$P/proc/sys/kernel/modules_disabled"; then
    while IFS=: read -r path deps; do
      [[ $path != /* && /$path/ != */../* && -f $M/$path ]] || continue
      F="$F unix_sock_diag"; break
    done < <(grep -sE '^([^:]+/)?unix_diag[.]ko([.](gz|xz|zst))?:' "$M/modules.dep")
  fi
  UH_BIN="$UH"; if [[ -n $P && -n $UH ]]; then UH_BIN="$P$UH"; fi
  if [[ -n $UH_BIN && -x $UH_BIN ]] && B=$(command -v bwrap) && D=$(mktemp -d -p "${R:-/tmp}" .userns-probe.XXXXXX 2>/dev/null || mktemp -d); then
    if cp -- "$B" "$D/bwrap" && chmod 755 "$D/bwrap" && timeout 5 "$UH_BIN" "$D/bwrap" --dev-bind / / --die-with-parent --unshare-pid --proc /proc -- \
      "$D/bwrap" --unshare-user --unshare-pid --dev-bind / / --proc /proc -- true; then F="$F userns_helper"; fi >/dev/null 2>&1
    rm -rf -- "$D"
  fi
  if [[ $(id -un 2>/dev/null) == fab ]]; then F="$F fab_account"; fi
  printf 'host_fact%s\n' "${F:- -}"
"#;
/// `lean_toolchain=VERSION` (such as v4.30.0): the login's Elan holds leanprover/lean4:VERSION, whose lean and lake a job
/// runs (node_runner.rs REMOTE_RUN_SH links it into the job's home). Measured by the probe's `lean_toolchain VERSION...` line
/// (`-` for none), read from the Elan home's own directories, so no elan runs in a liveness probe.
pub(crate) const LEAN_TOOLCHAIN: &str = "lean_toolchain";
const MAX_LEAN_TOOLCHAINS: usize = 32;
/// The most bytes the `lean_toolchain` line holds: LEAN_TOOLCHAINS_SH prints at most 32 names (as many toolchains as
/// RUST_TARGET_SH reads) of at most 128 bytes.
pub(crate) const LEAN_LINE_LIMIT: usize = LEAN_TOOLCHAIN.len() + 1 + MAX_LEAN_TOOLCHAINS * 129;
const LEAN_TOOLCHAINS_SH: &str = r#"  T=; N=0
  if [[ -x $H/.elan/bin/lake && -x $H/.elan/bin/lean ]]; then
    for D in "$H"/.elan/toolchains/leanprover--lean4---*; do
      V=${D##*/leanprover--lean4---}
      [[ $V =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$ && $V != *..* && -x $D/bin/lake && -x $D/bin/lean ]] || continue
      N=$((N+1)); [ "$N" -le 32 ] || break
      T="$T $V"
    done
  fi
  printf 'lean_toolchain%s\n' "${T:- -}"
"#;
pub(crate) const JOB_ASK_KINDS: [&str; 5] = ["sandbox", "root", "userns", "os", "docker"];
/// The most bytes those lines hold.
pub(crate) const JOB_ASK_LINES_LIMIT: usize = 112;
/// $H, $P: capability_probes_sh and HOST_FACTS_SH, which come before it in one shell.
const JOB_ASKS_SH: &str = r#"  A=-; O="$HOME/.cache/fleet/fab-ask-overlay"
  if command -v bwrap >/dev/null 2>&1 && mkdir -p "$O" 2>/dev/null && bwrap --dev-bind / / --overlay-src "$O" --tmp-overlay /tmp --die-with-parent -- true </dev/null >/dev/null 2>&1; then A=bwrap; fi
  printf 'sandbox %s\n' "$A"
  A=-; if [ "$(stat -c %u /usr/bin/env 2>/dev/null)" = 0 ]; then A=uid0; fi
  printf 'root %s\n' "$A"
  A=-; if [[ -x $P/usr/local/libexec/fab-userns ]] && "$P/usr/local/libexec/fab-userns" -Urn true </dev/null >/dev/null 2>&1; then A=1; fi
  printf 'userns %s\n' "$A"
  A=$(uname -s 2>/dev/null) || A=; A=${A,,}
  printf 'os %s\n' "${A:--}"
  A=-; if [[ -S $P/var/run/docker.sock && -w $P/var/run/docker.sock ]] && command -v docker >/dev/null 2>&1; then A=socket; fi
  printf 'docker %s\n' "$A"
"#;
const MAX_CAPABILITY_PROBES: usize = 64;
// The tag and newline plus one space and at most 128 literal bytes per name.
pub(crate) const PROBE_LINE_LIMIT: usize = PROBE.len() + 1 + MAX_CAPABILITY_PROBES * 129;

/// `PROGRAM@VERSION` of a `versions` item: the program the login runs and the exact version it must report. A version is
/// the token the program prints (`rustc 1.100.0 (…)` holds 1.100.0, and not 1.100), so a near version does not hold.
fn version_pair(s: &str) -> Option<(&str, &str)> {
    let (program, version) = s.split_once('@')?;
    (literal(program) && literal(version) && !program.contains('/')).then_some((program, version))
}

/// $1 the program, $2 the version it must report: the first line of `--version`, else of `version` (what zig
/// prints), holding only when $2 stands as a whole token of it. Bounded so no compiler can hold the probe. HOME is
/// the node root's here, as in a job, and a job's rustup reads the login's toolchains (node_runner): without that,
/// rustc is rustup's own program with no toolchain, and no box held a version it had.
const VERSION_SH: &str = r#"  export RUSTUP_HOME="${RUSTUP_HOME:-$H/.rustup}"
  fab_probe_version() {
    local V
    V=$(timeout -k 1 5 "$1" --version 2>&1 </dev/null | head -c 256 | head -n 1)
    case " $V " in *" $2 "*) return 0 ;; esac
    V=$(timeout -k 1 5 "$1" version 2>&1 </dev/null | head -c 256 | head -n 1)
    case " $V " in *" $2 "*) return 0 ;; esac
    return 1
  }
"#;

/// `node.userns_helper`: absent is the default, empty is off.
pub(crate) fn valid_userns_helper(value: &Value) -> Result<&str, String> {
    value.as_str().filter(|s| s.is_empty() || probe_path(s))
        .ok_or_else(|| format!("policy.{USERNS_HELPER_SETTING} must be an absolute plain path (A-Z a-z 0-9 . _ / + : @ -, no '..'), or empty for none"))
}

pub(crate) fn configured_userns_helper(extra: &BTreeMap<String, Value>) -> &str {
    extra.get(USERNS_HELPER_SETTING).map_or(DEFAULT_USERNS_HELPER, |v| valid_userns_helper(v).unwrap_or_default())
}

fn probe_path(s: &str) -> bool {
    s.starts_with('/') && s.len() <= 256 && crate::node_runner::valid_browsers_dir(s)
}

/// The probe's shell for `node.capability_probes`: one line, `probe NAME...` (the names that hold) or `probe -` (none,
/// or no setting), so a name no node is set to probe reads absent on every answered node and refuses at submit.
pub(crate) fn capability_probes_sh(setting: Option<&Value>, userns_helper: &str) -> Result<String, String> {
    let bad = |why: &str| format!("policy.{CAPABILITY_PROBES_SETTING} {why}");
    let mut sh = String::from("(\n  H=\"${FABD_LOGIN_HOME:-$HOME}\"; PATH=\"$H/.cargo/bin:$H/.elan/bin:$H/.local/bin:$PATH\"; L=\n");
    let probes = match setting {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_object().ok_or_else(|| bad("must be an object of NAME: {rw, present, programs, versions}"))?),
    };
    if probes.is_some_and(|p| p.len() > MAX_CAPABILITY_PROBES) { return Err(bad("names at most 64 probes")); }
    // A name's tests, then the version measure only when a name asks for one: a box that probes no version runs no extra
    // program in its periodic probe (the probe runs on every admission).
    let mut lines = Vec::new();
    let mut measured_versions = false;
    for (name, spec) in probes.into_iter().flatten() {
        if !known_literal(name) { return Err(bad(&format!("name '{name}' must be a literal other than the reserved word unknown"))); }
        let spec = spec.as_object().ok_or_else(|| bad(&format!("{name} must be an object of rw, present, programs and versions lists")))?;
        let mut tests = Vec::new();
        for (key, items) in spec {
            if !matches!(key.as_str(), "rw" | "present" | "programs" | "versions") {
                return Err(bad(&format!("{name} has unknown key '{key}' (rw, present, programs, versions)")));
            }
            let items = items.as_array().filter(|a| a.len() <= 16).ok_or_else(|| bad(&format!("{name}.{key} must be a list of at most 16 strings")))?;
            for item in items {
                let s = item.as_str().ok_or_else(|| bad(&format!("{name}.{key} must hold strings")))?;
                let q = format!("'{s}'");
                match key.as_str() {
                    "versions" => {
                        let Some((program, version)) = version_pair(s) else {
                            return Err(bad(&format!("{name}.versions '{s}' must be PROGRAM@VERSION, a program name and the exact version it must report")));
                        };
                        measured_versions = true;
                        tests.push(format!("fab_probe_version '{program}' '{version}'"));
                    }
                    "rw" if probe_path(s) => tests.push(format!("[ -r {q} ] && [ -w {q} ]")),
                    "present" if probe_path(s) => tests.push(format!("[ -e {q} ]")),
                    "programs" if literal(s) => tests.push(format!("command -v {q} >/dev/null 2>&1")),
                    "rw" | "present" => return Err(bad(&format!("{name}.{key} '{s}' must be an absolute plain path"))),
                    "programs" => return Err(bad(&format!("{name}.programs '{s}' must be a program name, not a path"))),
                    _ => return Err(bad(&format!("{name} has unknown key '{key}' (rw, present, programs, versions)"))),
                }
            }
        }
        if tests.is_empty() { return Err(bad(&format!("{name} lists nothing to probe"))); }
        lines.push(format!("  if {}; then L=\"$L {name}\"; fi\n", tests.join(" && ")));
    }
    // The measure runs a program and reads the first line it prints, bounded: a compiler that hangs or floods cannot hold
    // the liveness probe, and a name whose program is absent reads absent.
    if measured_versions { sh.push_str(VERSION_SH); }
    sh.extend(lines);
    sh.push_str("  printf 'probe%s\\n' \"${L:- -}\"\n");
    sh.push_str(&format!("  UH='{}'\n", if probe_path(userns_helper) { userns_helper } else { "" }));
    sh.push_str(HOST_FACTS_SH);
    sh.push_str(LEAN_TOOLCHAINS_SH);
    sh.push_str(JOB_ASKS_SH);
    sh.push(')');
    // This is passed alongside the regular inventory script in a single bash -c argument.
    if sh.len() > SCRIPT_LIMIT { return Err(bad("rendered probes exceed the 64 KiB script limit")); }
    Ok(sh)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Evidence { Supported, Unsupported, Unknown }

pub(crate) fn evidence(node: &NodeRecord, requirement: &str) -> Evidence {
    let requirement = if requirement == USERNS_SANDBOXED_ASK { USERNS_HELPER_FACT } else { requirement };
    let Some((kind, value)) = requirement.split_once('=') else { return Evidence::Unsupported; };
    // An inventory declaration cannot speak for a job's mount namespace, and nothing measures it: no node can hold it.
    if kind == "mount_propagation" { return Evidence::Unsupported; }
    if kind == RUST_TOOLCHAIN {
        return match node.extra.get("capabilities").and_then(|doc| doc.get(RUST_TOOLCHAIN_TARGET)) {
            Some(Value::Array(pairs)) if pairs.iter().all(|v| v.as_str().is_some_and(known_literal)) => {
                if toolchains(pairs.iter().filter_map(Value::as_str)).any(|c| c == value) { Evidence::Supported } else { Evidence::Unsupported }
            }
            _ => Evidence::Unknown,
        };
    }
    let caps = node.extra.get("capabilities");
    match caps.and_then(|doc| doc.get(kind)) {
        // Only the node's inventory could state it, and it was read and does not.
        None if !measured(kind) && caps.is_some_and(Value::is_object) => Evidence::Unsupported,
        Some(Value::String(s)) if known_literal(s) => {
            if s == value { Evidence::Supported } else { Evidence::Unsupported }
        }
        Some(Value::Array(values)) if values.iter().all(|v| v.as_str().is_some_and(known_literal)) => {
            if values.iter().any(|v| v.as_str() == Some(value)) { Evidence::Supported } else { Evidence::Unsupported }
        }
        _ => Evidence::Unknown,
    }
}

/// Whether the node probe measures KIND: a node with no reading of one may hold it.
pub(crate) fn measured(kind: &str) -> bool { kind == RUST_TOOLCHAIN || crate::probe::PROBE_CAPABILITIES.contains(&kind) }

/// Since when KIND, once read on this node, has not been (probe::CAPABILITIES_UNREAD), in ms.
pub(crate) fn unread_ms(node: &NodeRecord, kind: &str, now: u64) -> Option<u64> {
    let read_as = if kind == RUST_TOOLCHAIN { RUST_TOOLCHAIN_TARGET } else { kind };
    node.extra.get(crate::probe::CAPABILITIES_UNREAD)?.get(read_as)?.as_u64().map(|since| now.saturating_sub(since))
}

/// The KIND of a KIND=VALUE requirement.
pub(crate) fn kind(requirement: &str) -> &str { requirement.split_once('=').map_or(requirement, |(k, _)| k) }

/// What the node's inventory names of `kind`, for the words of a refusal.
pub(crate) fn held<'a>(node: &'a NodeRecord, kind: &str) -> Vec<&'a str> {
    if kind == RUST_TOOLCHAIN {
        return toolchains(held(node, RUST_TOOLCHAIN_TARGET).into_iter()).collect::<BTreeSet<_>>().into_iter().collect();
    }
    match node.extra.get("capabilities").and_then(|doc| doc.get(kind)) {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(values)) => values.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// The channel half of each CHANNEL+TARGET pair.
fn toolchains<'a>(pairs: impl Iterator<Item = &'a str>) -> impl Iterator<Item = &'a str> {
    pairs.filter_map(|pair| pair.split_once('+').map(|(channel, _)| channel))
}

/// The first requirement the node's own reading says it has not: no wait on it brings that. A fact not read yet is none, nor
/// one whose last read was missed: the record still shows the older reading.
pub(crate) fn lacked<'a>(node: &NodeRecord, requires: &'a [String]) -> Option<&'a String> {
    let read_as = |r: &str| kind(if r == USERNS_SANDBOXED_ASK { USERNS_HELPER_FACT } else { r }).to_owned();
    requires.iter().find(|r| evidence(node, r) == Evidence::Unsupported && unread_ms(node, &read_as(r), 0).is_none())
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

    /// One listing and one batch now serve every check of a tree, a second submit of it starts none, another tree gets
    /// its own files, and a read that failed is asked again. danger: refusal: without it a job is placed by another
    /// commit's toolchain pin, or refused for good after one failed read.
    #[test]
    fn a_trees_standing_files_are_read_once_and_never_for_another_tree() {
        let dir = std::env::temp_dir().join(format!("fab-standing-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        let tree_with = |channel: &str| {
            std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
            std::fs::write(dir.join("rust-toolchain.toml"), format!("[toolchain]\nchannel = \"{channel}\"\n")).unwrap();
            git(&["add", "."]);
            git(&["write-tree"])
        };
        let (bare, wait) = (dir.join(".git"), Duration::from_secs(60));
        let read = |tree: &str| STANDING_FILES.map(|path| source_blob_with_mode(&bare, tree, path, wait, true).unwrap());
        let starts = || GIT_STARTS.with(|n| n.replace(0));
        starts();
        let first = tree_with("1.90.0");
        let want = |channel: &str| [Some("[workspace]\n".to_owned()), None, None, Some(format!("[toolchain]\nchannel = \"{channel}\"\n"))];
        assert_eq!(read(&first), want("1.90.0"));
        assert_eq!(starts(), 2, "one listing, one batch");
        assert_eq!(read(&first), want("1.90.0"));
        assert_eq!(starts(), 0, "a tree's files never change");
        // A tree the store does not hold yet reads as nothing, and is asked again once it is there.
        std::fs::write(dir.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.91.0\"\n").unwrap();
        git(&["add", "."]);
        let blob = git(&["hash-object", "rust-toolchain.toml"]);
        let second = git(&["write-tree"]);
        let object = bare.join("objects").join(&blob[..2]).join(&blob[2..]);
        std::fs::rename(&object, dir.join("aside")).unwrap();
        assert!(source_blob_with_mode(&bare, &second, "rust-toolchain.toml", wait, true).is_err());
        std::fs::rename(dir.join("aside"), &object).unwrap();
        assert_eq!(read(&second), want("1.91.0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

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
    fn cargo_msrv_reads_the_workspace_then_the_package_as_fab_suite_does() {
        for (text, want) in [
            ("[workspace.package]\nrust-version = \"1.94.0\"\n[package]\nrust-version = \"1.80\"\n", Some("1.94.0")),
            ("[workspace.package]\nrust-version = \"1.94-beta\"\n[package]\nrust-version = \"1.80\"\n", Some("1.80")),
            ("[package]\nrust-version.workspace = true\n", None),
            ("[package]\nrust-version = \"1\"\n", None),
            ("not toml [", None),
        ] {
            assert_eq!(cargo_msrv(text).as_deref(), want, "{text}");
        }
    }

    #[test]
    fn a_toolchain_is_held_only_by_a_measured_toolchain_list() {
        let node = |caps: Value| {
            let mut n: NodeRecord = serde_json::from_value(serde_json::json!({
                "host": "box", "total_cores": 8, "status": "online", "labels": {}, "last_seen_ms": 0,
                "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
            })).unwrap();
            n.extra.insert("capabilities".into(), caps);
            n
        };
        let measured = node(serde_json::json!({"rust_toolchain_target": ["1.98.1+x86_64-unknown-linux-gnu", "1.98.1-x86_64-unknown-linux-gnu+x86_64-unknown-linux-gnu"]}));
        assert_eq!(evidence(&measured, "rust_toolchain=1.98.1"), Evidence::Supported);
        assert_eq!(evidence(&measured, "rust_toolchain=1.94.0"), Evidence::Unsupported);
        assert_eq!(held(&measured, RUST_TOOLCHAIN), vec!["1.98.1", "1.98.1-x86_64-unknown-linux-gnu"]);
        assert_eq!(evidence(&node(serde_json::json!({"rust_toolchain_target": []})), "rust_toolchain=1.94.0"), Evidence::Unsupported);
        for unread in [serde_json::json!({}), serde_json::json!({"rust_toolchain_target": null}), serde_json::json!({"rust_target": ["x86_64-unknown-linux-gnu"]})] {
            assert_eq!(evidence(&node(unread.clone()), "rust_toolchain=1.94.0"), Evidence::Unknown, "{unread}");
        }
    }

    #[test]
    fn test_needs_follow_what_a_jobs_commands_may_test() {
        let cfg = compiler_use::CompilerUseCatalog::default();
        let sel = |argv: &[&str], test_kind: bool| test_selections(argv, test_kind, &cfg);
        let ws = |exclude: &[&str]| TestSelection::Workspace { exclude: exclude.iter().map(|s| (*s).to_owned()).collect() };
        let pkgs = |p: &[&str]| TestSelection::Packages(p.iter().map(|s| (*s).to_owned()).collect());
        // job_502491b0f45b148f45ae00f1, the whole-crate run that went red on a node with no user.slice.
        assert_eq!(sel(&["bash", "-c", "cd rust && set -o pipefail; cargo test -p fleetd-fab -p fleetd-front 2>&1 | grep -E \"^test result|FAILED\" | tail -500"], true),
            vec![pkgs(&["fleetd-fab", "fleetd-front"])]);
        // The land gate (job_16b1492208d35bdab07ff7a4): its tests run inside scripts of the tree, read as the whole workspace.
        let gate = "if [ -f scripts/land-gate ]; then LAND_GATE_KNOWN_RED=$2 exec bash scripts/land-gate --base \"$1\"; fi; scripts/test-workspace && cd rust && cargo clippy --workspace --all-targets --offline --locked -- -D warnings && cd .. && bash checks/run --base \"$1\" || exit 17";
        assert_eq!(sel(&["bash", "-c", gate, "land-gate", "0"], true), vec![ws(&[])]);
        assert_eq!(sel(&["bash", "-c", gate, "land-gate", "0"], false), vec![], "only a test job's opaque steps are read as tests");
        assert_eq!(sel(&["bash", "scripts/gate.sh"], true), vec![ws(&[])]);
        assert_eq!(sel(&["bash", "-c", "cat <<EOF\nx\nEOF"], true), vec![ws(&[])], "a script that does not read as words is opaque");
        // job_25e2aebce00ab1aeb199046d's plain read of the cgroup files, and a build, test nothing.
        assert_eq!(sel(&["bash", "-c", "set -eu; for d in /sys/fs/cgroup /sys/fs/cgroup/user.slice; do printf '%s\\n' \"$d\"; done; grep -w cpu /sys/fs/cgroup/user.slice/cgroup.subtree_control"], true), vec![]);
        assert_eq!(sel(&["cargo", "build", "-p", "fleetd-fab"], true), vec![]);
        assert_eq!(sel(&["/usr/bin/env", "true"], true), vec![]);
        // cargo's own spellings: options before the subcommand, +toolchain, a wrapper, attached and versioned specs.
        assert_eq!(sel(&["timeout", "600", "cargo", "+1.94.0", "--locked", "--config", "x=1", "test", "-pfleetd-gates", "--package=fleetd-store@0.1.2"], true),
            vec![pkgs(&["fleetd-gates", "fleetd-store"])]);
        assert_eq!(sel(&["cargo", "nextest", "run", "--workspace", "--exclude", "fleetd-fab", "--exclude=fleetd-front"], true), vec![ws(&["fleetd-fab", "fleetd-front"])]);
        assert_eq!(sel(&["cargo", "t"], false), vec![ws(&[])], "no -p: its working directory is not read, so any package");
        assert_eq!(sel(&["cargo", "test", "-p", "fleetd-*"], false), vec![ws(&[])]);
        assert_eq!(sel(&["cargo", "test", "-p", "fleetd-hooks", "--", "-p", "fleetd-fab"], false), vec![pkgs(&["fleetd-hooks"])], "past -- is libtest's");
        assert!(ws(&["fleetd-fab"]).selects("fleetd-hooks") && !ws(&["fleetd-fab"]).selects("fleetd-fab"));

        let manifest = "[workspace]\nmembers = []\n[workspace.metadata.fab.test_needs]\nfleetd-fab = [\"host_fact=user_slice_cpu\", \"bad need!\", 3]\nempty = []\nwrong = \"x=y\"\n";
        assert_eq!(manifest_test_needs(manifest), BTreeMap::from([("fleetd-fab".to_owned(), vec!["host_fact=user_slice_cpu".to_owned()])]));
        assert!(manifest_test_needs("[workspace]\nmembers = []\n").is_empty());
        assert!(manifest_test_needs("not toml [").is_empty());
    }

}
