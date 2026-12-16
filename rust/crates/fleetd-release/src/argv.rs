//! `fab release` argv grammar and parser built exclusively on `fleetd_infra::argv`.
//!
//! Covers all Gen3 `fab release` subcommands and flags (`fabd/releaseverb.py`,
//! `fabd/releasefollow.py`, `fabd/exportfollow.py`, `fabd/releasetimer.py`,
//! and `scripts/deploy.py`):
//! - `fab release follow [status | run [--timer] [--front-down SHA] | --break-glass SHA ...]`
//! - `fab release nightly [status | run | --install-timer]` with
//!   `--target`, `--repo`, `--trunk`, `--public`, `--gh-repo`, `--hub-dir`, `--timer`, `--host`
//! - `fab release export follow [status | run [--timer]]`
//! - `fab release door <subcommand> [...]` with `--channel`, `--expected-front`, `--dry-run`,
//!   `--reason`, `--rehearsal`, `--release`, `--clear`, `--force`, `--scheduled`, `--target` (`seat-pin`)
//!
//! Unknown options, missing option values, and unexpected positionals fail with
//! `ReleaseError::Usage` (exit code 2).

use crate::door::Channel;
use crate::follow::BreakGlassRequest;
use crate::ReleaseError;
use fleetd_infra::argv::{
    self, Arity, FlagSpec, Grammar, NextValue, Parsed, Positionals, Repeat, Terminator,
    UnknownOption, ValueForm,
};
use serde::{Deserialize, Serialize};

const USAGE: &str = "usage: fab release follow [status | run [--timer] [--front-down SHA] | --break-glass SHA [--reason TEXT] [--actor NAME] [--ttl SECS]]\n\
  | nightly [status | run] [--target NAME] [--repo PATH] [--trunk REF] [--public URL] [--gh-repo OWNER/NAME] [--hub-dir PATH] [--timer]\n\
  | nightly --install-timer [--host HOST]\n\
  | export follow [status | run [--timer] [--dry-run] [--force] [--json] | run --public-cut [--repo PATH] [--json]]\n\
  | export <sha> [--repo PATH] [--to BARE_REPO] [--check [--onto MAIN | --all-tracked] | --dry-run] [--names-file PATH] [--needles-file PATH] [--pull TEXT] [--json]\n\
  | door <subcommand> [options]";

const fn switch_flag(name: &'static str, repeat: Repeat) -> FlagSpec<'static> {
    FlagSpec { name, aliases: &[], arity: Arity::Switch, repeat }
}

const fn val_flag(name: &'static str, repeat: Repeat) -> FlagSpec<'static> {
    FlagSpec { name, aliases: &[], arity: Arity::Value(ValueForm::Either(NextValue::NonOption)), repeat }
}

const FOLLOW_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        switch_flag("--timer", Repeat::Reject),
        val_flag("--front-down", Repeat::Reject),
        val_flag("--break-glass", Repeat::Reject),
        val_flag("--reason", Repeat::Reject),
        val_flag("--actor", Repeat::Reject),
        val_flag("--ttl", Repeat::Reject),
        val_flag("--rollback", Repeat::Reject),
    ],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

const NIGHTLY_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        val_flag("--target", Repeat::Reject),
        val_flag("--repo", Repeat::Reject),
        val_flag("--trunk", Repeat::Reject),
        val_flag("--public", Repeat::Reject),
        val_flag("--gh-repo", Repeat::Reject),
        val_flag("--hub-dir", Repeat::Reject),
        switch_flag("--timer", Repeat::Reject),
        switch_flag("--install-timer", Repeat::Reject),
        val_flag("--host", Repeat::Reject),
    ],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

const EXPORT_FOLLOW_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        switch_flag("--timer", Repeat::Reject),
        switch_flag("--dry-run", Repeat::Reject),
        switch_flag("--force", Repeat::Reject),
        switch_flag("--public-cut", Repeat::Reject),
        val_flag("--repo", Repeat::Reject),
        switch_flag("--json", Repeat::Last),
    ],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

const EXPORT_TREE_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        val_flag("--repo", Repeat::Reject),
        val_flag("--to", Repeat::Reject),
        switch_flag("--check", Repeat::Reject),
        switch_flag("--dry-run", Repeat::Reject),
        val_flag("--names-file", Repeat::Reject),
        val_flag("--needles-file", Repeat::Reject),
        val_flag("--pull", Repeat::Reject),
        val_flag("--onto", Repeat::Reject),
        switch_flag("--all-tracked", Repeat::Reject),
        switch_flag("--json", Repeat::Last),
    ],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

