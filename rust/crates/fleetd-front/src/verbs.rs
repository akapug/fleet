//! Duty 1's `cli.run` verbs whose body is another crate's pass or gen3's fixed consolidation text: the front owns the
//! verb (its ledger row names duty 1) and answers it as gen3's verb table did (fleetd/seats/ops.py `tops`), with no
//! second copy of the body.
//!
//! - `fleet tuning` (ops.py:1144-1149 over fleetd/tuning.py `serve`, :567-594): the verb's own refusals here, then duty
//!   14's read (fleetd_actuators::tuning::tick_main `run`), the timer's body.
//! - `fleet costprobe` (ops.py:1086-1095), `fleet transcript` (ops.py:1191-1201) and `fleet search` (fleetd/sessions/verbs.py
//!   `search_verb` over fleetd/searchfold.py): consolidated verbs, answered so the retired spelling never reaches an older
//!   release.

use fleetd_infra::duty::CliAnswer;
use std::path::Path;

pub(crate) use fleetd_infra::argv::asks_help;

/// A pass's two streams as a verb's answer: its output lines, its error lines as notes, its exit code.
fn captured(rc: i32, out: &[u8], err: &[u8]) -> CliAnswer {
    let split = |b: &[u8]| -> Vec<String> {
        let text = String::from_utf8_lossy(b);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        if text.is_empty() { Vec::new() } else { text.split('\n').map(str::to_owned).collect() }
    };
    CliAnswer { lines: split(out), notes: split(err), rc }
}

/// `fleet tuning [--json] [--dry]` (tuning.py:567-594 `serve`): help, the unknown flag, `--install-timer` and `--post`
/// refuse here as gen3's verb refuses them; the read is duty 14's pass over this front's estate and fab home.
pub(crate) fn tuning(global: &Path, fab_home: &Path, args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, fleetd_actuators::tuning::USAGE.split('\n').map(str::to_owned).collect());
    }
    let known = ["--json", "--dry", "--install-timer", "--post"];
    if let Some(refusal) = fleetd_infra::argv::unknown_flag("fleet tuning", args, &known, &["--room"], None, &[]) {
        return CliAnswer::refuse(2, refusal);
    }
    if args.iter().any(|w| w == "--install-timer") {
        return CliAnswer::refuse(2, "fleet tuning --install-timer: the door renders fleet-tuning-watch from routes.json timers.tuning; nothing is installed here".into());
    }
    if args.iter().any(|w| w == "--post" || w == "--room") {
        return CliAnswer::refuse(2, "fleet tuning --post: the per-seat room row and its dedup latch are not carried in this release; `fleet tuning` reads and reports".into());
    }
    let mut words = vec!["run".to_owned(), "--state-root".to_owned(), global.display().to_string()];
    words.extend(args.iter().filter(|w| matches!(w.as_str(), "--json" | "--dry")).cloned());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let rc = fleetd_actuators::tuning::tick_main(&words, Some(fab_home.to_path_buf()), &mut out, &mut err);
    captured(rc, &out, &err)
}

const COSTPROBE: &str = "fleet costprobe is consolidated into fleetd's hub-cost book, which records the CPU and wall time of every real call on the hub";

/// `fleet costprobe` (ops.py:1086-1095): help is the usage and the consolidation; anything else refuses with it, exit 2.
pub(crate) fn costprobe(args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, vec!["usage: fleet costprobe    (consolidated; nothing to run)".into(), COSTPROBE.into()]);
    }
    CliAnswer::refuse(2, COSTPROBE.into())
}

const TRANSCRIPT: &str = "fleet transcript is consolidated into cv show (cv 0.18): `cv show <ID>` prints a session whole, and `--first N`, `--last N`, `--range A..B`, `--around N`/`--context K` or `--max-bytes N` window it. cv's flags and output are used as they are; the old --find/--limit/--json spelling is not mapped onto them";

/// `fleet transcript` (ops.py:1191-1201): help is cv show's usage and the consolidation; anything else refuses, exit 2.
pub(crate) fn transcript(args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, vec![
            "usage: cv show <ID> [--first N | --last N | --range A..B | --around N --context K | --max-bytes N]".into(),
            TRANSCRIPT.into(),
        ]);
    }
    CliAnswer::refuse(2, TRANSCRIPT.into())
}

/// fleetd/searchfold.py `USAGE`.
const SEARCH_USAGE: &str = "usage: fleet search    (consolidated into `cv search`: `cv search QUERY [--limit N] [--harness H] [--json]`)";

/// fleetd/searchfold.py `ANSWER`: whatever was typed, the fold names cv's own flags and searches nothing.
const SEARCH: &str = "fleet search is consolidated into `cv search` (the one recall index), which is the search this verb wrapped: `cv search QUERY [--limit N] [--harness H] [--json]`. Legacy `--scope` and `--refs` flags are not translated; nothing was searched here.";

/// `fleet search` (fleetd/sessions/verbs.py `search_verb`): help is the usage, exit 0; anything else refuses, exit 2,
/// without reading a transcript.
pub(crate) fn search(args: &[String]) -> CliAnswer {
    if asks_help(args) {
        return CliAnswer::out(0, SEARCH_USAGE.split('\n').map(str::to_owned).collect());
    }
    CliAnswer::refuse(2, SEARCH.into())
}

/// These words used to reach the Gen3-only host controller. Do not run a system manager from the front.
pub(crate) fn slice_limits(args: &[String]) -> CliAnswer {
    let next = "Use fab settings get slicelimits.cpu_quota_percent to inspect the CPU policy; this front cannot apply or verify systemd limits.";
    if fleetd_infra::argv::asks_help(args) {
        return CliAnswer::out(0, vec!["usage: fab slice-limits [--seats] [--json]".into(), next.into()]);
    }
    CliAnswer::refuse(2, format!("fab slice-limits: nothing read or applied. {next}"))
}

/// Only an isolated help flag counts; never interpret an input filename as permission to run a round.
pub(crate) fn w0(args: &[String]) -> CliAnswer {
    let next = "W0 is not shipped here. Use fab test for an isolated local check; no paid execution or evidence writes.";
    if matches!(args, [_, flag] if flag == "-h" || flag == "--help") {
        return CliAnswer::out(0, vec!["usage: fleet w0 validate --manifest M --plan P --results R".into(),
            "       fleet w0 dry-round --manifest M --plan P --inventory TOML [--dry-run]".into(), next.into()]);
    }
    CliAnswer::refuse(2, format!("fleet w0: nothing ran. {next}"))
}
