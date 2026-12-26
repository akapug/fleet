//! Runs the repository's tracked scrubber (`scripts/scrub-public` + `export/words.json`) over
//! a materialized projection of the kept tree before the final privacy scrub, dangling checks,
//! and parentless commit creation. Never modifies the source checkout and fails closed on any
//! non-zero exit, invalid JSON report, or dated-comment rate above `max_dated_per_1k`.

use super::scrub::{self, ScrubClass, ScrubFinding, TreeEntry};
use super::{hash_blobs_batch, stream_git_objects, ExportOptions, ResourceLimits, TempDirGuard, MANIFEST_PATH};
use crate::ReleaseError;
use fleetd_infra::child;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_MAX_DATED_PER_1K: f64 = 3.0;
const SCRUB_PYTHON: &str = "python3";
const SAFE_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const SCRUB_TIMEOUT: Duration = Duration::from_secs(180);
const SCRUB_OUTPUT_MAX: usize = 8 * 1024 * 1024;
const SAID_MAX: usize = 300;
const SEAT_RECORDS: &str = "fleetd-front/seats";

fn default_max_dated_per_1k() -> f64 {
    DEFAULT_MAX_DATED_PER_1K
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicCopyScrub {
    pub script: String,
    pub words: String,
    #[serde(default = "default_max_dated_per_1k")]
    pub max_dated_per_1k: f64,
}

impl PublicCopyScrub {
    pub(crate) fn valid(&self) -> bool {
        let ok_rel = |p: &str| {
            !p.trim().is_empty()
                && !p.starts_with('/')
                && !p.contains('\0')
                && p.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        };
        ok_rel(&self.script)
            && ok_rel(&self.words)
            && self.max_dated_per_1k.is_finite()
            && self.max_dated_per_1k > 0.0
    }
}

#[derive(Debug, Deserialize)]
struct ScrubPassReport {
    ok: bool,
    #[serde(default)]
    edited: usize,
    #[serde(default)]
    renamed: usize,
    /// How many seats of this installation's roster the copy named and now names by a neutral name; 0 with no roster to read.
    #[serde(default)]
    seats: usize,
    /// FILE:LINE of every place that still holds a word of the form account-whose-model, which no seat of this
    /// installation's roster renamed. Empty on a clean copy.
    #[serde(default)]
    seat_forms: Vec<String>,
    /// What clears them, in the script's words. None from a script that does not say.
    #[serde(default)]
    seat_forms_remedy: Option<String>,
    #[serde(default)]
    renames: BTreeMap<String, String>,
    #[serde(default)]
    removed_legacy_tests: Vec<String>,
    #[serde(default)]
    comment_lines: usize,
    #[serde(default)]
    dated_lines: usize,
    #[serde(default)]
    dated_per_1k: f64,
    #[serde(default)]
    error: Option<String>,
}

fn seat_records(opts: &ExportOptions) -> Option<PathBuf> {
    opts.names_file.parent().map(|g| g.join(SEAT_RECORDS)).filter(|d| d.is_dir())
}

/// A digest of every record the scrubber takes a name from (names_of in scripts/scrub-public): the seats, the accounts
/// and the keys beside them. A kept answer of a check holds only while these stand as they were. Ok(None) with no roster;
/// an error when one does not read, and then no answer is kept.
pub(crate) fn roster_digest(opts: &ExportOptions) -> std::io::Result<Option<String>> {
    let Some(seats) = seat_records(opts) else { return Ok(None) };
    let Some(here) = seats.parent().and_then(Path::parent) else { return Ok(None) };
    let keys = here.join("keys");
    let mut held = Vec::new();
    for dir in [Some(seats.as_path()), keys.is_dir().then_some(keys.as_path())].into_iter().flatten() {
        let mut names = fs::read_dir(dir)?.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect::<std::io::Result<Vec<_>>>()?;
        names.sort();
        held.push(names);
    }
    let accounts = here.join("accounts.json");
    if accounts.exists() {
        // The names alone: the rest of the file moves with every account's use.
        let doc: serde_json::Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&accounts)?)?;
        held.push(doc["accounts"].as_object().map(|a| a.keys().cloned().collect()).unwrap_or_default());
    }
    Ok(Some(fleetd_infra::crypto::sha256_hex(serde_json::to_string(&(keys.is_dir(), held))?.as_bytes())))
}