const DOOR_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        val_flag("--channel", Repeat::Last),
        val_flag("--expected-front", Repeat::Reject),
        switch_flag("--dry-run", Repeat::Reject),
        switch_flag("--apply", Repeat::Reject),
        switch_flag("--force", Repeat::Reject),
        switch_flag("--scheduled", Repeat::Reject),
        switch_flag("--clear", Repeat::Reject),
        val_flag("--reason", Repeat::Reject),
        val_flag("--rehearsal", Repeat::Reject),
        val_flag("--release", Repeat::Reject),
        switch_flag("--json", Repeat::Last),
        val_flag("--actor", Repeat::Reject),
        val_flag("--until", Repeat::Reject),
        val_flag("--forks-per-sec", Repeat::Reject),
        val_flag("--live-jobs", Repeat::Reject),
        val_flag("--batch-size", Repeat::Reject),
        val_flag("--key", Repeat::Reject),
        val_flag("--old-value", Repeat::Reject),
        val_flag("--new-value", Repeat::Reject),
        val_flag("--incarnation", Repeat::Reject),
        val_flag("--settings-file", Repeat::Reject),
        val_flag("--fleet-settings", Repeat::Reject),
        val_flag("--source", Repeat::Reject),
        val_flag("--to", Repeat::Reject),
        switch_flag("--no-restart", Repeat::Reject),
        val_flag("--scope", Repeat::Reject),
        val_flag("--unit-dir", Repeat::Reject),
        switch_flag("--bed", Repeat::Reject),
        val_flag("--dest-key", Repeat::Reject),
        val_flag("--repo-dir", Repeat::Reject),
        val_flag("--queue-dir", Repeat::Reject),
        val_flag("--tmpdir", Repeat::Reject),
        switch_flag("--no-enable", Repeat::Reject),
        val_flag("--target", Repeat::Reject),
    ],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

/// Parsed options for `fab release nightly [status | run]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NightlyOptions {
    pub target: Option<String>,
    pub repo: Option<String>,
    pub trunk: Option<String>,
    pub public_url: Option<String>,
    pub gh_repo: Option<String>,
    pub hub_dir: Option<String>,
    pub timer: bool,
    pub dry_run: bool,
}

/// Strongly typed result of parsing `fab release ...` argv.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParsedReleaseCommand {
    FollowStatus,
    FollowRun { timer: bool, front_down: Option<String> },
    FollowBreakGlass(BreakGlassRequest),
    FollowHandRollback { target_sha: String, actor: String, reason: String },
    NightlyStatus(NightlyOptions),
    NightlyRun(NightlyOptions),
    NightlyInstallTimer { host: Option<String> },
    ExportFollowStatus,
    ExportFollowRun { timer: bool, #[serde(default)] dry_run: bool, #[serde(default)] force: bool, #[serde(default)] public_cut: bool, #[serde(default)] public_repo: Option<String> },
    /// Read-only inventory, never an export target or a merge verdict.
    ExportNameCounts { sha: String, repo: Option<String>, names_file: String },
    ExportTree {
        sha: String,
        repo: Option<String>,
        to: Option<String>,
        check: bool,
        dry_run: bool,
        names_file: Option<String>,
        needles_file: Option<String>,
        pull_label: Option<String>,
        /// --check --onto MAIN: judge the merge of the tip onto MAIN against MAIN (export refusals and the private
        /// names the merge adds to every tracked file: export::land), the one answer land-gate --export reads.
        #[serde(default)]
        onto: Option<String>,
    },
    DoorStatus { channel: Option<Channel> },
    DoorMint { channel: Channel, source_dir: String, sha: String },
    DoorLedger,
    DoorPromotion,
    DoorDeploy { channel: Channel, sha: String, source_dir: Option<String> },
    DoorHotfix { channel: Channel, sha: String, reason: String },
    DoorPromote { sha: String },
    DoorRollback { channel: Channel, target_sha: String, expected_front: Option<String> },
    DoorHold { reason: Option<String>, clear: bool },
    DoorPin { sha: String, reason: String },
    DoorUnpin { sha: String },
    DoorSeatPin { seat: String, target: String, reason: Option<String>, actor: Option<String>, dry_run: bool },
    DoorSeatUnpin { seat: String, actor: Option<String>, dry_run: bool },
    DoorStartRehearsal { channel: Channel, sha: String },
    DoorGc { channel: Channel, dry_run: bool, force: bool, scheduled: bool, #[serde(default)] apply: bool, #[serde(default)] gen5: GcGen5 },
    DoorDrainCalls,
    DoorRestartResidents { units: Vec<String>, live_jobs: Option<usize>, batch_size: Option<usize> },
    DoorHandRollback { channel: Channel, target_sha: String, actor: String, reason: String },
    DoorRollbackHold { channel: Channel, target_sha: Option<String>, reason: Option<String>, expires_at: Option<u64>, clear: bool },
    DoorForkWatch { channel: Channel, forks_per_sec: Option<String> },
    DoorSettingCanaryOpen {
        key: String, old_value_json: String, new_value_json: String, actor: String, reason: String, incarnation: String, release_sha: Option<String>,
    },
    DoorSettingCanaryTick { settings_file: Option<String> },
    DoorSettingCanaryStatus,
    DoorInstallUnits { channel: Channel, sha: String, scope: Option<String>, unit_dir: Option<String> },
    DoorGateUnits { channel: Channel, sha: String, scope: Option<String>, unit_dir: Option<String>, bed: bool },
    DoorInstallLandResident { dest_key: String, repo_dir: String, queue_dir: String, unit_dir: Option<String>, tmpdir: Option<String>, enable_boot: bool },
    DoorBoxWeight { apply: bool, settings_file: Option<String>, unit_dir: Option<String> },
    DoorPointCurrent { channel: Channel, sha: String },
    DoorReadOnly { subcommand: String },
    DoorHooks,
}

/// Whether `door gc` also collects the Gen5 follower's estate (`door::run_gen5_gc`): with no `--channel` the pass
/// covers the production channel and then the Gen5 estate, so the one scheduled timer (`door.gc_argv`) covers both
/// folders; `--channel gen5` collects only the Gen5 estate; an explicit `production` or `staging` only that channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcGen5 {
    #[default]
    Skip,
    Also,
    Only,
}

