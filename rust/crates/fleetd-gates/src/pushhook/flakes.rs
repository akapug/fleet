//! Known-flake confirmation for the push-tests rung (gen3 `d8578b2e668c`:
//! `land/pushhook/alonerun.py` `flake_module`/`_kind`/`infer`/`caused_main`,
//! `land/pushhook/pushtests.py` `judge`/`confirm_quiet`/`FAB_PUSH_KNOWN_FLAKES`).

use std::collections::{BTreeMap, BTreeSet};

/// Job-environment variable carrying host-flake records into a module job (never inherited).
pub const KNOWN_FLAKES_ENV: &str = "FAB_PUSH_KNOWN_FLAKES";
/// Unanswered reason when a known flaky red awaits quiet confirmation.
pub const FLAKE_CONFIRM_NEEDED: &str =
    "known flaky red: no second validated tip/base pair or named tip pass";
/// Flag passed to the answer runner for quiet confirmation.
pub const QUIET_NODE_FLAG: &str = "--quiet-node";
/// Module job script preamble dropping inherited push-tests knobs before reading `jobenv`.
pub const JOB_SCRIPT_UNSET: &str = "unset FAB_PUSH_ANSWER_STOP FAB_PUSH_ANSWER_MAX FAB_PUSH_KEEPER_SKIP FAB_PUSH_RUST_TEST_THREADS FAB_PUSH_KNOWN_FLAKES FAB_PUSH_TAIL_RELEASE FAB_PUSH_WIDEN FAB_PUSH_RUST_DIFF FAB_PUSH_RUST_PACKAGES";

