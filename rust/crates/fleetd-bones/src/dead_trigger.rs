//! The dead-trigger guard: an ENABLED `.path` or `.timer` whose target is masked, missing, broken, or (for a
//! `.service`) has no ExecStart does nothing, and nothing in gen5 checked. Measured 12-13:
//! `fleet-seat-rebind-orca.path` was enabled while its downstream target `fleet-seat-rebind.service` was masked by the
//! 12-09 cutover's `_retire_dead_cwd`, so the Orca-start rebind had done nothing since 12-09 and read as healthy.
//!
//! Live reads take ONE bounded `systemctl --user list-unit-files` plus batched `systemctl --user show` calls (one for
//! non-ignored enabled triggers, one for their unique targets — at most 3 bounded child reads on a normal hub, never a
//! 2N per-unit subprocess loop). Fixtures drive [`guard_batched`] and [`judge`] directly, so no tooth touches the live
//! user manager.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Maximum unit names per `systemctl --user show` invocation so argv stays far below `ARG_MAX`.
const SHOW_CHUNK: usize = 200;

/// One trigger's verdict: OK, or RED with the reason and the target's own state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerVerdict {
    pub trigger: String,
    pub target: String,
    pub state: String,
    pub red: bool,
    pub why: String,
}

/// The setting a skip list lives under: trigger names an operator has decided are dead on purpose.
pub const DEAD_TRIGGER_IGNORE_KEY: &str = "hub.dead_trigger_ignore";