impl ParsedReleaseCommand {
    /// Whether this command is strictly read-only (safe to omit from the front's attempts memo).
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::FollowStatus
                | Self::NightlyStatus(_)
                | Self::ExportFollowStatus
                | Self::ExportNameCounts { .. }
                | Self::ExportTree { check: true, .. }
                | Self::ExportTree { dry_run: true, .. }
                | Self::DoorStatus { .. }
                | Self::DoorLedger
                | Self::DoorPromotion
                | Self::DoorReadOnly { .. }
                | Self::DoorGc { dry_run: true, .. }
                | Self::DoorForkWatch { .. }
                | Self::DoorSettingCanaryStatus
                | Self::DoorSeatPin { dry_run: true, .. }
                | Self::DoorSeatUnpin { dry_run: true, .. }
                | Self::DoorBoxWeight { apply: false, .. }
        )
    }
}

/// Parse argv after `fab release` (e.g., `["follow", "status"]` or `["nightly", "run", "--trunk", "main"]`).
pub fn parse_release_argv(args: &[String]) -> Result<ParsedReleaseCommand, ReleaseError> {
    let Some(head) = args.first().map(String::as_str) else {
        return Err(ReleaseError::Usage(USAGE.to_owned()));
    };
    match head {
        "follow" => parse_follow(&args[1..]),
        "nightly" => parse_nightly(&args[1..]),
        "export" => {
            if args.get(1).map(String::as_str) == Some("follow") {
                parse_export_follow(&args[2..])
            } else {
                parse_export_tree(&args[1..])
            }
        }
        "door" => parse_door(&args[1..]),
        _ => Err(ReleaseError::Usage(USAGE.to_owned())),
    }
}

