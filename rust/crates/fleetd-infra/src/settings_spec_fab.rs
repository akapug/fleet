//! Declarative `SettingSpec` definitions for `fleetd-fab` and `fleetd-gates` (fab-product) keys.

use super::{Product, ReadCadence, SettingSpec, SpecKind, SpecScope};

pub const JOB_SANDBOX: SettingSpec = SettingSpec {
    key: "job.sandbox",
    product: Product::Fab,
    kind: SpecKind::Choice {
        default: "bwrap",
        choices: &["none", "bwrap"],
    },
    cadence: ReadCadence::Live,
    doc: "Default job isolation wrapper used by fabd on nodes that support bubblewrap (none or bwrap).",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SANDBOX_NETWORK: SettingSpec = SettingSpec {
    key: "job.sandbox_network",
    product: Product::Fab,
    kind: SpecKind::Choice {
        default: "shared",
        choices: &["shared", "none"],
    },
    cadence: ReadCadence::Live,
    doc: "Default network namespace mode inside a bubblewrap-sandboxed fab job (shared or none).",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT: SettingSpec = SettingSpec {
    key: "placement.admit_io_pressure_max_pct",
    product: Product::Fab,
    kind: SpecKind::number(5.0, 0.0, 100.0),
    cadence: ReadCadence::Live,
    doc: "Maximum node I/O pressure percentage before fabd stops admitting new jobs to that node.",
    was: &[],
    scope: SpecScope::Host,
};

pub const READ_PAGE_ROWS: SettingSpec = SettingSpec {
    key: "read.page_rows",
    product: Product::Fab,
    kind: SpecKind::int(200, 1, 100_000),
    cadence: ReadCadence::Live,
    doc: "Maximum number of job records returned in a single fabd job-list page.",
    was: &[],
    scope: SpecScope::Host,
};

pub const LAND_GIT_WALK_MAX: SettingSpec = SettingSpec {
    key: "land.git_walk_max",
    product: Product::Fab,
    kind: SpecKind::int(200_000, 1, 100_000_000),
    cadence: ReadCadence::Live,
    doc: "Maximum commits walked per ancestry check in the pre-push land guard before failing closed.",
    was: &[],
    scope: SpecScope::Host,
};

pub const LAND_RANGE_MERGES_MAX: SettingSpec = SettingSpec {
    key: "land.range_merges_max",
    product: Product::Fab,
    kind: SpecKind::int(64, 1, 1_000_000),
    cadence: ReadCadence::Live,
    doc: "Maximum first-parent merge commits walked one by one past trunk in the pre-push land guard.",
    was: &[],
    scope: SpecScope::Host,
};

pub const LAND_GIT_CLOCK_SKEW_S: SettingSpec = SettingSpec {
    key: "land.git_clock_skew_s",
    product: Product::Fab,
    kind: SpecKind::int(86_400, 0, 31_536_000),
    cadence: ReadCadence::Live,
    doc: "Maximum seconds of commit-timestamp clock skew tolerated during pre-push ancestry walks.",
    was: &[],
    scope: SpecScope::Host,
};

pub const LAND_GIT_READ_TIMEOUT_S: SettingSpec = SettingSpec {
    key: "land.git_read_timeout_s",
    product: Product::Fab,
    kind: SpecKind::int(120, 1, 3_600),
    cadence: ReadCadence::Live,
    doc: "Timeout in seconds for each git read command run by the pre-push land guard.",
    was: &[],
    scope: SpecScope::Host,
};

pub const ARTIFACT_ERROR_EXIT: SettingSpec = SettingSpec {
    key: "artifact.error_exit",
    product: Product::Fab,
    kind: SpecKind::int(97, 1, 254),
    cadence: ReadCadence::Live,
    doc: "Exit code returned by fab node runners when artifact staging or sandbox preparation fails before the job command runs.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CI_COMPILER_USE_DEFAULT: SettingSpec = SettingSpec {
    key: "ci.compiler_use_default",
    product: Product::Fab,
    kind: SpecKind::Choice {
        default: "auto",
        choices: &["auto", "none"],
    },
    cadence: ReadCadence::Live,
    doc: "Default compiler-use mode when a submitted job does not declare one (auto detects Cargo workspaces; none disables detection).",
    was: &[],
    scope: SpecScope::Host,
};

pub const CI_SHELL_COMPILER_USE: SettingSpec = SettingSpec {
    key: "ci.shell_compiler_use",
    product: Product::Fab,
    kind: SpecKind::Choice {
        default: "none",
        choices: &["none", "read"],
    },
    cadence: ReadCadence::Live,
    doc: "Whether fab inspects shell-wrapped job commands for compiler invocations to attach warm target slots (none or read).",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SANDBOX_HIDE: SettingSpec = SettingSpec {
    key: "job.sandbox_hide",
    product: Product::Fab,
    kind: SpecKind::Words {
        default: &["/work", "/scratch", "/mnt", "/models", "/media", "/home", "/var/log"],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Host directories masked inside bubblewrap-sandboxed fab jobs so jobs cannot read unrelated host data.",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SANDBOX_HOME_KEEP: SettingSpec = SettingSpec {
    key: "job.sandbox_home_keep",
    product: Product::Fab,
    kind: SpecKind::Words {
        default: &[
            ".cache/ms-playwright",
            ".local/bin",
            ".local/lib",
            ".local/share/uv/python",
            ".cargo/bin",
            ".rustup/toolchains",
            ".rustup/settings.toml",
            ".elan/bin",
            ".elan/toolchains",
            ".local/share/fab-dev-tools",
            ".local/share/fab-jvm",
            ".local/go-*",
            "node-*",
            "zig-*",
            ".pyenv",
            ".nvm",
            "/home/linuxbrew",
            "/run/systemd/resolve",
        ],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Read-only home and toolchain paths kept visible inside bubblewrap-sandboxed fab jobs.",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SERVICE_IDLE_HELD_S: SettingSpec = SettingSpec {
    key: "job.service_idle_held_s",
    product: Product::Fab,
    kind: SpecKind::int(60, 0, 86_400),
    cadence: ReadCadence::Live,
    doc: "Seconds without output or CPU after which a job that serves (it wrote service to $FAB_JOB_SCRATCH/expect) is ended while its node waits for its jobs to end: a drain, a maintain or a whole booking that drains (0 = never).",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SILENCE_BUSY_CPU_S: SettingSpec = SettingSpec {
    key: "job.silence_busy_cpu_s",
    product: Product::Fab,
    kind: SpecKind::int(1, 0, 86_400),
    cadence: ReadCadence::Live,
    doc: "Minimum CPU seconds a running job must burn during a silence sweep interval to count as active despite no log output.",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SILENCE_DECLARED_MAX_S: SettingSpec = SettingSpec {
    key: "job.silence_declared_max_s",
    product: Product::Fab,
    kind: SpecKind::int(86_400, 0, 31_536_000),
    cadence: ReadCadence::Live,
    doc: "Upper bound in seconds on a job's self-declared silence expectation before fabd's silence monitor cancels it.",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SILENCE_S: SettingSpec = SettingSpec {
    key: "job.silence_s",
    product: Product::Fab,
    kind: SpecKind::int(900, 0, 86_400),
    cadence: ReadCadence::Live,
    doc: "Default seconds a job may stay quiet in both log output and CPU before fabd snapshots and cancels it (0 disables).",
    was: &[],
    scope: SpecScope::Host,
};

pub const JOB_SILENT_SNAPSHOT_BYTES: SettingSpec = SettingSpec {
    key: "job.silent_snapshot_bytes",
    product: Product::Fab,
    kind: SpecKind::int(65_536, 1_024, 16_777_216),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes captured into the process snapshot file before cancelling a silent job.",
    was: &[],
    scope: SpecScope::Host,
};

pub const NODE_PIN_PATIENCE_S: SettingSpec = SettingSpec {
    key: "node.pin_patience_s",
    product: Product::Fab,
    kind: SpecKind::int(60, 0, 86_400),
    cadence: ReadCadence::Live,
    doc: "Seconds a soft host pin or avoid preference holds before placement falls back to any node that fits, unless that node is still expected to end the job sooner (placement.finish_wait_max_s).",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_ADMIT_BY_MEASURED: SettingSpec = SettingSpec {
    key: "placement.admit_by_measured",
    product: Product::Fab,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether placement charges running jobs by measured CPU use instead of their full core grant when admitting new work.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_FINISH_RUNS_MIN: SettingSpec = SettingSpec {
    key: "placement.finish_runs_min",
    product: Product::Fab,
    kind: SpecKind::int(2, 1, 1_000),
    cadence: ReadCadence::Live,
    doc: "Minimum finished runs on a node before placement trusts that node's learned wall time for finish-time ranking.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_FINISH_WAIT_MAX_S: SettingSpec = SettingSpec {
    key: "placement.finish_wait_max_s",
    product: Product::Fab,
    kind: SpecKind::int(120, 0, 86_400),
    cadence: ReadCadence::Live,
    doc: "Maximum seconds placement holds a job for a faster node expected to finish sooner (0 disables holding).",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_GATE_MIN_CORES: SettingSpec = SettingSpec {
    key: "placement.gate_min_cores",
    product: Product::Fab,
    kind: SpecKind::int(12, 1, 1_024),
    cadence: ReadCadence::Live,
    doc: "Minimum core count reserved for land and gate jobs when placing on eligible build nodes.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_LEARNED_CLAIM_RUNS: SettingSpec = SettingSpec {
    key: "placement.learned_claim_runs",
    product: Product::Fab,
    kind: SpecKind::int(3, 1, 1_000),
    cadence: ReadCadence::Live,
    doc: "Minimum finished runs of a job kind before placement sizes elastic claims from its own history instead of its program family.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_PACK_FIRST: SettingSpec = SettingSpec {
    key: "placement.pack_first",
    product: Product::Fab,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether placement packs near-tie jobs onto busier nodes first instead of spreading them across the widest idle nodes.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_RANK_BY_FINISH_ALL: SettingSpec = SettingSpec {
    key: "placement.rank_by_finish_all",
    product: Product::Fab,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether placement ranks nodes by expected finish time for all jobs instead of release follow builds alone.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_RANK_TIE_MARGIN: SettingSpec = SettingSpec {
    key: "placement.rank_tie_margin",
    product: Product::Fab,
    kind: SpecKind::number(0.2, 0.0, 0.999),
    cadence: ReadCadence::Live,
    doc: "Fractional finish-time tie margin under 1 within which packing and autosleep preferences break ties between candidate nodes.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_TIMING_PATIENCE_S: SettingSpec = SettingSpec {
    key: "placement.timing_patience_s",
    product: Product::Fab,
    kind: SpecKind::int(300, 0, 86_400),
    cadence: ReadCadence::Live,
    doc: "Seconds a quiet-node job or a land gate waits for a calm node before it starts on a loaded one and says so.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLACEMENT_TIMING_MAX_LOAD_PER_THREAD: SettingSpec = SettingSpec {
    key: "placement.timing_max_load_per_thread",
    product: Product::Fab,
    kind: SpecKind::number(0.7, 0.01, 100.0),
    cadence: ReadCadence::Live,
    doc: "Load per thread within which a node is quiet enough for a quiet-node job: the busier of its busy cores and its 1-minute load.",
    was: &[],
    scope: SpecScope::Host,
};

pub const ALL: &[&SettingSpec] = &[
    &PLACEMENT_TIMING_PATIENCE_S,
    &PLACEMENT_TIMING_MAX_LOAD_PER_THREAD,
    &JOB_SANDBOX,
    &JOB_SANDBOX_NETWORK,
    &PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT,
    &READ_PAGE_ROWS,
    &LAND_GIT_WALK_MAX,
    &LAND_RANGE_MERGES_MAX,
    &LAND_GIT_CLOCK_SKEW_S,
    &LAND_GIT_READ_TIMEOUT_S,
    &ARTIFACT_ERROR_EXIT,
    &CI_COMPILER_USE_DEFAULT,
    &CI_SHELL_COMPILER_USE,
    &JOB_SANDBOX_HIDE,
    &JOB_SANDBOX_HOME_KEEP,
    &JOB_SERVICE_IDLE_HELD_S,
    &JOB_SILENCE_BUSY_CPU_S,
    &JOB_SILENCE_DECLARED_MAX_S,
    &JOB_SILENCE_S,
    &JOB_SILENT_SNAPSHOT_BYTES,
    &NODE_PIN_PATIENCE_S,
    &PLACEMENT_ADMIT_BY_MEASURED,
    &PLACEMENT_FINISH_RUNS_MIN,
    &PLACEMENT_FINISH_WAIT_MAX_S,
    &PLACEMENT_GATE_MIN_CORES,
    &PLACEMENT_LEARNED_CLAIM_RUNS,
    &PLACEMENT_PACK_FIRST,
    &PLACEMENT_RANK_BY_FINISH_ALL,
    &PLACEMENT_RANK_TIE_MARGIN,
];

/// Whether a `SettingSpec` key in `ALL` is read by `fabd` from `fabd.json` (overlaid by `_global/settings.json` and
/// live `config.set`), rather than by `fleetd-gates` (`land.*`). Those keys resolve through `fabd`'s single
/// `config.get` resolver on `fab settings get` and `fab settings explain` so both verbs report the same value and file.
pub fn is_fabd_policy_key(key: &str) -> bool {
    ALL.iter().any(|s| s.key == key && !s.key.starts_with("land."))
}