const GREEN_OUTCOMES: [&str; 2] = ["passed", "expected_failure"];
const RED_OUTCOMES: [&str; 3] = ["failed", "error", "unexpected_success"];
const UNSET_KEYS: [&str; 9] = [
    "FAB_PUSH_ANSWER_STOP",
    "FAB_PUSH_ANSWER_MAX",
    "FAB_PUSH_KEEPER_SKIP",
    "FAB_PUSH_RUST_TEST_THREADS",
    "FAB_PUSH_KNOWN_FLAKES",
    "FAB_PUSH_TAIL_RELEASE",
    "FAB_PUSH_WIDEN",
    "FAB_PUSH_RUST_DIFF",
    "FAB_PUSH_RUST_PACKAGES",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestCaseRow {
    pub id: String,
    pub named: bool,
    pub outcome: String,
    pub sigs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AloneReceipt {
    pub state: String,
    pub tests: Vec<TestCaseRow>,
    pub why: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleAnswer {
    pub tip: Vec<AloneReceipt>,
    pub base: Option<AloneReceipt>,
    pub inferred: Option<Inference>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inference {
    pub as_kind: String,
    pub from: Vec<String>,
    pub why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    pub flaky: BTreeMap<String, String>,
    pub inherited: BTreeMap<String, String>,
    pub caused: BTreeMap<String, String>,
    pub unanswered: BTreeMap<String, String>,
    pub unread: BTreeSet<String>,
    pub keeper_flaky: BTreeMap<String, String>,
    pub pending_flakes: BTreeMap<String, BTreeMap<String, bool>>,
    /// Tests `judge` marked CAUSED from an `inferred` answer (never run alone): they keep their word and
    /// are never sent to quiet confirmation (gen3 1317d19c60c7 `verdict["inferred"]`).
    pub inferred: BTreeSet<String>,
}

fn covers_test(names: &BTreeSet<String>, test: &str) -> bool {
    names
        .iter()
        .any(|n| n == test || test.starts_with(&format!("{n}.")))
}

fn matches_any(name: &str, target: &str) -> bool {
    name == target
        || name.starts_with(&format!("{target}."))
        || target.starts_with(&format!("{name}."))
}

/// gen3 `alonerun.py` `flake_module`: containing or contained name means this module answers its own reds.
pub fn flake_module(module: &str, known_flakes: &[String]) -> bool {
    known_flakes.iter().any(|name| matches_any(module, name))
}

fn reds_of(receipt: &AloneReceipt) -> BTreeMap<String, Vec<String>> {
    receipt
        .tests
        .iter()
        .filter(|t| RED_OUTCOMES.contains(&t.outcome.as_str()))
        .map(|t| (t.id.clone(), t.sigs.clone()))
        .collect()
}

fn named_outcome(receipt: Option<&AloneReceipt>, test: &str, outcomes: &[&str]) -> bool {
    let Some(r) = receipt else {
        return false;
    };
    r.state == "executed"
        && r.tests
            .iter()
            .any(|row| row.id == test && row.named && outcomes.contains(&row.outcome.as_str()))
}

fn named_green(receipt: Option<&AloneReceipt>, test: &str) -> bool {
    let Some(r) = receipt else {
        return false;
    };
    named_outcome(Some(r), test, &GREEN_OUTCOMES) && !reds_of(r).contains_key(test)
}

/// gen3 `alonerun.py` `_kind`: returns `("other", [])` if any new red matches `known_flakes`,
/// preventing a known flake's first pair from stopping the worker or inferring another red.
pub fn alone_kind(
    tip: &AloneReceipt,
    base: &AloneReceipt,
    known_flakes: &[String],
) -> (&'static str, Vec<String>) {
    if tip.state != "executed" || base.state != "executed" {
        return ("other", Vec::new());
    }
    let tip_reds = reds_of(tip);
    if tip_reds.is_empty() {
        return ("other", Vec::new());
    }
    let base_reds = reds_of(base);
    let new_reds: Vec<(&String, &Vec<String>)> = tip_reds
        .iter()
        .filter(|(id, _)| !base_reds.contains_key(*id))
        .collect();
    if new_reds.iter().any(|(id, _)| {
        known_flakes
            .iter()
            .any(|name| *id == name || id.starts_with(&format!("{name}.")))
    }) {
        return ("other", Vec::new());
    }
    if !new_reds.is_empty() {
        let sigs: Vec<String> = new_reds
            .into_iter()
            .flat_map(|(_, s)| s.iter().cloned())
            .collect();
        return ("caused", sigs);
    }
    ("inherited", Vec::new())
}

/// gen3 `alonerun.py` `infer`: infer CAUSED from answered reds while excluding any known flake.
pub fn infer(
    answered: &BTreeMap<String, (AloneReceipt, AloneReceipt, Vec<String>)>,
    first: &[String],
    stop: usize,
    cap: usize,
    known_flakes: &[String],
) -> Option<Inference> {
    if stop == 0 && cap == 0 {
        return None;
    }
    let mut caused_mods = BTreeSet::new();
    let mut sig_sources: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (module, (tip, base, _lines)) in answered {
        let (kind, sigs) = alone_kind(tip, base, known_flakes);
        if kind == "caused" {
            caused_mods.insert(module.clone());
            for sig in sigs {
                sig_sources.entry(sig).or_default().insert(module.clone());
            }
        }
    }
    if stop > 0 && caused_mods.len() >= stop {
        let from: Vec<String> = caused_mods.into_iter().collect();
        return Some(Inference {
            as_kind: "caused".to_owned(),
            why: format!(
                "{} answered red(s) already read CAUSED; stopping early",
                from.len()
            ),
            from,
        });
    }
    if stop > 0 {
        for line in first {
            if let Some(mods) = sig_sources.get(line) {
                if mods.len() >= stop {
                    return Some(Inference {
                        as_kind: "caused".to_owned(),
                        from: mods.iter().cloned().collect(),
                        why: format!("same failure signature ({line}) already read CAUSED"),
                    });
                }
            }
        }
    }
    if cap > 0 && answered.len() >= cap {
        let same: Vec<String> = answered
            .iter()
            .filter(|(_, (_, _, lines))| lines.as_slice() == first)
            .map(|(m, _)| m.clone())
            .collect();
        if same.len() >= stop.max(1)
            && same
                .iter()
                .all(|m| alone_kind(&answered[m].0, &answered[m].1, known_flakes).0 == "caused")
        {
            return Some(Inference {
                as_kind: "caused".to_owned(),
                why: format!("past {} answered reds, matching samples all read CAUSED", answered.len()),
                from: same,
            });
        }
    }
    None
}

/// gen3 `alonerun.py` `caused_main`: answered modules that trigger early stop (known flakes excluded).
pub fn caused_stop(
    answered: &BTreeMap<String, (AloneReceipt, AloneReceipt, Vec<String>)>,
    stop: usize,
    known_flakes: &[String],
) -> Vec<String> {
    if stop == 0 {
        return Vec::new();
    }
    let caused: Vec<String> = answered
        .iter()
        .filter(|(_, (tip, base, _))| alone_kind(tip, base, known_flakes).0 == "caused")
        .map(|(m, _)| m.clone())
        .collect();
    if caused.len() >= stop {
        caused
    } else {
        Vec::new()
    }
}

fn mark_pending(out: &mut Verdict, module: &str, test: &str, first_pair: bool) {
    out.pending_flakes
        .entry(module.to_owned())
        .or_default()
        .insert(test.to_owned(), first_pair);
    out.unanswered
        .insert(module.to_owned(), FLAKE_CONFIRM_NEEDED.to_owned());
}

/// gen3 `pushtests.py` `judge`: a known flaky red from one tip/base pair is kept in `pending_flakes`
/// and `unanswered`, never `caused`, never cleared, and never taking the keeper shortcut.
pub fn judge(
    rows: &BTreeMap<String, Vec<String>>,
    answers: &BTreeMap<String, ModuleAnswer>,
    keeper_flaky: &BTreeSet<String>,
) -> Verdict {
    let mut out = Verdict::default();
    for (module, first_reds) in rows {
        if first_reds.is_empty() {
            continue;
        }
        let got = answers.get(module);
        let inferred = got.filter(|g| g.tip.is_empty()).and_then(|g| g.inferred.as_ref());
        if let Some(guess) = inferred {
            if first_reds.iter().any(|t| covers_test(keeper_flaky, t)) {
                out.unread.insert(module.clone());
                continue;
            }
            for t in first_reds {
                out.caused.insert(t.clone(), guess.why.clone());
                out.inferred.insert(t.clone());
            }
            continue;
        }
        let Some(got) = got.filter(|g| !g.tip.is_empty()) else {
            if first_reds.iter().all(|t| covers_test(keeper_flaky, t)) {
                for t in first_reds {
                    out.keeper_flaky.insert(t.clone(), module.clone());
                }
            } else {
                out.unread.insert(module.clone());
            }
            continue;
        };
        let last = got.tip.last().expect("non-empty tip");
        if last.state != "executed" {
            out.unanswered.insert(
                module.clone(),
                format!(
                    "alone on the tip: {}",
                    last.why.as_deref().unwrap_or("no execution observed")
                ),
            );
            for test in first_reds {
                if covers_test(keeper_flaky, test) {
                    mark_pending(&mut out, module, test, false);
                }
            }
            continue;
        }
        let reds = reds_of(last);
        if reds.is_empty() {
            if last
                .tests
                .iter()
                .any(|t| t.named && GREEN_OUTCOMES.contains(&t.outcome.as_str()))
            {
                for test in first_reds {
                    out.flaky.insert(test.clone(), module.clone());
                }
            } else {
                out.unanswered.insert(
                    module.clone(),
                    "alone on the tip no test passed (all skipped)".to_owned(),
                );
            }
            for test in first_reds {
                if covers_test(keeper_flaky, test) && !named_green(Some(last), test) {
                    out.flaky.remove(test);
                    mark_pending(&mut out, module, test, false);
                }
            }
            continue;
        }
        let main = got.base.as_ref();
        if main.is_none_or(|m| m.state != "executed") {
            for test in reds.keys() {
                if covers_test(keeper_flaky, test) {
                    mark_pending(&mut out, module, test, false);
                }
            }
        }
        let Some(main) = main else {
            out.unread.insert(module.clone());
            continue;
        };
        if main.state != "executed" {
            out.unanswered.insert(
                module.clone(),
                format!(
                    "alone on base: {}",
                    main.why.as_deref().unwrap_or("no execution observed")
                ),
            );
            continue;
        }
        let main_reds = reds_of(main);
        for (test, sigs) in &reds {
            if !main_reds.contains_key(test) {
                if covers_test(keeper_flaky, test) {
                    let validated_first = named_outcome(Some(last), test, &RED_OUTCOMES)
                        && named_green(Some(main), test);
                    mark_pending(&mut out, module, test, validated_first);
                    continue;
                }
                let why = if sigs.is_empty() {
                    "?".to_owned()
                } else {
                    sigs.join(" | ")
                };
                out.caused
                    .insert(test.clone(), format!("red on the tip ({why}), green on base"));
            } else {
                out.inherited.insert(test.clone(), module.clone());
            }
        }
    }
    out
}

/// gen3 `pushtests.py` `confirm_quiet`: ask each caused or pending-flake module alone on a quiet node
/// (`--quiet-node`). An exact named tip pass clears a pending flake; a second validated tip-red/base-green
/// pair (when the first pair was also validated) makes it CAUSED; anything else stays unanswered.
pub fn confirm_quiet<F>(
    rows: &BTreeMap<String, Vec<String>>,
    answers: &mut BTreeMap<String, ModuleAnswer>,
    verdict: &Verdict,
    keeper_flaky: &BTreeSet<String>,
    mut run_answer: F,
) -> Verdict
where
    F: FnMut(&[String], &[String]) -> BTreeMap<String, (Option<AloneReceipt>, Option<AloneReceipt>)>,
{
    let mut confirm_set: BTreeSet<String> = verdict.pending_flakes.keys().cloned().collect();
    // Every module holding a CAUSED red, not only one whose red showed in the module job's own run: an alone
    // answer reports each test it saw fail, so a test green in the module job and red only in the loaded
    // in-job answer was CAUSED with no quiet confirmation at all (gen3 1317d19c60c7, 12-05 three lands:
    // tests.parity.test_rust_workspace's fleetd_core lib, native_endpoint and chat_wait_native targets).
    // An inferred CAUSED red (never answered, `infer`) keeps its word and is not confirmed.
    let caused: Vec<&String> = verdict
        .caused
        .keys()
        .filter(|t| !verdict.inferred.contains(*t))
        .collect();
    for module in rows.keys() {
        if caused
            .iter()
            .any(|t| t.as_str() == module || t.starts_with(&format!("{module}.")))
        {
            confirm_set.insert(module.clone());
        }
    }
    if confirm_set.is_empty() {
        return verdict.clone();
    }
    let confirm: Vec<String> = confirm_set.iter().cloned().collect();
    let flags = vec![QUIET_NODE_FLAG.to_owned()];
    let fresh = run_answer(&confirm, &flags);
    for module in &confirm {
        answers.remove(module);
        if let Some((tip, base)) = fresh.get(module) {
            let mut tip_vec = Vec::new();
            if let Some(t) = tip {
                tip_vec.push(t.clone());
            }
            if !tip_vec.is_empty() || base.is_some() {
                answers.insert(
                    module.clone(),
                    ModuleAnswer {
                        tip: tip_vec,
                        base: base.clone(),
                        inferred: None,
                    },
                );
            }
        }
    }
    let mut again = judge(rows, answers, keeper_flaky);
    for module in &confirm {
        if again.unread.remove(module) {
            again.unanswered.insert(
                module.clone(),
                "its quiet confirmation wrote no receipt for it".to_owned(),
            );
        }
    }
    for (module, tests) in &verdict.pending_flakes {
        let got = answers.get(module);
        let tip = got.and_then(|g| g.tip.last());
        let base = got.and_then(|g| g.base.as_ref());
        let remaining = again.pending_flakes.entry(module.clone()).or_default();
        for (test, &first_base_green) in tests {
            again.caused.remove(test);
            again.flaky.remove(test);
            again.inherited.remove(test);
            again.keeper_flaky.remove(test);
            again.inferred.remove(test);
            if named_green(tip, test) {
                again.flaky.insert(test.clone(), module.clone());
                remaining.remove(test);
            } else if first_base_green
                && named_outcome(tip, test, &RED_OUTCOMES)
                && named_green(base, test)
            {
                again.caused.insert(
                    test.clone(),
                    "red on the tip, green on base in two jobs (including quiet confirmation)"
                        .to_owned(),
                );
                remaining.remove(test);
            } else {
                remaining.insert(test.clone(), first_base_green);
            }
        }
        if !remaining.is_empty() {
            again
                .unanswered
                .insert(module.clone(), FLAKE_CONFIRM_NEEDED.to_owned());
        } else {
            again.pending_flakes.remove(module);
            if again.unanswered.get(module).map(String::as_str) == Some(FLAKE_CONFIRM_NEEDED) {
                again.unanswered.remove(module);
            }
        }
    }
    again
}

/// Build the `jobenv` entry for `FAB_PUSH_KNOWN_FLAKES`, scoped strictly to `selected` modules.
pub fn build_known_flakes_jobenv(
    k_flaky: &[String],
    selected: &[String],
) -> BTreeMap<String, String> {
    let mut worker_flakes: Vec<String> = k_flaky
        .iter()
        .filter(|name| selected.iter().any(|m| matches_any(name, m)))
        .cloned()
        .collect();
    worker_flakes.sort();
    worker_flakes.dedup();
    let mut env = BTreeMap::new();
    if !worker_flakes.is_empty() {
        env.insert(KNOWN_FLAKES_ENV.to_owned(), worker_flakes.join(" "));
    }
    env
}

/// Apply `jobenv` onto an inherited environment after unsetting all push-tests control variables
/// (`FAB_PUSH_KNOWN_FLAKES` included), matching [`JOB_SCRIPT_UNSET`].
pub fn apply_jobenv(
    inherited: &BTreeMap<String, String>,
    jobenv: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = inherited.clone();
    for key in UNSET_KEYS {
        out.remove(key);
    }
    for (k, v) in jobenv {
        out.insert(k.clone(), v.clone());
    }
    out
}