fn parse_follow(args: &[String]) -> Result<ParsedReleaseCommand, ReleaseError> {
    let parsed = argv::parse(FOLLOW_GRAMMAR, args)
        .map_err(|err| ReleaseError::Usage(err.to_string()))?;
    let pos: Vec<&str> = parsed.remaining.iter().map(|t| t.text.as_str()).collect();
    let timer = has_flag(&parsed, "--timer");
    let front_down = flag_value(&parsed, "--front-down");
    let break_glass = flag_value(&parsed, "--break-glass");
    let rollback = flag_value(&parsed, "--rollback");

    if let Some(target_sha) = rollback {
        if !pos.is_empty() || timer || front_down.is_some() || break_glass.is_some() {
            return Err(ReleaseError::Usage(
                "usage: fab release follow --rollback SHA --actor NAME --reason TEXT".to_owned(),
            ));
        }
        return Ok(ParsedReleaseCommand::FollowHandRollback {
            target_sha,
            actor: flag_value(&parsed, "--actor").unwrap_or_default(),
            reason: flag_value(&parsed, "--reason").unwrap_or_default(),
        });
    }

    if let Some(sha) = break_glass {
        if !pos.is_empty() || timer || front_down.is_some() {
            return Err(ReleaseError::Usage(
                "usage: fab release follow --break-glass SHA [--reason TEXT] [--actor NAME] [--ttl SECS]"
                    .to_owned(),
            ));
        }
        let ttl_secs = match flag_value(&parsed, "--ttl") {
            Some(raw) => Some(raw.parse::<u64>().map_err(|_| {
                ReleaseError::Usage(format!("invalid --ttl value: {raw}"))
            })?),
            None => None,
        };
        return Ok(ParsedReleaseCommand::FollowBreakGlass(BreakGlassRequest {
            sha,
            actor: flag_value(&parsed, "--actor").unwrap_or_default(),
            reason: flag_value(&parsed, "--reason").unwrap_or_default(),
            ttl_secs,
        }));
    }

    if flag_value(&parsed, "--reason").is_some()
        || flag_value(&parsed, "--actor").is_some()
        || flag_value(&parsed, "--ttl").is_some()
    {
        return Err(ReleaseError::Usage(
            "--reason/--actor/--ttl require --break-glass".to_owned(),
        ));
    }

    match pos.as_slice() {
        [] | ["status"] => {
            if timer || front_down.is_some() {
                return Err(ReleaseError::Usage(
                    "--timer and --front-down require `follow run`".to_owned(),
                ));
            }
            Ok(ParsedReleaseCommand::FollowStatus)
        }
        ["run"] => Ok(ParsedReleaseCommand::FollowRun { timer, front_down }),
        _ => Err(ReleaseError::Usage(USAGE.to_owned())),
    }
}

fn parse_nightly(args: &[String]) -> Result<ParsedReleaseCommand, ReleaseError> {
    let parsed = argv::parse(NIGHTLY_GRAMMAR, args)
        .map_err(|err| ReleaseError::Usage(err.to_string()))?;
    let pos: Vec<&str> = parsed.remaining.iter().map(|t| t.text.as_str()).collect();
    let install_timer = has_flag(&parsed, "--install-timer");
    let host = flag_value(&parsed, "--host");

    let opts = NightlyOptions {
        target: flag_value(&parsed, "--target"),
        repo: flag_value(&parsed, "--repo"),
        trunk: flag_value(&parsed, "--trunk"),
        public_url: flag_value(&parsed, "--public"),
        gh_repo: flag_value(&parsed, "--gh-repo"),
        hub_dir: flag_value(&parsed, "--hub-dir"),
        timer: has_flag(&parsed, "--timer"),
        // The internal handler supports dry runs; Gen3 nightly argv does not.
        dry_run: false,
    };

    if install_timer {
        if !pos.is_empty()
            || opts.target.is_some()
            || opts.repo.is_some()
            || opts.trunk.is_some()
            || opts.public_url.is_some()
            || opts.gh_repo.is_some()
            || opts.hub_dir.is_some()
            || opts.timer
        {
            return Err(ReleaseError::Usage(
                "usage: fab release nightly --install-timer [--host HOST]".to_owned(),
            ));
        }
        return Ok(ParsedReleaseCommand::NightlyInstallTimer { host });
    }

    if host.is_some() {
        return Err(ReleaseError::Usage(
            "--host is only valid with --install-timer".to_owned(),
        ));
    }

    match pos.as_slice() {
        [] | ["status"] => {
            if opts.hub_dir.is_some() || opts.timer {
                return Err(ReleaseError::Usage(
                    "--hub-dir/--timer are only valid with `nightly run`".to_owned(),
                ));
            }
            Ok(ParsedReleaseCommand::NightlyStatus(opts))
        }
        ["run"] => Ok(ParsedReleaseCommand::NightlyRun(opts)),
        _ => Err(ReleaseError::Usage(USAGE.to_owned())),
    }
}

fn parse_export_follow(args: &[String]) -> Result<ParsedReleaseCommand, ReleaseError> {
    let parsed = argv::parse(EXPORT_FOLLOW_GRAMMAR, args)
        .map_err(|err| ReleaseError::Usage(err.to_string()))?;
    let pos: Vec<&str> = parsed.remaining.iter().map(|t| t.text.as_str()).collect();
    let timer = has_flag(&parsed, "--timer");
    let dry_run = has_flag(&parsed, "--dry-run");
    let force = has_flag(&parsed, "--force");
    let public_cut = has_flag(&parsed, "--public-cut");
    let public_repo = flag_value(&parsed, "--repo");
    if public_repo.is_some() && !public_cut {
        return Err(ReleaseError::Usage("export follow --repo is only valid with `run --public-cut`".to_owned()));
    }
    if public_cut && (timer || dry_run || force) {
        return Err(ReleaseError::Usage("--public-cut is a review-only pass that writes receipts; it cannot be combined with --timer, --dry-run, or --force".to_owned()));
    }
    match pos.as_slice() {
        [] | ["status"] => {
            if timer || dry_run || force || public_cut {
                return Err(ReleaseError::Usage(
                    "--timer/--dry-run/--force/--public-cut are only valid with `export follow run`".to_owned(),
                ));
            }
            Ok(ParsedReleaseCommand::ExportFollowStatus)
        }
        ["run"] => Ok(ParsedReleaseCommand::ExportFollowRun { timer, dry_run, force, public_cut, public_repo }),
        _ => Err(ReleaseError::Usage(USAGE.to_owned())),
    }
}

