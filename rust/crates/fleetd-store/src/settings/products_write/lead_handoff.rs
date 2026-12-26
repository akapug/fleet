//! Atomic multi-key lead hand-off across `fleet` and `fab` settings (`fleet seat lead-handoff`).
//!
//! Reads the target key list from the catalogued setting [`KEYS_SETTING`] (`seats.lead_handoff_keys`),
//! enforces a hard allow/deny guard so owner identity, credential, and capability keys are never touched
//! even if configured in that setting, enforces every key's `authority.write` capability, validates every
//! key and parses every involved product file under canonical locks (`fleet`, then `fab`) before writing
//! anything, rolls back any earlier product file from its exact pre-image bytes if a later write fails,
//! and stamps every moved key with one shared `--until` deadline via the canonical `_settings_until`
//! schema so reads and the resident `settings-lapse` pass revert them together.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};

use super::{
    catalog, products, read_override_pairs, strip_legacy_aliases, timed, val, wordgrammar,
    write_override_pairs, Product, Value, WriteErr,
};
use crate::settings::SettingsDuty;

/// The catalogued fleet setting listing every `<product>:<key>` moved and reverted together by
/// `fleet seat lead-handoff`.
pub const KEYS_SETTING: &str = "seats.lead_handoff_keys";

/// `_settings_until[key]["source"]` marker stamped on doses written by `fleet seat lead-handoff`,
/// so `lead-handoff --end` only reverts hand-off doses and never clobbers another writer's
/// independent `fleet settings set --until` dose.
pub const HANDOFF_SOURCE: &str = "lead-handoff";

/// Shared caller and mode options for `SettingsDuty::lead_handoff` and `SettingsDuty::lead_handoff_end`.
pub struct LeadHandoffOpts<'a> {
    pub caps: &'a BTreeSet<String>,
    pub actor: &'a str,
    pub because: &'a str,
    pub dry_run: bool,
}

/// One key moved or reverted by `fleet seat lead-handoff`.
#[derive(Clone, Debug, PartialEq)]
pub struct LeadHandoffEntry {
    pub product: &'static str,
    pub key: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub prior_present: bool,
}

/// Summary returned by `SettingsDuty::lead_handoff` and `SettingsDuty::lead_handoff_end`.
#[derive(Clone, Debug, PartialEq)]
pub struct LeadHandoffReport {
    pub action: &'static str,
    pub seat: Option<String>,
    pub until: Option<String>,
    pub dry_run: bool,
    pub entries: Vec<LeadHandoffEntry>,
}

struct LedgerPending {
    op: &'static str,
    key: String,
    change: [Value; 2],
    until: Option<Option<String>>,
    extra: Vec<(&'static str, Value)>,
}

struct ProductCommit<'a> {
    product: &'a Product,
    target_path: PathBuf,
    version_path: PathBuf,
    ledger_path: PathBuf,
    pre_override: Option<Vec<u8>>,
    pre_version: Option<Vec<u8>>,
    pre_ledger_len: Option<u64>,
    new_pairs: Vec<(String, Value)>,
    ledger_rows: Vec<LedgerPending>,
    changed: bool,
}