/// Validate that the configured scrubber script and vocabulary exist in the source commit as
/// regular blobs and are excluded from the exported tree (source-side policy must never ship).
pub(crate) fn validate_config(
    spec: &PublicCopyScrub,
    by_path: &BTreeMap<String, TreeEntry>,
    decided: &BTreeMap<String, (bool, String)>,
    kept: &BTreeMap<String, TreeEntry>,
    names: &[String],
    needles: &[scrub::NeedleForm],
) -> Vec<ScrubFinding> {
    let mut refusals = Vec::new();
    for (label, path) in [("script", spec.script.as_str()), ("words", spec.words.as_str())] {
        let shown = scrub::mask_sensitive(path, names, needles);
        match by_path.get(path) {
            None => refusals.push(ScrubFinding::new(
                ScrubClass::PublicCopyInvalid,
                shown,
                format!("public_copy_scrub.{label} does not exist in source commit"),
            )),
            Some(entry) if entry.kind != "blob" || !matches!(entry.mode.as_str(), "100644" | "100755") => {
                refusals.push(ScrubFinding::new(
                    ScrubClass::PublicCopyInvalid,
                    shown,
                    format!("public_copy_scrub.{label} must be a regular file"),
                ));
            }
            Some(_) => {
                if decided.get(path).map(|(is_kept, _)| *is_kept) != Some(false)
                    || kept.contains_key(path)
                {
                    refusals.push(ScrubFinding::new(
                        ScrubClass::PublicCopyInvalid,
                        shown,
                        format!("public_copy_scrub.{label} is source-side policy and must be excluded from the export"),
                    ));
                }
            }
        }
    }
    refusals
}

fn collect_regular_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read scrubbed dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        if meta.is_dir() {
            collect_regular_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("relative path for {}: {e}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            // fail-open-allow: reads regular file inside private 0o700 temp dir verified by symlink_metadata().is_file()
            let body = fs::read(&path).map_err(|e| format!("read scrubbed file {rel}: {e}"))?;
            out.insert(rel, body);
        }
    }
    Ok(())
}