fn parse_export_tree(args: &[String]) -> Result<ParsedReleaseCommand, ReleaseError> {
    let parsed = argv::parse(EXPORT_TREE_GRAMMAR, args)
        .map_err(|err| ReleaseError::Usage(err.to_string()))?;
    let pos: Vec<&str> = parsed.remaining.iter().map(|t| t.text.as_str()).collect();
    let [sha] = pos.as_slice() else {
        return Err(ReleaseError::Usage(
            "usage: fab release export <sha> [--repo PATH] [--to BARE_REPO] [--check [--onto MAIN | --all-tracked] | --dry-run] [--names-file PATH] [--needles-file PATH] [--pull TEXT] [--json]".to_owned(),
        ));
    };
    let check = has_flag(&parsed, "--check");
    let dry_run = has_flag(&parsed, "--dry-run");
    let to = flag_value(&parsed, "--to");
    let onto = flag_value(&parsed, "--onto");
    if has_flag(&parsed, "--all-tracked") {
        if !check || dry_run || to.is_some() || onto.is_some()
            || flag_value(&parsed, "--pull").is_some() || flag_value(&parsed, "--needles-file").is_some()
        {
            return Err(ReleaseError::Usage("--all-tracked goes with --check alone".to_owned()));
        }
        let names_file = flag_value(&parsed, "--names-file").filter(|p| !p.is_empty())
            .ok_or_else(|| ReleaseError::Usage("--all-tracked requires --names-file PATH".to_owned()))?;
        return Ok(ParsedReleaseCommand::ExportNameCounts {
            sha: (*sha).to_owned(), repo: flag_value(&parsed, "--repo"), names_file,
        });
    }
    if onto.is_some() && (!check || dry_run || to.is_some()) {
        return Err(ReleaseError::Usage("--onto MAIN goes with --check alone".to_owned()));
    }
    if to.is_none() && !check && !dry_run {
        return Err(ReleaseError::Usage(
            "export requires --to <local-bare-repo>, --check, or --dry-run".to_owned(),
        ));
    }
    Ok(ParsedReleaseCommand::ExportTree {
        sha: (*sha).to_owned(),
        repo: flag_value(&parsed, "--repo"),
        to,
        check,
        dry_run,
        names_file: flag_value(&parsed, "--names-file"),
        needles_file: flag_value(&parsed, "--needles-file"),
        pull_label: flag_value(&parsed, "--pull"),
        onto,
    })
}