/// Explicit safety guard: refuse any owner identity, capability, credential, secret, self-referential,
/// or non-text setting key even if someone placed it into `seats.lead_handoff_keys`.
fn forbidden_key_reason(product_name: &str, key: &str, entry: Option<&Value>) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    const DENIED_PREFIXES: &[&str] = &[
        "identity.",
        "fleetd.identity",
        "tool_secrets.",
        "secrets.",
        "console.owner",
        "accounts.",
        "mcp.",
        "shared_checkout.",
        "superfan.",
    ];
    for prefix in DENIED_PREFIXES {
        if lower.starts_with(prefix) {
            return Some(format!(
                "{product_name}:{key} is a forbidden identity/owner/secret key and cannot be moved by lead-handoff"
            ));
        }
    }
    if lower.contains(".owner") || lower.contains("_owner") || lower.ends_with("owner") {
        return Some(format!(
            "{product_name}:{key} is an owner key and cannot be moved by lead-handoff"
        ));
    }
    const DENIED_EXACT: &[&str] = &[
        "seats.promote_by",
        "seats.denied_capabilities",
        "seats.role_grants",
        "seats.move_integrator_grants",
        "seats.move_seat_grants",
        "seats.breakglass_fold_seats",
        KEYS_SETTING,
    ];
    if DENIED_EXACT.contains(&lower.as_str()) {
        return Some(format!(
            "{product_name}:{key} is a capability or policy key and cannot be moved by lead-handoff"
        ));
    }
    let Some(entry) = entry else {
        return Some(format!("{product_name}:{key} is not a known catalog setting"));
    };
    if entry.get("type").and_then(Value::as_str) != Some("text") {
        return Some(format!(
            "{product_name}:{key} is not a single-seat text setting and cannot be moved by lead-handoff"
        ));
    }
    None
}

fn valid_target_seat(seat: &str) -> Result<&str, String> {
    let trimmed = seat.trim();
    if trimmed.is_empty() {
        return Err("target seat must be non-empty".to_owned());
    }
    if trimmed.starts_with('-')
        || trimmed.contains('/')
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(format!("invalid seat name {trimmed:?}"));
    }
    Ok(trimmed)
}

fn parse_handoff_spec(raw: &str) -> Result<(&'static str, String), String> {
    let spec = raw.trim();
    if spec.is_empty() {
        return Err("seats.lead_handoff_keys contains an empty entry".to_owned());
    }
    if let Some((prod, key)) = spec.split_once(':') {
        let product = match prod.trim() {
            "fleet" => "fleet",
            "fab" => "fab",
            other => {
                return Err(format!(
                    "seats.lead_handoff_keys entry {spec:?} names unknown product {other:?} (want fleet or fab)"
                ))
            }
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("seats.lead_handoff_keys entry {spec:?} names no key"));
        }
        Ok((product, key.to_owned()))
    } else {
        Ok(("fleet", spec.to_owned()))
    }
}

fn write_err_msg(e: WriteErr) -> String {
    match e {
        WriteErr::Refused(why) | WriteErr::AdmitDenied(why) | WriteErr::UnknownKey(why) => why,
        WriteErr::VersionConflict => "version conflict".to_owned(),
    }
}

fn snapshot_regular_len(path: &Path, label: &str) -> Result<Option<u64>, String> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_file() => Ok(Some(md.len())),
        Ok(_) => Err(format!("{label} {} is a symlink or not a regular file", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot stat {label} {}: {e}", path.display())),
    }
}

fn snapshot_file(path: &Path, label: &str) -> Result<Option<Vec<u8>>, String> {
    match read_regular(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {label} {}: {e}", path.display())),
    }
}

fn restore_file(path: &Path, pre: Option<&[u8]>) -> Result<(), String> {
    let res = match pre {
        Some(bytes) => replace_atomic(path, bytes, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("restore {}: {e}", path.display())),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        },
    };
    super::products::invalidate_memo(path);
    res
}

fn restore_ledger(path: &Path, pre_len: Option<u64>) -> Result<(), String> {
    match pre_len {
        Some(len) => {
            if let Ok(md) = fs::symlink_metadata(path) {
                if md.file_type().is_file() && md.len() == len {
                    return Ok(());
                }
            }
            let mut opts = fs::OpenOptions::new();
            opts.write(true);
            let file = open_no_follow(path, &mut opts, false)
                .map_err(|e| format!("open {} for ledger rollback: {e}", path.display()))?;
            file.set_len(len)
                .map_err(|e| format!("truncate {} to {len}: {e}", path.display()))?;
            file.sync_data()
                .map_err(|e| format!("sync {}: {e}", path.display()))
        }
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        },
    }
}

