//! Front-side handler for `fleet seat lead-handoff`, bridging duty 2 (`fleetd-seats`) to duty 11 (`fleetd-store`).

use fleetd_infra::duty::CliAnswer;
use fleetd_store::settings::products_write::{LeadHandoffEntry, LeadHandoffOpts, LeadHandoffReport};
use fleetd_store::settings::val;
use fleetd_store::SettingsDuty;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

const USAGE: &str = "usage: fleet seat lead-handoff <seat> --until <when> [--because TEXT] [--dry-run] [--json]\n       fleet seat lead-handoff --end [--because TEXT] [--dry-run] [--json]";

pub fn seat_lead_handoff(
    settings: &Arc<SettingsDuty>,
    caps: &BTreeSet<String>,
    actor: &str,
    args: &[String],
    check_target: &dyn Fn(&str) -> Result<(), String>,
) -> CliAnswer {
    if args.is_empty() || args.iter().any(|w| w == "--help" || w == "-h") {
        return CliAnswer::out(0, USAGE.lines().map(str::to_owned).collect());
    }

    let mut seat: Option<String> = None;
    let mut until: Option<String> = None;
    let mut because = String::new();
    let mut end = false;
    let mut dry_run = false;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--end" => {
                end = true;
                i += 1;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                as_json = true;
                i += 1;
            }
            "--until" => {
                let Some(v) = args.get(i + 1) else {
                    return CliAnswer::refuse(2, "fleet seat lead-handoff: --until needs a value".into());
                };
                if until.replace(v.clone()).is_some() {
                    return CliAnswer::refuse(2, "fleet seat lead-handoff: --until may be given only once".into());
                }
                i += 2;
            }
            "--because" => {
                let Some(v) = args.get(i + 1) else {
                    return CliAnswer::refuse(2, "fleet seat lead-handoff: --because needs a value".into());
                };
                because = v.clone();
                i += 2;
            }
            _ if arg.starts_with("--until=") => {
                let v = arg.trim_start_matches("--until=").to_owned();
                if until.replace(v).is_some() {
                    return CliAnswer::refuse(2, "fleet seat lead-handoff: --until may be given only once".into());
                }
                i += 1;
            }
            _ if arg.starts_with("--because=") => {
                because = arg.trim_start_matches("--because=").to_owned();
                i += 1;
            }
            _ if arg.starts_with('-') => {
                return CliAnswer::refuse(2, format!("fleet seat lead-handoff: unknown flag {arg}\n{USAGE}"));
            }
            _ => {
                if seat.replace(arg.to_owned()).is_some() {
                    return CliAnswer::refuse(2, format!("fleet seat lead-handoff: expected one seat name\n{USAGE}"));
                }
                i += 1;
            }
        }
    }

    let opts = LeadHandoffOpts { caps, actor, because: &because, dry_run };
    let report = if end {
        if seat.is_some() || until.is_some() {
            return CliAnswer::refuse(2, format!("fleet seat lead-handoff: --end takes no seat or --until\n{USAGE}"));
        }
        settings.lead_handoff_end(&opts)
    } else {
        let Some(target) = seat else {
            return CliAnswer::refuse(2, format!("fleet seat lead-handoff: missing target seat\n{USAGE}"));
        };
        let Some(when) = until else {
            return CliAnswer::refuse(2, format!("fleet seat lead-handoff: --until WHEN is required\n{USAGE}"));
        };
        settings.lead_handoff(&target, &when, &opts, check_target)
    };

    match report {
        Ok(rep) => format_report(&rep, as_json),
        Err(why) => CliAnswer::refuse(1, format!("fleet seat lead-handoff: refused - {why}")),
    }
}

fn entry_json(e: &LeadHandoffEntry) -> Value {
    json!({
        "product": e.product,
        "key": e.key,
        "before": e.before.as_ref().map(val::to_serde).unwrap_or(Value::Null),
        "after": e.after.as_ref().map(val::to_serde).unwrap_or(Value::Null),
        "prior_present": e.prior_present,
    })
}

fn value_label(v: Option<&val::Value>) -> String {
    v.map_or_else(|| "absent (default)".to_owned(), val::dumps_compact)
}

fn format_report(rep: &LeadHandoffReport, as_json: bool) -> CliAnswer {
    if as_json {
        let doc = json!({
            "action": rep.action,
            "seat": rep.seat,
            "until": rep.until,
            "dry_run": rep.dry_run,
            "entries": rep.entries.iter().map(entry_json).collect::<Vec<_>>(),
        });
        let pretty = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into());
        return CliAnswer::out(0, pretty.lines().map(str::to_owned).collect());
    }

    let dry_tag = if rep.dry_run { " (dry-run)" } else { "" };
    let mut lines = Vec::with_capacity(rep.entries.len() + 1);
    if rep.action == "end" {
        if rep.entries.is_empty() {
            lines.push(format!("fleet seat lead-handoff --end{dry_tag}: no active lead hand-off to end"));
        } else {
            let verb = if rep.dry_run { "would revert" } else { "reverted" };
            lines.push(format!("fleet seat lead-handoff --end{dry_tag}: {verb} {} lead setting(s)", rep.entries.len()));
            for e in &rep.entries {
                lines.push(format!(
                    "  {}:{} {} -> {}",
                    e.product,
                    e.key,
                    value_label(e.before.as_ref()),
                    value_label(e.after.as_ref())
                ));
            }
        }
    } else {
        let seat = rep.seat.as_deref().unwrap_or("?");
        let until = rep.until.as_deref().unwrap_or("?");
        let verb = if rep.dry_run { "would move" } else { "moved" };
        lines.push(format!(
            "fleet seat lead-handoff{dry_tag}: {verb} {} lead setting(s) to {seat} until {until}",
            rep.entries.len()
        ));
        for e in &rep.entries {
            lines.push(format!(
                "  {}:{} {} -> {}",
                e.product,
                e.key,
                value_label(e.before.as_ref()),
                value_label(e.after.as_ref())
            ));
        }
    }
    CliAnswer::out(0, lines)
}