fn parse_door(args: &[String]) -> Result<ParsedReleaseCommand, ReleaseError> {
    let parsed = argv::parse(DOOR_GRAMMAR, args)
        .map_err(|err| ReleaseError::Usage(err.to_string()))?;
    let pos: Vec<&str> = parsed.remaining.iter().map(|t| t.text.as_str()).collect();
    let Some((&sub, rest)) = pos.split_first() else {
        return Err(ReleaseError::Usage(
            "usage: fab release door <subcommand> [options]".to_owned(),
        ));
    };
    let explicit_channel = flag_value(&parsed, "--channel");
    let gc_gen5 = match (sub, explicit_channel.as_deref()) {
        ("gc", Some("gen5")) => GcGen5::Only,
        ("gc", None) => GcGen5::Also,
        _ => GcGen5::Skip,
    };
    let channel = parse_channel(explicit_channel.as_deref().filter(|_| gc_gen5 != GcGen5::Only))?;

    match sub {
        "status" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorStatus { channel: explicit_channel.as_deref().map(|_| channel) }),
        "mint" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door mint [--channel prod|staging] --source DIR <sha>".to_owned()));
            };
            let source_dir = flag_value(&parsed, "--source").ok_or_else(|| ReleaseError::Usage("mint requires --source DIR".to_owned()))?;
            Ok(ParsedReleaseCommand::DoorMint { channel, source_dir, sha: (*sha).to_owned() })
        }
        "ledger" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorLedger),
        "promotion" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorPromotion),
        "deploy" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door deploy [--channel prod|staging] [--source DIR] [--no-restart] <sha>".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorDeploy { channel, sha: (*sha).to_owned(), source_dir: flag_value(&parsed, "--source") })
        }
        "hotfix" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage(
                    "usage: fab release door hotfix [--channel prod|staging] --reason TEXT <sha>"
                        .to_owned(),
                ));
            };
            let reason = flag_value(&parsed, "--reason").ok_or_else(|| {
                ReleaseError::Usage("hotfix requires --reason TEXT".to_owned())
            })?;
            Ok(ParsedReleaseCommand::DoorHotfix {
                channel,
                sha: (*sha).to_owned(),
                reason,
            })
        }
        "promote" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage(
                    "usage: fab release door promote <sha>".to_owned(),
                ));
            };
            Ok(ParsedReleaseCommand::DoorPromote {
                sha: (*sha).to_owned(),
            })
        }
        "rollback" => {
            let target_sha = match (flag_value(&parsed, "--to"), rest) {
                (Some(to), []) => to,
                (None, [sha]) => (*sha).to_owned(),
                _ => return Err(ReleaseError::Usage("usage: fab release door rollback [--channel prod|staging] [--expected-front SHA] [--no-restart] [--to SHA | <sha>]".to_owned())),
            };
            Ok(ParsedReleaseCommand::DoorRollback { channel, target_sha, expected_front: flag_value(&parsed, "--expected-front") })
        }
        "hold" => {
            let clear = has_flag(&parsed, "--clear");
            let reason = flag_value(&parsed, "--reason").or_else(|| {
                (!rest.is_empty()).then(|| rest.join(" "))
            });
            Ok(ParsedReleaseCommand::DoorHold { reason, clear })
        }
        "pin" => match rest {
            [sha] => {
                let reason = flag_value(&parsed, "--reason").ok_or_else(|| {
                    ReleaseError::Usage("pin requires --reason TEXT".to_owned())
                })?;
                Ok(ParsedReleaseCommand::DoorPin {
                    sha: (*sha).to_owned(),
                    reason,
                })
            }
            [sha, reason @ ..] if !reason.is_empty() => Ok(ParsedReleaseCommand::DoorPin {
                sha: (*sha).to_owned(),
                reason: reason.join(" "),
            }),
            _ => Err(ReleaseError::Usage(
                "usage: fab release door pin <sha> --reason TEXT".to_owned(),
            )),
        },
        "unpin" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage(
                    "usage: fab release door unpin <sha>".to_owned(),
                ));
            };
            Ok(ParsedReleaseCommand::DoorUnpin {
                sha: (*sha).to_owned(),
            })
        }
        "seat-pin" | "seat-unpin" if explicit_channel.is_some() => Err(ReleaseError::Usage(format!(
            "{sub} takes no --channel: a seat pin names its release, never a channel"
        ))),
        "seat-pin" => {
            let usage = "usage: fab release door seat-pin <seat> --target <sha> [--reason TEXT] [--actor NAME] [--dry-run]";
            let [seat] = rest else { return Err(ReleaseError::Usage(usage.to_owned())) };
            let target = flag_value(&parsed, "--target").ok_or_else(|| ReleaseError::Usage(usage.to_owned()))?;
            Ok(ParsedReleaseCommand::DoorSeatPin {
                seat: (*seat).to_owned(),
                target,
                reason: flag_value(&parsed, "--reason"),
                actor: flag_value(&parsed, "--actor"),
                dry_run: has_flag(&parsed, "--dry-run"),
            })
        }
        "seat-unpin" => {
            let [seat] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door seat-unpin <seat> [--actor NAME] [--dry-run]".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorSeatUnpin {
                seat: (*seat).to_owned(),
                actor: flag_value(&parsed, "--actor"),
                dry_run: has_flag(&parsed, "--dry-run"),
            })
        }
        "start-rehearsal" => {
            let sha = flag_value(&parsed, "--rehearsal")
                .or_else(|| flag_value(&parsed, "--release"))
                .or_else(|| (rest.len() == 1).then(|| rest[0].to_owned()))
                .ok_or_else(|| {
                    ReleaseError::Usage(
                        "usage: fab release door start-rehearsal [--channel prod|staging] [--rehearsal SHA | --release SHA | SHA]"
                            .to_owned(),
                    )
                })?;
            Ok(ParsedReleaseCommand::DoorStartRehearsal { channel, sha })
        }
        "gc" if rest.is_empty() => {
            let dry_run = has_flag(&parsed, "--dry-run");
            let apply = has_flag(&parsed, "--apply");
            if dry_run && apply {
                return Err(ReleaseError::Usage("--dry-run and --apply disagree".to_owned()));
            }
            Ok(ParsedReleaseCommand::DoorGc {
                channel,
                dry_run,
                force: has_flag(&parsed, "--force"),
                scheduled: has_flag(&parsed, "--scheduled"),
                apply,
                gen5: gc_gen5,
            })
        }
        "drain-calls" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorDrainCalls),
        "restart-residents" => Ok(ParsedReleaseCommand::DoorRestartResidents {
            units: rest.iter().map(|u| (*u).to_owned()).collect(),
            live_jobs: parse_opt_flag::<usize>(&parsed, "--live-jobs")?,
            batch_size: parse_opt_flag::<usize>(&parsed, "--batch-size")?,
        }),
        "hand-rollback" => {
            let [target_sha] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door hand-rollback [--channel prod|staging] --actor NAME --reason TEXT <sha>".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorHandRollback {
                channel,
                target_sha: (*target_sha).to_owned(),
                actor: flag_value(&parsed, "--actor").unwrap_or_default(),
                reason: flag_value(&parsed, "--reason").unwrap_or_default(),
            })
        }
        "rollback-hold" => Ok(ParsedReleaseCommand::DoorRollbackHold {
            channel,
            target_sha: flag_value(&parsed, "--release").or_else(|| (rest.len() == 1).then(|| rest[0].to_owned())),
            reason: flag_value(&parsed, "--reason"),
            expires_at: parse_opt_flag::<u64>(&parsed, "--until")?,
            clear: has_flag(&parsed, "--clear"),
        }),
        "fork-watch" if rest.is_empty() => {
            let forks_per_sec = match flag_value(&parsed, "--forks-per-sec") {
                Some(raw) => match raw.parse::<f64>() {
                    Ok(v) if v.is_finite() && v >= 0.0 => Some(raw),
                    _ => return Err(ReleaseError::Usage(format!("invalid --forks-per-sec value: {raw}"))),
                },
                None => None,
            };
            Ok(ParsedReleaseCommand::DoorForkWatch { channel, forks_per_sec })
        }
        "setting-canary-open" if rest.is_empty() => {
            let req_flag = |f| flag_value(&parsed, f).ok_or_else(|| ReleaseError::Usage(format!("setting-canary-open requires {f}")));
            let (key, old_value_json, new_value_json) = (req_flag("--key")?, req_flag("--old-value")?, req_flag("--new-value")?);
            let _: serde_json::Value = serde_json::from_str(&old_value_json).map_err(|e| ReleaseError::Usage(format!("invalid --old-value JSON: {e}")))?;
            let _: serde_json::Value = serde_json::from_str(&new_value_json).map_err(|e| ReleaseError::Usage(format!("invalid --new-value JSON: {e}")))?;
            Ok(ParsedReleaseCommand::DoorSettingCanaryOpen {
                key, old_value_json, new_value_json,
                actor: flag_value(&parsed, "--actor").unwrap_or_default(),
                reason: flag_value(&parsed, "--reason").unwrap_or_default(),
                incarnation: flag_value(&parsed, "--incarnation").unwrap_or_default(),
                release_sha: flag_value(&parsed, "--release"),
            })
        }
        "setting-canary-tick" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorSettingCanaryTick { settings_file: flag_value(&parsed, "--settings-file") }),
        "setting-canary-status" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorSettingCanaryStatus),
        "install-units" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door install-units [--channel prod|staging] [--scope SLUG] [--unit-dir DIR] <sha>".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorInstallUnits { channel, sha: (*sha).to_owned(), scope: flag_value(&parsed, "--scope"), unit_dir: flag_value(&parsed, "--unit-dir") })
        }
        "gate-units" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door gate-units [--channel prod|staging] [--scope SLUG] [--unit-dir DIR] [--bed] <sha>".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorGateUnits { channel, sha: (*sha).to_owned(), scope: flag_value(&parsed, "--scope"), unit_dir: flag_value(&parsed, "--unit-dir"), bed: has_flag(&parsed, "--bed") })
        }
        "install-land-resident" if rest.is_empty() => {
            let Some(dest_key) = flag_value(&parsed, "--dest-key") else {
                return Err(ReleaseError::Usage("usage: fab release door install-land-resident --dest-key DEST --repo-dir DIR --queue-dir DIR [--unit-dir DIR] [--tmpdir DIR] [--no-enable]".to_owned()));
            };
            let Some(repo_dir) = flag_value(&parsed, "--repo-dir") else {
                return Err(ReleaseError::Usage("usage: fab release door install-land-resident --dest-key DEST --repo-dir DIR --queue-dir DIR [--unit-dir DIR] [--tmpdir DIR] [--no-enable]".to_owned()));
            };
            let Some(queue_dir) = flag_value(&parsed, "--queue-dir") else {
                return Err(ReleaseError::Usage("usage: fab release door install-land-resident --dest-key DEST --repo-dir DIR --queue-dir DIR [--unit-dir DIR] [--tmpdir DIR] [--no-enable]".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorInstallLandResident {
                dest_key, repo_dir, queue_dir,
                unit_dir: flag_value(&parsed, "--unit-dir"),
                tmpdir: flag_value(&parsed, "--tmpdir"),
                enable_boot: !has_flag(&parsed, "--no-enable"),
            })
        }
        "box-weight" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorBoxWeight {
            apply: has_flag(&parsed, "--apply"),
            settings_file: flag_value(&parsed, "--fleet-settings").or_else(|| flag_value(&parsed, "--settings-file")),
            unit_dir: flag_value(&parsed, "--unit-dir"),
        }),
        "point-current" => {
            let [sha] = rest else {
                return Err(ReleaseError::Usage("usage: fab release door point-current [--channel prod|staging] <sha>".to_owned()));
            };
            Ok(ParsedReleaseCommand::DoorPointCurrent { channel, sha: (*sha).to_owned() })
        }
        "seats" | "claude-changes" | "duties" | "host-files" | "native-route-plan"
            if rest.is_empty() =>
        {
            Ok(ParsedReleaseCommand::DoorReadOnly {
                subcommand: sub.to_owned(),
            })
        }
        "hooks" if rest.is_empty() => Ok(ParsedReleaseCommand::DoorHooks),
        _ => Err(ReleaseError::Usage(format!(
            "unknown door subcommand or invalid arguments: {sub}"
        ))),
    }
}