fn rollback_all(
    plans: &[ProductCommit<'_>],
    written_overrides: &[usize],
    bumped_versions: &[usize],
    touched_ledgers: &[usize],
) -> Vec<String> {
    let mut errs = Vec::new();
    for &idx in touched_ledgers.iter().rev() {
        if let Err(e) = restore_ledger(&plans[idx].ledger_path, plans[idx].pre_ledger_len) {
            errs.push(e);
        }
    }
    for &idx in bumped_versions.iter().rev() {
        if let Err(e) = restore_file(&plans[idx].version_path, plans[idx].pre_version.as_deref()) {
            errs.push(e);
        }
    }
    for &idx in written_overrides.iter().rev() {
        if let Err(e) = restore_file(&plans[idx].target_path, plans[idx].pre_override.as_deref()) {
            errs.push(e);
        }
    }
    errs
}

fn fail_with_rollback(
    why: String,
    plans: &[ProductCommit<'_>],
    written_overrides: &[usize],
    bumped_versions: &[usize],
    touched_ledgers: &[usize],
) -> String {
    let rb = rollback_all(plans, written_overrides, bumped_versions, touched_ledgers);
    if rb.is_empty() {
        why
    } else {
        format!("{why}; rollback incomplete: {}", rb.join("; "))
    }
}

/// Commit staged product writes atomically under held locks: write all override files first (rolling back
/// earlier files to their exact pre-image bytes if a later write fails), then bump versions and append
/// ledger rows only after every product file has landed, truncating/removing any appended ledgers too
/// if a later product's ledger append fails.
fn commit_products(plans: Vec<ProductCommit<'_>>, actor: &str, reason: &str) -> Result<(), String> {
    let mut written_overrides: Vec<usize> = Vec::with_capacity(plans.len());
    for (idx, plan) in plans.iter().enumerate() {
        if !plan.changed {
            continue;
        }
        if let Err(e) = write_override_pairs(&plan.target_path, plan.new_pairs.clone()) {
            return Err(fail_with_rollback(write_err_msg(e), &plans, &written_overrides, &[], &[]));
        }
        written_overrides.push(idx);
    }

    let mut bumped_versions: Vec<usize> = Vec::with_capacity(written_overrides.len());
    for &idx in &written_overrides {
        if let Err(e) = plans[idx].product.bump_version() {
            return Err(fail_with_rollback(e, &plans, &written_overrides, &bumped_versions, &[]));
        }
        bumped_versions.push(idx);
    }

    let mut touched_ledgers: Vec<usize> = Vec::with_capacity(written_overrides.len());
    for &idx in &written_overrides {
        let plan = &plans[idx];
        if plan.ledger_rows.is_empty() {
            continue;
        }
        touched_ledgers.push(idx);
        for row in &plan.ledger_rows {
            let until_arg = row.until.as_ref().map(|u| u.as_deref());
            if let Err(e) = plan.product.ledger_row_marked(
                row.op,
                &row.key,
                row.change.clone(),
                (actor, reason, None),
                until_arg,
                row.extra.clone(),
            ) {
                return Err(fail_with_rollback(
                    write_err_msg(e),
                    &plans,
                    &written_overrides,
                    &bumped_versions,
                    &touched_ledgers,
                ));
            }
        }
    }

    Ok(())
}

fn group_by_product(targets: &[(&'static str, String)]) -> BTreeMap<&'static str, Vec<String>> {
    let mut by_product: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for (prod_name, key) in targets {
        by_product.entry(*prod_name).or_default().push(key.clone());
    }
    by_product
}

impl SettingsDuty {
    /// Admit every target key as `fleet settings set` admits it (`CallerGate::admit_key`): the caller holds `*` or the
    /// key's catalog `authority.write` capability. `seats.manage` admits the verb, never a key whose own authority is
    /// stronger (`seats.integrator_seat` and `fab:release.lag_page_seat` name `identity.add`). All-or-nothing: every
    /// missing capability is named and nothing is written.
    fn admit_handoff_keys(&self, targets: &[(&'static str, String)], caps: &BTreeSet<String>) -> Result<(), String> {
        if caps.contains("*") {
            return Ok(());
        }
        let mut missing = Vec::new();
        for (prod_name, key) in targets {
            let product = self
                .fold()
                .get(prod_name)
                .ok_or_else(|| format!("{prod_name} settings product is not configured"))?;
            let need = product
                .cat
                .authority_of(key)
                .and_then(|a| a.get("write"))
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty());
            if let Some(cap) = need {
                if !caps.contains(cap) {
                    missing.push(format!("{prod_name}:{key} needs {cap}"));
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        Err(format!(
            "the caller lacks the write authority of {} lead key(s) ({}); nothing was written",
            missing.len(),
            missing.join(", ")
        ))
    }

    /// Resolve and validate the target `(product, canonical_key)` list from `seats.lead_handoff_keys`.
    fn resolved_handoff_keys(&self, now: f64) -> Result<Vec<(&'static str, String)>, String> {
        let fleet = self
            .fold()
            .get("fleet")
            .ok_or_else(|| "fleet settings product is not configured".to_owned())?;
        let (raw_list, _) = fleet
            .lookup_at(KEYS_SETTING, None, now)
            .ok_or_else(|| format!("{KEYS_SETTING} is missing from the fleet settings catalog"))?;
        let words = val::as_list(&raw_list)
            .ok_or_else(|| format!("{KEYS_SETTING} must be a list of words"))?;
        if words.is_empty() {
            return Err(format!("{KEYS_SETTING} names no keys to move"));
        }
        let mut out = Vec::with_capacity(words.len());
        let mut seen = BTreeSet::new();
        for item in words {
            let word = item
                .as_str()
                .ok_or_else(|| format!("{KEYS_SETTING} entry {} is not text", val::repr_py(item)))?;
            let (prod_name, raw_key) = parse_handoff_spec(word)?;
            let product = self
                .fold()
                .get(prod_name)
                .ok_or_else(|| format!("{prod_name} settings product is not configured for {word}"))?;
            let canon = product
                .cat
                .resolve_key(&raw_key)
                .map(str::to_owned)
                .unwrap_or_else(|| raw_key.clone());
            let entry = product.cat.entry(&canon);
            if let Some(why) = forbidden_key_reason(prod_name, &canon, entry) {
                return Err(why);
            }
            if seen.insert((prod_name, canon.clone())) {
                out.push((prod_name, canon));
            }
        }
        Ok(out)
    }

    /// Move every lead-naming setting in `seats.lead_handoff_keys` to `seat` until `until_raw`,
    /// recording exact prior values (previously-set vs previously-unset) under one shared deadline.
    pub fn lead_handoff(
        &self,
        seat: &str,
        until_raw: &str,
        opts: &LeadHandoffOpts<'_>,
        check_target: &dyn Fn(&str) -> Result<(), String>,
    ) -> Result<LeadHandoffReport, String> {
        let seat = valid_target_seat(seat)?;
        let now = Product::now_secs();
        let (_, until_iso) = timed::parse_until(until_raw, now)?;
        let initial_targets = self.resolved_handoff_keys(now)?;
        self.admit_handoff_keys(&initial_targets, opts.caps)?;
        check_target(seat)?;
        let new_val = Value::Str(seat.to_owned());

        let reason = if opts.because.trim().is_empty() {
            format!("lead hand-off to {seat} until {until_iso}")
        } else {
            opts.because.trim().to_owned()
        };

        if opts.dry_run {
            let by_product = group_by_product(&initial_targets);
            let mut entries = Vec::with_capacity(initial_targets.len());
            for prod_name in ["fleet", "fab"] {
                let Some(keys) = by_product.get(prod_name) else { continue };
                let product = self
                    .fold()
                    .get(prod_name)
                    .ok_or_else(|| format!("{prod_name} settings product is not configured"))?;
                let pairs = read_override_pairs(&product.own_path).map_err(write_err_msg)?;
                let doc = Value::Object(pairs);
                for key in keys {
                    let entry = product
                        .cat
                        .entry(key)
                        .ok_or_else(|| format!("{prod_name}:{key} is not a canonical catalog key"))?;
                    let (old_val, _) = product
                        .lookup_at(key, None, now)
                        .unwrap_or_else(|| (Value::Null, "default".to_owned()));
                    if let Some(why) = catalog::entry_error(key, entry)
                        .or_else(|| catalog::value_error(key, &new_val, entry, Some(&product.state_root)))
                        .or_else(|| catalog::write_error_against(key, Some(&old_val), &new_val, entry))
                        .or_else(|| wordgrammar::refusal(key, Some(entry), &old_val, &new_val))
                    {
                        return Err(format!("{prod_name}:{key}: {why}"));
                    }
                    let before = doc.get(key).cloned();
                    entries.push(LeadHandoffEntry {
                        product: prod_name,
                        key: key.clone(),
                        prior_present: before.is_some(),
                        before,
                        after: Some(new_val.clone()),
                    });
                }
            }
            return Ok(LeadHandoffReport {
                action: "start",
                seat: Some(seat.to_owned()),
                until: Some(until_iso),
                dry_run: true,
                entries,
            });
        }

        // Canonical lock order: acquire `fleet` first, re-resolve `seats.lead_handoff_keys` under it,
        // then acquire `fab` if involved. Hold all locks simultaneously until commit or rollback finishes.
        let fleet = self
            .fold()
            .get("fleet")
            .ok_or_else(|| "fleet settings product is not configured".to_owned())?;
        let (fleet_path, _fleet_guard) = fleet.lock_override(None, None).map_err(write_err_msg)?;
        let targets = self.resolved_handoff_keys(now)?;
        self.admit_handoff_keys(&targets, opts.caps)?;
        let by_product = group_by_product(&targets);
        let fab_lock = if by_product.contains_key("fab") {
            let fab = self
                .fold()
                .get("fab")
                .ok_or_else(|| "fab settings product is not configured".to_owned())?;
            Some(fab.lock_override(None, None).map_err(write_err_msg)?)
        } else {
            None
        };

        let mut entries = Vec::with_capacity(targets.len());
        let mut plans: Vec<ProductCommit<'_>> = Vec::with_capacity(by_product.len());

        // Read, parse, validate, and snapshot EVERY involved product BEFORE writing anything.
        for prod_name in ["fleet", "fab"] {
            let Some(keys) = by_product.get(prod_name) else { continue };
            let product = self
                .fold()
                .get(prod_name)
                .ok_or_else(|| format!("{prod_name} settings product is not configured"))?;
            let target_path = if prod_name == "fleet" {
                fleet_path.clone()
            } else {
                fab_lock
                    .as_ref()
                    .map(|(p, _)| p.clone())
                    .unwrap_or_else(|| product.own_path.clone())
            };
            let version_path = product.state_root.join(products::VERSION_FILE);
            let ledger_path = product.changes_path();
            let pre_override = snapshot_file(&target_path, "override file")?;
            let pre_version = snapshot_file(&version_path, "settings version file")?;
            let pre_ledger_len = snapshot_regular_len(&ledger_path, "settings ledger")?;

            let mut pairs = read_override_pairs(&target_path).map_err(write_err_msg)?;
            let mut ledger_rows = Vec::with_capacity(keys.len());
            for key in keys {
                let entry = product
                    .cat
                    .entry(key)
                    .ok_or_else(|| format!("{prod_name}:{key} is not a canonical catalog key"))?;
                let (old_effective, _) = product
                    .lookup_at(key, None, now)
                    .unwrap_or_else(|| (Value::Null, "default".to_owned()));
                if let Some(why) = catalog::entry_error(key, entry)
                    .or_else(|| catalog::value_error(key, &new_val, entry, Some(&product.state_root)))
                    .or_else(|| catalog::write_error_against(key, Some(&old_effective), &new_val, entry))
                    .or_else(|| wordgrammar::refusal(key, Some(entry), &old_effective, &new_val))
                {
                    return Err(format!("{prod_name}:{key}: {why}"));
                }
                strip_legacy_aliases(&mut pairs, entry);
                let previous_raw = val::map_remove(&mut pairs, key);
                pairs.push((key.clone(), new_val.clone()));
                timed::record_sourced(
                    &mut pairs,
                    key,
                    &new_val,
                    previous_raw.as_ref(),
                    Some(&until_iso),
                    Some(HANDOFF_SOURCE),
                );
                ledger_rows.push(LedgerPending {
                    op: "set",
                    key: key.clone(),
                    change: [old_effective, new_val.clone()],
                    until: Some(Some(until_iso.clone())),
                    extra: Vec::new(),
                });
                entries.push(LeadHandoffEntry {
                    product: prod_name,
                    key: key.clone(),
                    prior_present: previous_raw.is_some(),
                    before: previous_raw,
                    after: Some(new_val.clone()),
                });
            }
            plans.push(ProductCommit {
                product,
                target_path,
                version_path,
                ledger_path,
                pre_override,
                pre_version,
                pre_ledger_len,
                new_pairs: pairs,
                ledger_rows,
                changed: !keys.is_empty(),
            });
        }

        commit_products(plans, opts.actor, &reason)?;
        drop(fab_lock);
        drop(_fleet_guard);

        Ok(LeadHandoffReport {
            action: "start",
            seat: Some(seat.to_owned()),
            until: Some(until_iso),
            dry_run: false,
            entries,
        })
    }

    /// End an active lead hand-off early, restoring every timed lead key in `seats.lead_handoff_keys`
    /// back to its exact recorded prior value (or removing it if it was previously unset).
    pub fn lead_handoff_end(&self, opts: &LeadHandoffOpts<'_>) -> Result<LeadHandoffReport, String> {
        let now = Product::now_secs();
        let initial_targets = self.resolved_handoff_keys(now)?;
        self.admit_handoff_keys(&initial_targets, opts.caps)?;
        let reason = if opts.because.trim().is_empty() {
            "lead hand-off ended early".to_owned()
        } else {
            opts.because.trim().to_owned()
        };

        if opts.dry_run {
            let by_product = group_by_product(&initial_targets);
            let mut entries = Vec::new();
            for prod_name in ["fleet", "fab"] {
                let Some(keys) = by_product.get(prod_name) else { continue };
                let product = self
                    .fold()
                    .get(prod_name)
                    .ok_or_else(|| format!("{prod_name} settings product is not configured"))?;
                let pairs = read_override_pairs(&product.own_path).map_err(write_err_msg)?;
                let doc = Value::Object(pairs);
                for key in keys {
                    if let Some((current, prior, _ended_until)) = matching_timed_restore(&doc, key) {
                        entries.push(LeadHandoffEntry {
                            product: prod_name,
                            key: key.clone(),
                            prior_present: prior.is_some(),
                            before: Some(current),
                            after: prior,
                        });
                    }
                }
            }
            return Ok(LeadHandoffReport {
                action: "end",
                seat: None,
                until: None,
                dry_run: true,
                entries,
            });
        }

        // Canonical lock order: acquire `fleet` first, re-resolve `seats.lead_handoff_keys` under it,
        // then acquire `fab` if involved. Hold all locks simultaneously until commit or rollback finishes.
        let fleet = self
            .fold()
            .get("fleet")
            .ok_or_else(|| "fleet settings product is not configured".to_owned())?;
        let (fleet_path, _fleet_guard) = fleet.lock_override(None, None).map_err(write_err_msg)?;
        let targets = self.resolved_handoff_keys(now)?;
        self.admit_handoff_keys(&targets, opts.caps)?;
        let by_product = group_by_product(&targets);
        let fab_lock = if by_product.contains_key("fab") {
            let fab = self
                .fold()
                .get("fab")
                .ok_or_else(|| "fab settings product is not configured".to_owned())?;
            Some(fab.lock_override(None, None).map_err(write_err_msg)?)
        } else {
            None
        };

        let mut entries = Vec::new();
        let mut plans: Vec<ProductCommit<'_>> = Vec::with_capacity(by_product.len());

        // Read, parse, and snapshot EVERY involved product BEFORE writing anything.
        for prod_name in ["fleet", "fab"] {
            let Some(keys) = by_product.get(prod_name) else { continue };
            let product = self
                .fold()
                .get(prod_name)
                .ok_or_else(|| format!("{prod_name} settings product is not configured"))?;
            let target_path = if prod_name == "fleet" {
                fleet_path.clone()
            } else {
                fab_lock
                    .as_ref()
                    .map(|(p, _)| p.clone())
                    .unwrap_or_else(|| product.own_path.clone())
            };
            let version_path = product.state_root.join(products::VERSION_FILE);
            let ledger_path = product.changes_path();
            let pre_override = snapshot_file(&target_path, "override file")?;
            let pre_version = snapshot_file(&version_path, "settings version file")?;
            let pre_ledger_len = snapshot_regular_len(&ledger_path, "settings ledger")?;

            let mut pairs = read_override_pairs(&target_path).map_err(write_err_msg)?;
            let doc = Value::Object(pairs.clone());
            let mut ledger_rows = Vec::new();
            let mut changed = false;
            for key in keys {
                let Some((current, prior, ended_until)) = matching_timed_restore(&doc, key) else {
                    continue;
                };
                val::map_remove(&mut pairs, key);
                timed::record(&mut pairs, key, &Value::Null, None, None);
                if let Some(ref restored) = prior {
                    pairs.push((key.clone(), restored.clone()));
                }
                let def = product.cat.default_of(key).cloned().unwrap_or(Value::Null);
                let after = prior.clone().unwrap_or(def);
                ledger_rows.push(LedgerPending {
                    op: "revert",
                    key: key.clone(),
                    change: [current.clone(), after],
                    until: None,
                    extra: vec![("ended_until", ended_until)],
                });
                entries.push(LeadHandoffEntry {
                    product: prod_name,
                    key: key.clone(),
                    prior_present: prior.is_some(),
                    before: Some(current),
                    after: prior,
                });
                changed = true;
            }
            plans.push(ProductCommit {
                product,
                target_path,
                version_path,
                ledger_path,
                pre_override,
                pre_version,
                pre_ledger_len,
                new_pairs: pairs,
                ledger_rows,
                changed,
            });
        }

        commit_products(plans, opts.actor, &reason)?;
        drop(fab_lock);
        drop(_fleet_guard);

        Ok(LeadHandoffReport {
            action: "end",
            seat: None,
            until: None,
            dry_run: false,
            entries,
        })
    }
}

/// If `doc` has a `_settings_until[key]` record written by `fleet seat lead-handoff` matching `doc[key]`
/// (whether live or lapsed-not-yet-flushed), return `(current_raw, restored_prior, recorded_until_value)`.
/// Independent `fleet settings set --until` doses carry no `HANDOFF_SOURCE` marker and are left alone.
fn matching_timed_restore(doc: &Value, key: &str) -> Option<(Value, Option<Value>, Value)> {
    let raw = doc.get(key)?;
    let rec = doc.get(timed::RECORDS)?.get(key)?;
    if rec.get("source").and_then(Value::as_str) != Some(HANDOFF_SOURCE) {
        return None;
    }
    if !rec.get("value").is_some_and(|v| val::py_eq(v, raw)) {
        return None;
    }
    let until = rec.get("until").cloned().unwrap_or(Value::Null);
    let prior = if let Some(pp) = rec.get("prior_present") {
        fleetd_infra::pyjson::truthy(pp).then(|| rec.get("prior").cloned().unwrap_or(Value::Null))
    } else {
        rec.get("was").filter(|w| !matches!(w, Value::Null)).cloned()
    };
    Some((raw.clone(), prior, until))
}