/// The targets a trigger's `show` names: `Triggers=` (space-separated) first, else `Unit=`, skipping empty and `n/a`.
pub fn trigger_targets(show: &str) -> Vec<String> {
    for key in ["Triggers=", "Unit="] {
        let mut out = Vec::new();
        for line in show.lines() {
            if let Some(v) = line.strip_prefix(key) {
                for tok in v.split_whitespace() {
                    if !tok.is_empty() && tok != "n/a" && !out.iter().any(|seen| seen == tok) {
                        out.push(tok.to_owned());
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    Vec::new()
}

/// One property out of a `systemctl show` block (`Key=value`), the last line winning as systemd prints it.
fn prop(show: &str, key: &str) -> Option<String> {
    let want = format!("{key}=");
    show.lines().filter_map(|l| l.strip_prefix(&want)).next_back().map(|v| v.trim().to_owned())
}

/// Whether one `ExecStart=` value names a real executable path (`{ path=/... ; ... }`).
fn has_exec_path(val: &str) -> bool {
    let val = val.trim();
    val.split("path=").nth(1).is_some_and(|rest| {
        let p = rest.split(';').next().unwrap_or("").trim();
        !p.is_empty() && p != "path="
    })
}

/// Judge one trigger/target pair from the target's `systemctl show` block. `ignore` is the skip list.
///
/// RED when the target is empty, unreadable (`None`, state `unknown`, never OK), masked (`UnitFileState=masked`,
/// `UnitFileState=masked-runtime`, or `LoadState=masked`), missing (`LoadState=not-found`), failed to load
/// (`LoadState` neither empty nor `loaded`, e.g. `bad-setting`/`error`), or a `.service` with no `ExecStart` path.
/// Non-`.service` targets (such as `.target` units) legitimately have no `ExecStart`.
pub fn judge(trigger: &str, target: &str, target_show: Option<&str>, ignore: &[String]) -> TriggerVerdict {
    let mut v = TriggerVerdict {
        trigger: trigger.to_owned(),
        target: target.to_owned(),
        state: "unknown".into(),
        red: true,
        why: String::new(),
    };
    if ignore.iter().any(|i| i == trigger) {
        v.red = false;
        v.state = "ignored".into();
        v.why = format!("on {DEAD_TRIGGER_IGNORE_KEY}");
        return v;
    }
    if target.is_empty() {
        v.why = "the trigger names no target (no Triggers=/Unit=)".into();
        return v;
    }
    let Some(tshow) = target_show else {
        v.why = format!("the target {target} did not read: its state is UNKNOWN, not OK");
        return v;
    };
    let file_state = prop(tshow, "UnitFileState").unwrap_or_default();
    let load_state = prop(tshow, "LoadState").unwrap_or_default();
    v.state = if file_state.is_empty() { load_state.clone() } else { file_state.clone() };
    if matches!(file_state.as_str(), "masked" | "masked-runtime") || load_state == "masked" {
        let tag = if matches!(file_state.as_str(), "masked" | "masked-runtime") {
            format!("UnitFileState={file_state}")
        } else {
            format!("LoadState={load_state}")
        };
        v.why = format!("{target} is masked ({tag}): the trigger does nothing");
        return v;
    }
    if load_state == "not-found" {
        v.why = format!("{target} is not found (LoadState=not-found): the trigger does nothing");
        return v;
    }
    if load_state.is_empty() {
        v.state = "unknown".into();
        v.why = format!("{target} has no LoadState: UNKNOWN, not OK");
        return v;
    }
    if load_state != "loaded" {
        v.why = format!("{target} did not load (LoadState={load_state}): the trigger does nothing");
        return v;
    }
    if target.ends_with(".service") {
        let has_exec = tshow.lines().filter_map(|l| l.strip_prefix("ExecStart=")).any(has_exec_path);
        if !has_exec {
            v.why = format!("{target} has no ExecStart: the trigger does nothing");
            return v;
        }
    }
    v.red = false;
    let state_word = if v.state.is_empty() { "loaded" } else { v.state.as_str() };
    v.why = if target.ends_with(".service") {
        format!("{target} is {state_word} and has an ExecStart")
    } else {
        format!("{target} is {state_word}")
    };
    v
}

/// The triggers to judge: every ENABLED (or `enabled-runtime`) `.path` and `.timer` from one `list-unit-files` read,
/// skipping bare template files (`foo@.timer` / `bar@.path`) which `systemctl show` rejects with exit 1 while keeping
/// concrete instances (`foo@inst.timer`).
pub fn enabled_triggers(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let name = w.next()?;
            let state = w.next().unwrap_or("");
            (matches!(state, "enabled" | "enabled-runtime")
                && !name.contains("@.")
                && (name.ends_with(".path") || name.ends_with(".timer")))
            .then(|| name.to_owned())
        })
        .collect()
}

/// Parse a multi-unit `systemctl show` output (blocks separated by blank lines) into a map keyed by `Id=` and every
/// alias token in `Names=`.
pub fn parse_show_blocks(out: &str) -> BTreeMap<String, String> {
    let mut blocks = BTreeMap::new();
    let mut cur = String::new();
    let mut flush = |block: &mut String| {
        if block.trim().is_empty() {
            block.clear();
            return;
        }
        if let Some(id) = prop(block, "Id").filter(|s| !s.is_empty()) {
            blocks.insert(id, block.clone());
        }
        if let Some(names) = prop(block, "Names") {
            for name in names.split_whitespace() {
                if !name.is_empty() {
                    blocks.entry(name.to_owned()).or_insert_with(|| block.clone());
                }
            }
        }
        block.clear();
    };
    for line in out.lines() {
        if line.trim().is_empty() {
            flush(&mut cur);
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    flush(&mut cur);
    blocks
}

/// Read a batch of units' `show` properties in bounded chunks (one `systemctl --user show` per chunk).
pub fn show_units(units: &[String], timeout: Duration) -> Result<BTreeMap<String, String>, String> {
    let mut all = BTreeMap::new();
    for chunk in units.chunks(SHOW_CHUNK) {
        let mut cmd = std::process::Command::new("systemctl");
        cmd.args([
            "--user",
            "show",
            "--property=Id,Names,Triggers,Unit,UnitFileState,LoadState,ExecStart",
            "--",
        ]);
        cmd.args(chunk);
        let out = fleetd_infra::child::bounded(&mut cmd, None, timeout)
            .map_err(|e| format!("systemctl show did not read ({e}): dead triggers are UNKNOWN"))?;
        let status = out
            .status
            .ok_or_else(|| "systemctl show did not answer in time: dead triggers are UNKNOWN".to_owned())?;
        if !status.success() {
            return Err(format!("systemctl refused show ({status}): dead triggers are UNKNOWN"));
        }
        all.extend(parse_show_blocks(&String::from_utf8_lossy(&out.out)));
    }
    Ok(all)
}

/// The whole guard over a `list-unit-files` listing and a batched `show` reader (injected so teeth drive it with
/// fixtures without touching the live user manager). Ignored triggers are cleared up front without calling `show_batch`.
pub fn guard_batched(
    listing: &str,
    mut show_batch: impl FnMut(&[String]) -> Result<BTreeMap<String, String>, String>,
    ignore: &[String],
) -> Result<Vec<TriggerVerdict>, String> {
    let triggers = enabled_triggers(listing);
    let mut active = Vec::new();
    let mut ignored = Vec::new();
    for t in triggers {
        if ignore.iter().any(|i| i == &t) {
            ignored.push(judge(&t, "", None, ignore));
        } else {
            active.push(t);
        }
    }
    if active.is_empty() {
        return Ok(ignored);
    }
    let trig_blocks = show_batch(&active)?;
    let mut pending: Vec<(String, Vec<String>)> = Vec::with_capacity(active.len());
    let mut unique_targets: BTreeSet<String> = BTreeSet::new();
    let mut out = ignored;
    for t in active {
        let Some(show_text) = trig_blocks.get(&t) else {
            out.push(TriggerVerdict {
                trigger: t,
                target: String::new(),
                state: "unknown".into(),
                red: true,
                why: "the trigger's own state did not read: UNKNOWN, not OK".into(),
            });
            continue;
        };
        let targets = trigger_targets(show_text);
        if targets.is_empty() {
            out.push(judge(&t, "", None, ignore));
            continue;
        }
        for tgt in &targets {
            unique_targets.insert(tgt.clone());
        }
        pending.push((t, targets));
    }
    let target_list: Vec<String> = unique_targets.into_iter().collect();
    let target_blocks = if target_list.is_empty() {
        BTreeMap::new()
    } else {
        show_batch(&target_list)?
    };
    for (t, targets) in pending {
        for tgt in targets {
            let tshow = target_blocks.get(&tgt).map(String::as_str);
            out.push(judge(&t, &tgt, tshow, ignore));
        }
    }
    Ok(out)
}

/// Live read over the user manager: one bounded `list-unit-files` plus batched `show_units` calls.
pub fn read_live(ignore: &[String], timeout: Duration) -> Result<Vec<TriggerVerdict>, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "list-unit-files", "--type=path,timer", "--no-legend", "--no-pager"]);
    let out = fleetd_infra::child::bounded(&mut cmd, None, timeout)
        .map_err(|e| format!("the unit listing did not read ({e}): dead triggers are UNKNOWN"))?;
    let status = out
        .status
        .ok_or_else(|| "the unit listing did not answer in time: dead triggers are UNKNOWN".to_owned())?;
    if !status.success() {
        return Err(format!("systemctl refused the unit listing ({status}): dead triggers are UNKNOWN"));
    }
    let listing = String::from_utf8_lossy(&out.out).into_owned();
    guard_batched(&listing, |units| show_units(units, timeout), ignore)
}

/// The RED verdicts as one line each, for the hub layer's note.
pub fn red_lines(verdicts: &[TriggerVerdict]) -> Vec<String> {
    verdicts.iter().filter(|v| v.red).map(|v| format!("{} -> {}: {}", v.trigger, v.target, v.why)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const MASKED: &str = "UnitFileState=masked\nLoadState=masked\nExecStart=\n";
    /// Masked but with a VALID ExecStart: only the masked arm can redden this, so it is the control that proves the
    /// masked arm is the deciding line (MASKED above is reddened by its empty ExecStart even with the masked arm gone).
    const MASKED_VALID_EXEC: &str = "UnitFileState=masked\nLoadState=loaded\nExecStart={ path=/bin/true ; argv[]=/bin/true ; ignore_errors=no ; }";
    const MASKED_RUNTIME: &str = "UnitFileState=masked-runtime\nLoadState=masked\nExecStart=\n";
    const LIVE: &str = "UnitFileState=static\nLoadState=loaded\nExecStart={ path=/bin/true ; argv[]=/bin/true ; ignore_errors=no ; }\n";
    const PATH_TRIGGER: &str = "Triggers=fleet-seat-rebind.service\nUnitFileState=enabled\n";
    const TIMER_TRIGGER: &str = "Unit=fleet-tick.service\nUnitFileState=enabled\n";

    fn fixture_batch<'a>(
        shows: &'a BTreeMap<&'a str, &'a str>,
        calls: &'a Cell<usize>,
    ) -> impl FnMut(&[String]) -> Result<BTreeMap<String, String>, String> + 'a {
        move |units: &[String]| {
            calls.set(calls.get() + 1);
            let mut m = BTreeMap::new();
            for u in units {
                if let Some(s) = shows.get(u.as_str()) {
                    m.insert(u.clone(), (*s).to_owned());
                }
            }
            Ok(m)
        }
    }

    /// The class: an ENABLED .path whose target is MASKED reads RED and names trigger -> target; one whose target is
    /// live reads OK. Both go through `guard_batched` in at most 2 batch calls regardless of trigger count.
    #[test]
    fn an_enabled_trigger_pointing_at_a_masked_target_is_red_and_a_live_one_is_ok() {
        let listing = "fleet-seat-rebind.service masked\nfleet-seat-rebind-orca.path enabled\nfleet-live.path enabled\nfleet-rt.timer enabled-runtime\n";
        let shows: BTreeMap<&str, &str> = [
            ("fleet-seat-rebind-orca.path", PATH_TRIGGER),
            ("fleet-seat-rebind.service", MASKED),
            ("fleet-live.path", "Triggers=fleet-live.service\n"),
            ("fleet-live.service", LIVE),
            ("fleet-rt.timer", TIMER_TRIGGER),
            ("fleet-tick.service", MASKED_RUNTIME),
        ]
        .into_iter()
        .collect();
        let calls = Cell::new(0);
        let out = guard_batched(listing, fixture_batch(&shows, &calls), &[]).unwrap();
        assert_eq!(calls.get(), 2, "batched guard makes exactly 2 show calls (triggers + targets), never 2N");
        assert_eq!(out.len(), 3, "three enabled/enabled-runtime triggers: {out:?}");
        let masked = out.iter().find(|v| v.trigger == "fleet-seat-rebind-orca.path").expect("the masked one");
        assert!(masked.red && masked.target == "fleet-seat-rebind.service" && masked.why.contains("masked"), "{masked:?}");
        let rt = out.iter().find(|v| v.trigger == "fleet-rt.timer").expect("the enabled-runtime trigger");
        assert!(rt.red && rt.target == "fleet-tick.service" && rt.why.contains("masked"), "masked-runtime must read masked RED: {rt:?}");
        let live = out.iter().find(|v| v.trigger == "fleet-live.path").expect("the live one");
        assert!(!live.red, "an enabled path whose target is live is OK: {live:?}");
        let reds = red_lines(&out);
        assert_eq!(reds.len(), 2);
        assert!(reds[0].starts_with("fleet-seat-rebind-orca.path -> fleet-seat-rebind.service:"), "{reds:?}");
    }

    /// THE MASKED ARM IS THE DECIDING LINE: a target that is masked but has a valid ExecStart and is loaded is RED for
    /// being masked alone. Without this fixture the masked arm could be deleted and every other tooth would still pass.
    #[test]
    fn a_masked_target_with_a_valid_execstart_is_red_for_being_masked_alone() {
        // `judge` is the deciding function; driving it directly isolates the masked arm from the batching and from
        // every other trigger in a listing.
        let v = judge("masked-live.path", "masked-live.service", Some(MASKED_VALID_EXEC), &[]);
        assert!(v.red, "masked with a valid ExecStart is RED for being masked: {v:?}");
        assert!(v.why.contains("masked"), "the cause is the mask, not the ExecStart: {}", v.why);
    }

    /// The other dead shapes, plus non-service targets and multi-target triggers: not-found, bad-setting, no ExecStart,
    /// no target, and LoadState=masked each RED; a live .target unit without ExecStart is OK (not a false positive).
    #[test]
    fn dead_shapes_load_errors_non_service_targets_and_multi_targets() {
        let nf = judge("t.path", "x.service", Some("UnitFileState=\nLoadState=not-found\nExecStart=\n"), &[]);
        assert!(nf.red && nf.why.contains("not-found"), "{nf:?}");
        let bad = judge("t.path", "x.service", Some("UnitFileState=enabled\nLoadState=bad-setting\nExecStart=\n"), &[]);
        assert!(bad.red && bad.why.contains("bad-setting"), "{bad:?}");
        let load_masked = judge("t.path", "x.service", Some("UnitFileState=\nLoadState=masked\nExecStart=\n"), &[]);
        assert!(load_masked.red && load_masked.why.contains("masked"), "{load_masked:?}");
        let no_exec = judge("t.path", "x.service", Some("UnitFileState=enabled\nLoadState=loaded\nExecStart={ path= ; argv[]= ; }\n"), &[]);
        assert!(no_exec.red && no_exec.why.contains("no ExecStart"), "{no_exec:?}");
        let none = judge("t.path", "", Some(LIVE), &[]);
        assert!(none.red && none.why.contains("no target"), "{none:?}");
        // Non-.service targets (e.g. .target) legitimately have no ExecStart.
        let target_unit = judge("t.timer", "backup.target", Some("UnitFileState=static\nLoadState=loaded\n"), &[]);
        assert!(!target_unit.red, "a live .target unit has no ExecStart and must not false-positive: {target_unit:?}");
        // Space-separated Triggers= evaluates every named target.
        let targets = trigger_targets("Triggers=a.service b.service\nUnit=a.service\n");
        assert_eq!(targets, vec!["a.service".to_owned(), "b.service".to_owned()]);
    }

    /// The skip list: cleared up front before show_batch (so even an unreadable ignored trigger is not RED and triggers
    /// zero show calls when every enabled trigger is ignored), and clears only its own names. Also proves
    /// `hub.dead_trigger_ignore` is registered in `settings::Settings` and does not panic.
    #[test]
    fn the_skip_list_clears_only_what_it_names_and_is_registered_in_settings() {
        let s = crate::settings::Settings::defaults();
        assert!(s.words(DEAD_TRIGGER_IGNORE_KEY).is_empty(), "hub.dead_trigger_ignore spec must exist in settings.rs");
        let listing = "known.path enabled\n";
        let calls = Cell::new(0);
        let shows = BTreeMap::new(); // even missing from show_batch, ignored stays OK
        let out = guard_batched(listing, fixture_batch(&shows, &calls), &["known.path".to_owned()]).unwrap();
        assert_eq!(calls.get(), 0, "ignored triggers must not call show_batch");
        assert_eq!(out.len(), 1);
        assert!(!out[0].red && out[0].state == "ignored", "{out:?}");
        assert!(judge("known.path", "x.service", Some(MASKED), &[]).red, "without the list the same trigger is RED");
        assert!(judge("other.path", "x.service", Some(MASKED), &["known.path".to_owned()]).red, "the list clears only its own names");
    }

    /// An unreadable target or failing batch show is RED/Err with UNKNOWN, never OK.
    #[test]
    fn an_unreadable_target_or_batch_failure_is_red_or_err_never_ok() {
        let v = judge("t.path", "x.service", None, &[]);
        assert!(v.red && v.why.contains("UNKNOWN"), "{v:?}");
        let err = guard_batched("t.path enabled\n", |_| Err("systemctl timed out: UNKNOWN".into()), &[]).unwrap_err();
        assert!(err.contains("UNKNOWN"), "{err}");
    }

    /// `parse_show_blocks` splits multi-unit `systemctl show` output and indexes by both `Id=` and `Names=` aliases.
    #[test]
    fn parse_show_blocks_indexes_id_and_alias_names() {
        let raw = "Id=real.service\nNames=real.service alias.service\nLoadState=loaded\nUnitFileState=static\n\nId=masked.service\nNames=masked.service\nLoadState=masked\nUnitFileState=masked\n";
        let map = parse_show_blocks(raw);
        assert!(map.contains_key("real.service") && map.contains_key("alias.service") && map.contains_key("masked.service"));
        assert!(map["alias.service"].contains("LoadState=loaded"));
    }

    /// Bare template unit files (`foo@.timer`, `bar@.path`) are not valid unit names for `systemctl show` (passing one
    /// exits 1 and blinds the entire batch), while instantiated units (`foo@inst.timer`, `bar@1.path`) stay checked.
    /// Also: an empty `LoadState=` is UNKNOWN/RED (never OK on a non-service target), and a `LoadState=masked` target
    /// with a non-empty `UnitFileState` names `LoadState=masked` as the cause.
    #[test]
    fn templates_skipped_empty_load_state_is_red_and_load_masked_names_load_state() {
        let listing = "foo@.timer enabled\nbar@.path enabled\nfoo@inst.timer enabled\nbar@1.path enabled-runtime\n";
        let got = enabled_triggers(listing);
        assert_eq!(got, vec!["foo@inst.timer".to_owned(), "bar@1.path".to_owned()]);

        let empty_load = judge("t.timer", "backup.target", Some("UnitFileState=\nLoadState=\n"), &[]);
        assert!(empty_load.red && empty_load.why.contains("UNKNOWN"), "missing LoadState must never read OK: {empty_load:?}");

        let masked_load = judge("t.path", "x.service", Some("UnitFileState=static\nLoadState=masked\nExecStart={ path=/bin/true ; }\n"), &[]);
        assert!(masked_load.red && masked_load.why.contains("LoadState=masked"), "cause tag must name LoadState=masked: {masked_load:?}");
    }
}