fn parse_channel(raw: Option<&str>) -> Result<Channel, ReleaseError> {
    match raw {
        None | Some("production") | Some("prod") => Ok(Channel::Prod),
        Some("staging") => Ok(Channel::Staging),
        Some(other) => Err(ReleaseError::Usage(format!(
            "invalid --channel {other:?}: expected production or staging"
        ))),
    }
}

fn has_flag(parsed: &Parsed, name: &str) -> bool {
    parsed.effective(name).next().is_some()
}

fn parse_opt_flag<T: std::str::FromStr>(parsed: &Parsed, name: &str) -> Result<Option<T>, ReleaseError> {
    flag_value(parsed, name)
        .map(|raw| raw.parse::<T>().map_err(|_| ReleaseError::Usage(format!("invalid {name} value: {raw}"))))
        .transpose()
}

fn flag_value(parsed: &Parsed, name: &str) -> Option<String> {
    parsed
        .effective(name)
        .next()
        .and_then(|m| m.value.as_ref())
        .map(|t| t.text.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn export_all_tracked_is_an_explicit_read_only_inventory() {
        let mut words = args(&["export", "HEAD", "--all-tracked"]);
        assert!(parse_release_argv(&words).is_err());
        words.push("--check".into());
        assert!(parse_release_argv(&words).is_err());
        words.extend(args(&["--names-file", "fixture.json"]));
        let cmd = parse_release_argv(&words).unwrap();
        assert!(cmd.is_read_only() && matches!(cmd, ParsedReleaseCommand::ExportNameCounts { .. }));
        for extra in [&["--to", "target"][..], &["--onto", "main"], &["--dry-run"], &["--pull", "label"],
                      &["--needles-file", "other"], &["--all-tracked"]] {
            let mut bad = words.clone();
            bad.extend(args(extra));
            assert!(parse_release_argv(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn export_onto_requires_check_alone() {
        let ok = parse_release_argv(&args(&["export", "HEAD", "--check", "--onto", "main"]))
            .expect("--check --onto is valid");
        assert!(matches!(
            ok,
            ParsedReleaseCommand::ExportTree { check: true, dry_run: false, to: None, onto: Some(ref m), .. } if m == "main"
        ));
        for bad in [
            &["export", "HEAD", "--check", "--onto", "main", "--dry-run"][..],
            &["export", "HEAD", "--check", "--onto", "main", "--to", "/tmp/out.git"][..],
            &["export", "HEAD", "--onto", "main"][..],
            &["export", "HEAD", "--dry-run", "--onto", "main"][..],
        ] {
            let err = parse_release_argv(&args(bad)).expect_err("must reject --onto outside --check alone");
            assert!(matches!(err, ReleaseError::Usage(ref msg) if msg == "--onto MAIN goes with --check alone"), "{bad:?} -> {err:?}");
        }
    }
}