/// Run the v3 public-copy scrubber over the projected `kept` tree in an isolated temp directory,
/// updating `kept`, `blobs`, and `synthetic_oids` with changed/renamed/removed files.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_public_copy_scrub(
    spec: &PublicCopyScrub,
    opts: &ExportOptions,
    by_path: &BTreeMap<String, TreeEntry>,
    kept: &mut BTreeMap<String, TreeEntry>,
    blobs: &mut BTreeMap<String, Vec<u8>>,
    synthetic_oids: &mut BTreeSet<String>,
    limits: &ResourceLimits,
    names: &[String],
    needles: &[scrub::NeedleForm],
    refusals: &mut Vec<ScrubFinding>,
    warnings: &mut Vec<String>,
) -> Result<(), ReleaseError> {
    let (Some(script_entry), Some(words_entry)) = (by_path.get(&spec.script), by_path.get(&spec.words)) else {
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            MANIFEST_PATH,
            "public_copy_scrub script or words missing from source commit",
        ));
        return Ok(());
    };

    // Fetch all missing kept regular blobs plus the scrubber script & words in ONE git stream.
    let mut missing_oids = BTreeSet::new();
    for oid in [&script_entry.oid, &words_entry.oid] {
        if !blobs.contains_key(oid) {
            missing_oids.insert(oid.clone());
        }
    }
    for entry in kept.values() {
        if entry.kind == "blob" && entry.mode != "120000" && !blobs.contains_key(&entry.oid) {
            missing_oids.insert(entry.oid.clone());
        }
    }
    if !missing_oids.is_empty() {
        stream_git_objects(&opts.repo, &missing_oids, limits, |oid, kind, body| {
            if kind == "blob" {
                blobs.insert(oid.to_owned(), body);
            }
        })?;
    }

    let (Some(script_bytes), Some(words_bytes)) = (blobs.get(&script_entry.oid), blobs.get(&words_entry.oid)) else {
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            MANIFEST_PATH,
            "public_copy_scrub script or words blob could not be read",
        ));
        return Ok(());
    };

    let tool_dir = TempDirGuard::new("export-v3-tool")?;
    let tree_dir = TempDirGuard::new("export-v3-tree")?;
    let script_file = tool_dir.path().join("scrub-public.py");
    let words_file = tool_dir.path().join("words.json");
    fs::write(&script_file, script_bytes)
        .map_err(|e| ReleaseError::Blocked(format!("write scrubber script: {e}")))?;
    fs::write(&words_file, words_bytes)
        .map_err(|e| ReleaseError::Blocked(format!("write scrubber words: {e}")))?;

    for (rel, entry) in kept.iter() {
        if entry.kind != "blob" || entry.mode == "120000" {
            continue;
        }
        let Some(body) = blobs.get(&entry.oid) else {
            refusals.push(ScrubFinding::new(
                ScrubClass::PublicCopyInvalid,
                rel.clone(),
                format!("blob {} missing before public_copy_scrub", entry.oid),
            ));
            return Ok(());
        };
        let dst = tree_dir.path().join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ReleaseError::Blocked(format!("create parent for {rel}: {e}")))?;
        }
        fs::write(&dst, body)
            .map_err(|e| ReleaseError::Blocked(format!("materialize {rel}: {e}")))?;
    }

    let max_rate_arg = format!("{}", spec.max_dated_per_1k);
    let script_s = script_file.to_string_lossy().into_owned();
    let tree_s = tree_dir.path().to_string_lossy().into_owned();
    let words_s = words_file.to_string_lossy().into_owned();
    let names_s = opts.names_file.is_file().then(|| opts.names_file.to_string_lossy().into_owned());
    let mut args: Vec<&str> = vec![
        "-I",
        &script_s,
        "--repo",
        &tree_s,
        "--words",
        &words_s,
        "--max-dated-per-1k",
        &max_rate_arg,
        "--json",
    ];
    if let Some(ref nf) = names_s {
        args.push("--names-file");
        args.push(nf.as_str());
    }
    // The roster lies beside the names file, in the installation's own folder: every seat in it gets a neutral name. With
    // none there nothing is renamed, the receipt says 0, and scripts/public-release still refuses a copy that names one.
    let seats_s = seat_records(opts).map(|d| d.to_string_lossy().into_owned());
    if let Some(ref dir) = seats_s {
        args.push("--seats");
        args.push(dir.as_str());
    }

    let mut cmd = std::process::Command::new(SCRUB_PYTHON);
    cmd.args(&args);
    cmd.current_dir("/").env_clear();
    match std::env::var_os("PATH") {
        Some(path) => { cmd.env("PATH", path); }
        None => { cmd.env("PATH", SAFE_PATH); }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C.UTF-8");

    let timeout = limits.timeout_s.map_or(SCRUB_TIMEOUT, Duration::from_secs);
    let ran = child::capped(&mut cmd, None, timeout, SCRUB_OUTPUT_MAX)
        .map_err(|e| ReleaseError::Blocked(format!("public_copy_scrub did not start ({SCRUB_PYTHON} -I): {e}")))?;
    if !ran.finished() {
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            spec.script.clone(),
            format!("public_copy_scrub timed out after {}s", timeout.as_secs()),
        ));
        return Ok(());
    }
    if ran.out.len() > SCRUB_OUTPUT_MAX {
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            spec.script.clone(),
            format!("public_copy_scrub stdout exceeded {SCRUB_OUTPUT_MAX} bytes"),
        ));
        return Ok(());
    }
    let report = serde_json::from_slice::<ScrubPassReport>(&ran.out);
    if let Some(report) = report.as_ref().ok().filter(|r| !r.seat_forms.is_empty()) {
        let shown = report.seat_forms.iter().map(|f| scrub::mask_sensitive(f, names, needles)).collect::<Vec<_>>().join("; ");
        let remedy = report.seat_forms_remedy.as_ref().map(|said| format!("{said}: ")).unwrap_or_default();
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            spec.script.clone(),
            format!(
                "{} place(s) hold a word of the form account-whose-model, which no seat of this installation renamed: {remedy}{}",
                report.seat_forms.len(),
                shown.chars().take(SAID_MAX).collect::<String>()
            ),
        ));
        return Ok(());
    }
    if !ran.ok() {
        let err = ran.err_text();
        let out_txt = ran.out_text();
        let tail = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .or_else(|| out_txt.lines().rev().find(|l| !l.trim().is_empty()))
            .unwrap_or("no error output");
        let snippet: String = scrub::mask_sensitive(tail, names, needles).chars().take(SAID_MAX).collect();
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            spec.script.clone(),
            format!("public_copy_scrub exited {:?}: {snippet}", ran.code()),
        ));
        return Ok(());
    }

    let report = match report {
        Ok(r) => r,
        Err(e) => {
            refusals.push(ScrubFinding::new(
                ScrubClass::PublicCopyInvalid,
                spec.script.clone(),
                format!("public_copy_scrub returned invalid JSON: {e}"),
            ));
            return Ok(());
        }
    };
    if !report.ok || report.dated_per_1k > spec.max_dated_per_1k {
        let why = report.error.unwrap_or_else(|| {
            format!(
                "dated comment rate {:.2}/1k exceeds cap {:.2}/1k ({}/{})",
                report.dated_per_1k, spec.max_dated_per_1k, report.dated_lines, report.comment_lines
            )
        });
        refusals.push(ScrubFinding::new(
            ScrubClass::PublicCopyInvalid,
            spec.script.clone(),
            why,
        ));
        return Ok(());
    }

    let mut after_files = BTreeMap::new();
    if let Err(err) = collect_regular_files(tree_dir.path(), tree_dir.path(), &mut after_files) {
        refusals.push(ScrubFinding::new(ScrubClass::PublicCopyInvalid, spec.script.clone(), err));
        return Ok(());
    }

    let mut new_kept: BTreeMap<String, TreeEntry> = BTreeMap::new();
    for (rel, entry) in kept.iter() {
        if entry.mode == "120000" {
            new_kept.insert(rel.clone(), entry.clone());
        }
    }

    let mut changed_synth: Vec<(String, String, Vec<u8>)> = Vec::new();
    for (rel, new_bytes) in after_files {
        let orig_entry = kept
            .get(&rel)
            .or_else(|| report.renames.get(&rel).and_then(|old| kept.get(old)));
        let mode = orig_entry
            .map(|e| e.mode.clone())
            .unwrap_or_else(|| "100644".to_owned());
        if let Some(orig) = orig_entry {
            if blobs.get(&orig.oid).is_some_and(|old_b| old_b == &new_bytes) {
                new_kept.insert(rel, orig.clone());
                continue;
            }
        }
        changed_synth.push((rel, mode, new_bytes));
    }

    if !changed_synth.is_empty() {
        let slices: Vec<&[u8]> = changed_synth.iter().map(|(_, _, b)| b.as_slice()).collect();
        let oids = hash_blobs_batch(&opts.repo, &slices, false, limits)?;
        for ((rel, mode, body), oid) in changed_synth.into_iter().zip(oids) {
            synthetic_oids.insert(oid.clone());
            blobs.insert(oid.clone(), body);
            new_kept.insert(rel, TreeEntry { mode, kind: "blob".to_owned(), oid });
        }
    }

    *kept = new_kept;
    warnings.push(format!(
        "public_copy_scrub: edited {}, renamed {}, seats {}, removed {}, dated {}/{} ({:.2}/1k <= {:.2}/1k)",
        report.edited,
        report.renamed,
        report.seats,
        report.removed_legacy_tests.len(),
        report.dated_lines,
        report.comment_lines,
        report.dated_per_1k,
        spec.max_dated_per_1k
    ));
    Ok(())
}
