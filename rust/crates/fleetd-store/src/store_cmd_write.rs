
use crate::events::receipts;
use crate::store_cmd_argv::{header_end, project_flag, split_pipe, ParsedArgs};
use fleetd_infra::guardmodes::{self, TurnedDown};
use fleetd_infra::shell::quote;
use crate::store_cmd_read::{decorated, find_typed, merge_csv, writable};
use crate::store_retag::kw_list;
use crate::store_model::{
    cells, load_all_rows, lock_dir, parse_entry, publish_entry, read_host_generic_words,
    slug, unfuse_keywords, write_entry_cas, Fence, Generic, StoreEntry,
    STATUS_CANDIDATE, STATUS_DELETE_ELIGIBLE, STATUS_LIVE, STATUS_PROVISIONAL, STATUS_RETIRED,
    STATUS_RETRACTED,
};
use crate::store_resolve;
use crate::store_settings::{self, PremiseWarrantMode, RetractPermission};
use crate::store_verbs::{self, Capture};
use crate::time;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

const RETEST: &str = "  now RETEST: replay the incident's own calls in order (fleet store resolve --act '<command or PreToolUse JSON>') and name how many steps before the deciding act the rule arrives; then fleet store resolve \"<words>\" with a must-MISS control from ordinary traffic";

/// The closing line of every add refusal that names next steps: whatever a caller's tail keeps, it reads that the
/// add was refused and its --fires/--quiet cases were never replayed.
const NOTHING_WRITTEN: &str = "fleet store add: REFUSED, nothing was written (no --fires/--quiet case was replayed)";

const NOTHING_ADDED: &str = "fleet store add: nothing was written: it takes a type, then an id | a statement\n";
const ADD_USAGE: &str = "\
usage: fleet store add <type> <id> | <statement> [| ...] [--source S] [--seen-on <prog>@<ver>] [--about S] [--proof CMD] [--rationale <text...>] [--candidate] [--pin] [--supersedes <id>]... [--fires <case>]... [--quiet <case>]... [--until <UTC instant|NNh|NNd>]
  prior: <id> | <statement> [| conf [| keywords [| domain]]]
  premise: <id> | <statement> [| keywords [| domain]]
  lexicon: <term> | <definition> [| kind [| keywords [| domain]]]
  heuristic: <id> | <move> [| trigger-csv [| domain]]
  reference: <id> | <summary> [| url [| keywords [| domain]]]
  --pin: mint it already in the pinned lane (load_class=always, pin:true) so every seat sees it at start — the one-step form the memory guard names for filing a base rule
  --seen-on: foreign program version(s) this rule was seen on (`claude-code@2.1.358`, comma-separated); surfaces when `upgrades.dependencies` observes a newer version
  --about: short subject or scope label this entry is about (single line)
  --proof: command that verifies this entry (single line). When a landed commit changes an --about path: file, the land meter runs it only if it is cargo test, go test, or fab test -- one of those; a rule not the owner's whose test runs and fails is retired
  --supersedes: atomically supersede an existing entry at write time (marks old delete_eligible with replaced_by and links supersedes on the new entry; deferred until confirm for --candidate)
  --until: the entry stops resolving at that time by itself (2026-12-31T08:00:00Z, or NNs/NNm/NNh/NNd from now)
  --project: a registered project only; omit it to write to the fleet-global root every seat reads (`root=fleet-global` is that root's label, not a project)
";

fn arity_for(etype: &str) -> Option<(usize, &'static str)> {
    match etype {
        "prior" => Some((5, "prior: <id> | <statement> [| conf [| keywords [| domain]]]")),
        "premise" => Some((4, "premise: <id> | <statement> [| keywords [| domain]]")),
        "lexicon" => Some((
            5,
            "lexicon: <term> | <definition> [| kind [| keywords [| domain]]]",
        )),
        "heuristic" => Some((4, "heuristic: <id> | <move> [| trigger-csv [| domain]]")),
        "reference" => Some((
            5,
            "reference: <id> | <summary> [| url [| keywords [| domain]]]",
        )),
        _ => None,
    }
}

#[derive(Default)]
struct AddOpts {
    kept: Vec<String>,
    source: Option<String>,
    seen_on: Option<String>,
    about: Option<String>,
    proof: Option<String>,
    rationale: String,
    candidate: bool,
    force_new: bool,
    pin: bool,
    supersedes: Vec<String>,
    fires: Vec<String>,
    quiet: Vec<String>,
    until: Option<String>,
}

fn parse_add_args(tail: &[&str]) -> Result<AddOpts, String> {
    let mut out = AddOpts::default();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i];
        match tok {
            "--supersedes" => {
                let Some(&val) = tail.get(i + 1) else {
                    return Err("--supersedes needs an entry id".to_string());
                };
                if val.starts_with("--") {
                    return Err(format!("--supersedes needs an entry id before {val}"));
                }
                let mut added = 0usize;
                for part in val.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        out.supersedes.push(trimmed.to_string());
                        added += 1;
                    }
                }
                if added == 0 {
                    return Err("--supersedes needs an entry id".to_string());
                }
                i += 2;
            }
            "--fires" | "--quiet" => {
                let next = tail.get(i + 1).copied().unwrap_or("");
                if next.trim().is_empty() {
                    return Err(format!("{tok} needs a case (incident text or act JSON)"));
                }
                if next.starts_with("--") {
                    return Err(format!("{tok} needs a case before {next}"));
                }
                if tok == "--fires" {
                    out.fires.push(next.to_string());
                } else {
                    out.quiet.push(next.to_string());
                }
                i += 2;
            }
            "--candidate" | "--force-new" | "--pin" => {
                if !seen.insert(tok) {
                    return Err(format!("{tok} may appear only once"));
                }
                if tok == "--candidate" {
                    out.candidate = true;
                } else if tok == "--force-new" {
                    out.force_new = true;
                } else {
                    out.pin = true;
                }
                i += 1;
            }
            "--source" | "--until" | "--seen-on" | "--about" | "--proof" => {
                if !seen.insert(tok) {
                    return Err(format!("{tok} may appear only once"));
                }
                let Some(&val) = tail.get(i + 1) else {
                    return Err(format!("{tok} needs a value"));
                };
                if val.starts_with("--") {
                    return Err(format!("{tok} needs a value before {val}"));
                }
                if matches!(tok, "--about" | "--proof") {
                    let norm = crate::store_model::normalize_single_line(tok, val)?;
                    if norm.is_empty() {
                        return Err(format!("{tok} needs a value"));
                    }
                    if tok == "--about" {
                        out.about = Some(norm);
                    } else {
                        out.proof = Some(norm);
                    }
                    i += 2;
                    continue;
                }
                if val.trim().is_empty() {
                    return Err(format!("{tok} needs a value"));
                }
                if tok == "--source" {
                    out.source = Some(val.to_string());
                } else if tok == "--seen-on" {
                    out.seen_on = Some(val.to_string());
                } else {
                    out.until = Some(val.to_string());
                }
                i += 2;
            }
            "--rationale" => {
                if !seen.insert(tok) {
                    return Err(format!("{tok} may appear only once"));
                }
                let mut words = Vec::new();
                i += 1;
                while i < tail.len()
                    && !matches!(
                        tail[i],
                        "--source"
                            | "--seen-on"
                            | "--about"
                            | "--proof"
                            | "--rationale"
                            | "--candidate"
                            | "--force-new"
                            | "--pin"
                            | "--supersedes"
                            | "--fires"
                            | "--quiet"
                            | "--until"
                    )
                {
                    if tail[i].starts_with("--") {
                        return Err(format!("unknown store add option {}", tail[i]));
                    }
                    words.push(tail[i]);
                    i += 1;
                }
                let value = words.join(" ").trim().to_string();
                if value.is_empty() {
                    let before = tail
                        .get(i)
                        .map(|t| format!(" before {t}"))
                        .unwrap_or_default();
                    return Err(format!("{tok} needs text{before}"));
                }
                out.rationale = value;
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown store add option {other}"));
            }
            other => {
                out.kept.push(other.to_string());
                i += 1;
            }
        }
    }
    Ok(out)
}

fn parse_until(raw: &str, now: f64, zone: &fleetd_infra::time::Zone) -> Result<String, String> {
    let s = raw.trim();
    if let Some(ep) = fleetd_infra::settings_until::until_day_end(s, zone) {
        if ep <= now {
            return Err(format!("--until '{s}' is already in the past"));
        }
        return time::iso_utc(ep).ok_or_else(|| format!("invalid --until '{s}'"));
    }
    if let Some(ep) = time::iso_epoch(s) {
        if ep <= now {
            return Err(format!("--until '{s}' is already in the past"));
        }
        return time::iso_utc(ep).ok_or_else(|| format!("invalid --until '{s}'"));
    }
    if s.len() >= 2 {
        let (num, unit) = s.split_at(s.len() - 1);
        if let Ok(n) = num.parse::<f64>() {
            let mult = match unit {
                "s" => Some(1.0),
                "m" => Some(60.0),
                "h" => Some(3600.0),
                "d" => Some(86400.0),
                _ => None,
            };
            if let Some(m) = mult {
                if n <= 0.0 {
                    return Err(format!("--until '{s}' must be positive"));
                }
                return time::iso_utc(now + n * m)
                    .ok_or_else(|| format!("invalid --until '{s}'"));
            }
        }
    }
    Err(format!(
        "invalid --until '{s}': expected UTC instant (YYYY-MM-DDTHH:MM:SSZ) or NNs/NNm/NNh/NNd"
    ))
}

fn target_dir(state_root: &Path, project: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = project.filter(|p| !p.trim().is_empty()) {
        if !crate::store_scope::valid_project(p) {
            return Err(format!("invalid project name {p:?}"));
        }
        let home = state_root
            .parent()
            .ok_or_else(|| "state_root has no parent fleet_home".to_string())?;
        Ok(home.join(p))
    } else {
        Ok(state_root.to_path_buf())
    }
}

fn record_event(state_root: &Path, actor: &str, kind: &str, target: &str, summary: &str, now: f64) {
    receipts::record(state_root, actor, kind, target, summary, now);
}

pub fn dry_check(state_root: &Path, argv: &[String], now: f64) -> Result<(), String> {
    let (cmd, rest) = argv.split_first().ok_or("no verb named")?;
    if !matches!(cmd.as_str(), "demote" | "pin" | "keywords") {
        return Err(format!("no dry check for `fleet store {cmd}`"));
    }
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let ns = crate::store_cmd_argv::parse_argv(cmd, &rest)?;
    if cmd == "keywords" {
        if ns.pos.is_empty() {
            return Err("usage: fleet store keywords <id> --add/--remove/--set CSV".into());
        }
        let types = ns.get("--type").map(|t| vec![t]);
        return writable(state_root, ns.at(0), None, types.as_deref(), now).map(drop);
    }
    tier_reason(cmd, &ns).map_err(|(msg, _)| msg.trim_end().to_string())?;
    writable(state_root, ns.at(0), None, None, now).map(drop)
}

/// `pin`/`demote`'s usage and reason refusals, or the reason they record.
fn tier_reason(cmd: &str, ns: &ParsedArgs) -> Result<String, (String, u8)> {
    if ns.at(0).is_empty() || ns.tail.is_empty() {
        let undo = if cmd == "demote" { " [--undo]" } else { "" };
        return Err((format!("usage: fleet store {cmd} <id>{undo} <reason...>\n"), 2));
    }
    check_flag_tail(cmd, &ns.tail_tokens, &format!("a {cmd} reason"))
}

fn read_entry_text(path: &Path, eid: &str) -> Result<String, String> {
    let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| format!("'{eid}': {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("'{eid}': invalid utf-8: {e}"))
}

fn mutate_found<F>(
    state_root: &Path,
    eid: &str,
    project: Option<&str>,
    types_filter: Option<&[&str]>,
    now: f64,
    f: F,
) -> Result<StoreEntry, String>
where
    F: FnOnce(&mut StoreEntry) -> Result<(), String>,
{
    let (path, root) = writable(state_root, eid, project, types_filter, now)?;
    let dir = path
        .parent()
        .ok_or_else(|| format!("'{eid}' has no parent directory"))?;
    let fence = Fence::of(state_root);
    let _lock = lock_dir(dir, fence).map_err(|e| e.to_string())?;
    let raw = read_entry_text(&path, eid)?;
    let mut entry =
        parse_entry(&path, &raw, &root).ok_or_else(|| format!("'{eid}' no longer parses"))?;
    f(&mut entry)?;
    entry.last_updated = time::iso_utc(now).unwrap_or_default();
    publish_entry(&path, &entry, &root, fence).map_err(|e| e.to_string())?;
    Ok(entry)
}

fn check_flag_tail(label: &str, tokens: &[String], what: &str) -> Result<String, (String, u8)> {
    if tokens.is_empty() {
        return Ok(String::new());
    }
    if tokens[0] == "--" {
        if tokens.len() < 2 {
            return Err((format!("fleet store {label} needs {what} after `--`\n"), 2));
        }
        return Ok(tokens[1..].join(" "));
    }
    let first = tokens[0].as_str();
    let flag_shaped = first
        .strip_prefix("--")
        .or_else(|| first.strip_prefix('-'))
        .and_then(|r| r.chars().next())
        .is_some_and(|c| c.is_ascii_alphabetic());
    if flag_shaped {
        return Err((
            format!(
                "fleet store {label}: '{first}' is not {what} — this verb does not take it, so it would have become the record; put `--` before text that starts with a dash\n"
            ),
            2,
        ));
    }
    Ok(tokens.join(" "))
}

fn ok_out(out: String) -> (String, String, u8) {
    (out, String::new(), 0)
}

fn err_out(rc: u8, err: impl Into<String>) -> (String, String, u8) {
    (String::new(), err.into(), rc)
}

fn verb_err(verb: &str, err: impl std::fmt::Display) -> (String, String, u8) {
    err_out(1, format!("fleet store {verb}: {err}\n"))
}

fn finish_cmd(res: Result<String, (String, String, u8)>) -> (String, String, u8) {
    match res {
        Ok(out) => ok_out(out),
        Err(e) => e,
    }
}

struct WriteCtx<'a> {
    state_root: &'a Path,
    project: Option<&'a str>,
    now: f64,
}

impl WriteCtx<'_> {
    fn mutate<F>(
        &self,
        verb: &str,
        eid: &str,
        ctype: Option<&str>,
        f: F,
    ) -> Result<StoreEntry, (String, String, u8)>
    where
        F: FnOnce(&mut StoreEntry) -> Result<(), String>,
    {
        let types = ctype.map(|t| vec![t]);
        mutate_found(self.state_root, eid, self.project, types.as_deref(), self.now, f)
            .map_err(|e| verb_err(verb, e))
    }
}

pub(crate) fn cmd_add(
    state_root: &Path,
    rest: &[&str],
    project: Option<&str>,
    actor: &str,
    now: f64,
) -> (String, String, u8) {
    if matches!(rest, ["--help"] | ["-h"]) {
        return ok_out(ADD_USAGE.to_string());
    }
    if rest.len() < 2 {
        return err_out(2, format!("{ADD_USAGE}{NOTHING_ADDED}"));
    }
    let etype = rest[0];
    let Some((arity, grammar)) = arity_for(etype) else {
        return err_out(
            2,
            format!("fleet store: unknown type '{etype}' (prior|premise|lexicon|heuristic|reference)\n"),
        );
    };
    let opts = match parse_add_args(&rest[1..]) {
        Ok(o) => o,
        Err(e) => return err_out(2, format!("fleet store add: {e}\n")),
    };
    let valid_until = if let Some(ref raw_u) = opts.until {
        let zone = crate::settings::products::store_product(state_root).owner_zone(project);
        match parse_until(raw_u, now, &zone) {
            Ok(ts) => ts,
            Err(e) => return err_out(2, format!("fleet store add: {e}\n")),
        }
    } else {
        String::new()
    };
    if opts.candidate && etype == "premise" {
        return err_out(
            2,
            "fleet store add: a premise (certainty 1.0) cannot be born a candidate — the certainty rail is human-only. Capture the inference as a belief:\n  fleet store add prior <id> | <statement> [| conf] --candidate\n",
        );
    }
    let parts = match split_pipe(&opts.kept.join(" "), arity, grammar) {
        Ok(p) => p,
        Err(e) => return err_out(2, format!("fleet store add: {e}\n")),
    };
    if parts.len() < 2 || parts[0].is_empty() || parts[1].is_empty() {
        return err_out(2, format!("{ADD_USAGE}{NOTHING_ADDED}"));
    }
    let eid = parts[0].as_str();
    let statement = parts[1].as_str();
    let canonical_type = if etype == "premise" { "prior" } else { etype };

    if etype == "reference" && parts.len() > 2 {
        let u = parts[2].trim();
        if !u.is_empty()
            && !u.contains("://")
            && !u.starts_with('/')
            && !u.starts_with('~')
            && !u.starts_with("./")
            && (u.contains(',') || u.chars().any(char::is_whitespace))
        {
            let short: String = u.chars().take(80).collect();
            return err_out(
                2,
                format!(
                    "fleet store add: reference field 3 is the URL, and it reads '{short}' — a keywords CSV, not a url. The field layout differs per type: {grammar}. Leave the url empty and put the keywords in field 4: `<id> | <summary> |  | <keywords,csv>`.\n"
                ),
            );
        }
    }

    let ts = time::iso_utc(now).unwrap_or_default();
    let pflag = project_flag(project);

    // Supersede-not-duplicate guard for LIVE entries
    let mut existing_on_disk = false;
    if matches!(etype, "prior" | "premise" | "heuristic" | "reference") {
        if let Some(cur) = find_typed(state_root, eid, project, Some(&[canonical_type]), now) {
            existing_on_disk = true;
            if cur.status == STATUS_LIVE {
                let mut err = format!(
                    "fleet store add: '{eid}' is already LIVE [{canonical_type} {}] — refusing to overwrite (supersede-not-duplicate law)\n",
                    cur.source_root
                );
                let _ = writeln!(err, "  correct it in place:    fleet store revise {eid} <corrected statement...>{pflag}");
                let _ = writeln!(err, "                          (goes live at once; undo: fleet store revise {eid} --undo{pflag})");
                if canonical_type == "prior" {
                    let _ = writeln!(err, "  update its confidence:  fleet store evidence {ts} {eid} <delta> <reason...>{pflag}");
                }
                let _ = writeln!(err, "  or replace it:          fleet store add {etype} <new-id> | <statement...> --supersedes {eid}{pflag}");
                let _ = writeln!(err, "                          (or two-step: fleet store supersede {ts} {eid} <new-id> [reason...]{pflag})");
                let _ = writeln!(err, "{NOTHING_WRITTEN}");
                return err_out(1, err);
            }
        }
    }
    if etype == "lexicon" && opts.candidate {
        if let Some(cur) = find_typed(state_root, eid, project, Some(&["lexicon"]), now) {
            if cur.status == STATUS_LIVE {
                return err_out(
                    1,
                    format!(
                        "fleet store add: term '{eid}' is already LIVE [lexicon {}] — refusing the candidate add (capture never de-canonizes a confirmed term)\n  redefine it live:  fleet store add lexicon {eid} | <definition...>{pflag}\n  or capture the new sense under a distinct term id\n{NOTHING_WRITTEN}\n",
                        cur.source_root
                    ),
                );
            }
        }
    }

    // Validate --supersedes targets upfront (fail closed before writing anything).
    let new_slug = slug(eid);
    let mut sup_targets: Vec<StoreEntry> = Vec::new();
    let mut sup_seen: HashSet<(String, String)> = HashSet::new();
    for raw_target in &opts.supersedes {
        let Some(found) = find_typed(state_root, raw_target, project, None, now) else {
            return err_out(
                1,
                format!(
                    "fleet store add: --supersedes target '{raw_target}' not found\n{NOTHING_WRITTEN}\n"
                ),
            );
        };
        if found.entry_type == canonical_type && found.slug == new_slug {
            return err_out(
                2,
                format!(
                    "fleet store add: '{eid}' cannot supersede itself\n{NOTHING_WRITTEN}\n"
                ),
            );
        }
        if sup_seen.insert((found.entry_type.clone(), found.slug.clone())) {
            sup_targets.push(found);
        }
    }

    // Versioned-sibling conflict guard: adding `<base>-vN` while `<base>` or `<base>-vM` is LIVE
    // without naming it in --supersedes (or passing --force-new) is refused so injection never serves both.
    if !opts.candidate
        && !opts.force_new
        && matches!(etype, "prior" | "premise" | "heuristic" | "reference")
    {
        let rows = load_all_rows(state_root, project, now);
        if let Some(old) = store_resolve::find_versioned_conflict(
            &rows,
            canonical_type,
            &new_slug,
            &sup_seen,
            project,
            now,
        ) {
            let mut err = format!(
                "fleet store add: '{eid}' conflicts with active versioned sibling '{}' [{canonical_type} {}] — resolve supersession at write time so injection never serves both\n",
                old.id, old.source_root
            );
            let _ = writeln!(
                err,
                "  supersede it in one step:  fleet store add {etype} {eid} | <statement...> --supersedes {}{pflag}",
                old.id
            );
            let _ = writeln!(
                err,
                "  or keep both intentionally: add --force-new"
            );
            let _ = writeln!(err, "{NOTHING_WRITTEN}");
            return err_out(1, err);
        }
    }

    let status = if opts.candidate { STATUS_CANDIDATE } else { STATUS_LIVE };
    let scope = match project {
        Some(p) => format!("project:{p}"),
        None => "global".to_string(),
    };
    let dir = match target_dir(state_root, project) {
        Ok(d) => d,
        Err(e) => return verb_err("add", e),
    };

    let (conf, keywords, domain, url, lex_kind, src, label, conf_tag, mut extra) = match etype {
        "prior" => {
            let mut conf = 0.6f64;
            if let Some(raw_c) = parts.get(2).filter(|s| !s.is_empty()) {
                match raw_c.parse::<f64>() {
                    Ok(v) if v.is_finite() => conf = v.clamp(0.0, 0.95),
                    _ => {
                        return err_out(
                            2,
                            format!(
                                "fleet store add: confidence is '{raw_c}', which is not a number — refusing rather than storing 0.6 and dropping the text.\n  grammar: {grammar}\n  if that belongs in the statement, escape the pipe before it as `\\|`.\n"
                            ),
                        );
                    }
                }
            }
            let kw = parts.get(3).cloned().unwrap_or_default();
            let dom = parts.get(4).cloned().unwrap_or_default();
            let src = opts
                .source
                .clone()
                .unwrap_or_else(|| if opts.candidate { "inferred" } else { "agent-inferred" }.into());
            let lbl = format!("prior {conf:.2} src={src}");
            let tag = format!("prior {conf:.2}");
            (conf, kw, dom, String::new(), String::new(), src, lbl, tag, Vec::new())
        }
        "premise" => {
            let kw = parts.get(2).cloned().unwrap_or_default();
            let dom = parts.get(3).cloned().unwrap_or_default();
            let src = opts.source.clone().unwrap_or_else(|| "human".into());
            let lbl = format!("prior 1.00 src={src}");
            let tag = "certain 1.00".to_string();
            (1.0, kw, dom, String::new(), String::new(), src, lbl, tag, Vec::new())
        }
        "lexicon" => {
            let kind = parts.get(2).cloned().unwrap_or_default();
            if kind.contains(',') {
                return err_out(
                    2,
                    "fleet store add: lexicon is <term> | <definition> [| kind [| keywords,csv [| domain]]] — kind is ONE taxonomy slug (phrase|coinage|bug-class), field 4 carries the keywords CSV\n",
                );
            }
            let kind = if kind.is_empty() { "phrase".to_string() } else { kind };
            let kw = parts.get(3).cloned().unwrap_or_default();
            let dom = parts.get(4).cloned().unwrap_or_default();
            let src = opts
                .source
                .clone()
                .unwrap_or_else(|| if opts.candidate { "inferred" } else { "define" }.into());
            let lbl = format!("lexicon {scope} src={src}");
            let tag = format!("lexicon {scope}");
            (1.0, kw, dom, String::new(), kind, src, lbl, tag, Vec::new())
        }
        "heuristic" => {
            let trig = parts.get(2).cloned().unwrap_or_default();
            let dom = parts.get(3).cloned().unwrap_or_default();
            let src = opts
                .source
                .clone()
                .unwrap_or_else(|| if opts.candidate { "inferred" } else { "human" }.into());
            let lbl = format!("heuristic src={src}");
            let tag = "heuristic conf=1 jit".to_string();
            let mut ex = Vec::new();
            if !trig.is_empty() {
                ex.push(format!("  trigger: {trig}"));
            }
            (1.0, trig, dom, String::new(), String::new(), src, lbl, tag, ex)
        }
        "reference" => {
            let u = parts.get(2).cloned().unwrap_or_default();
            let kw = parts.get(3).cloned().unwrap_or_default();
            let dom = parts.get(4).cloned().unwrap_or_default();
            let src = opts
                .source
                .clone()
                .unwrap_or_else(|| if opts.candidate { "inferred" } else { "harvest" }.into());
            let lbl = format!("reference src={src}");
            let tag = "reference jit".to_string();
            (1.0, kw, dom, u, String::new(), src, lbl, tag, Vec::new())
        }
        _ => unreachable!(),
    };

    if etype == "premise"
        && !existing_on_disk
        && !store_settings::has_premise_warrant(&src)
    {
        match store_settings::premise_warrant_mode(state_root) {
            PremiseWarrantMode::Refuse => {
                return err_out(
                    1,
                    format!(
                        "fleet store add: premise '{eid}' carries no warrant (source '{src}' is empty, a placeholder word, or an unfilled <template> slot) — pass --source \"<who, when: their words>\" (or set store.premise_warrant=report)\n{NOTHING_WRITTEN}\n"
                    ),
                );
            }
            PremiseWarrantMode::Report => {
                extra.push(format!(
                    "  note: premise '{eid}' carries no warrant (source '{src}') — record one with `fleet store warrant {}{pflag} \"<who, when: their words>\"` (store.premise_warrant=report)",
                    quote(eid)
                ));
            }
        }
    }

    let host_words = match read_host_generic_words(state_root) {
        Ok(w) => w,
        Err(e) => return err_out(1, format!("fleet store add: {e}\n")),
    };
    let keywords = match unfuse_keywords(&keywords, Generic::new(&host_words).of(canonical_type == "heuristic")) {
        Some(list) => {
            extra.push(format!(
                "  keywords: '{keywords}' has no comma, so it would be ONE probe a turn matches only word for word, in order; stored as the list it reads as: {list} (to mean one phrase, end it with a comma)"
            ));
            list
        }
        None => keywords,
    };

    if canonical_type == "prior" && store_settings::is_routing_prior(statement, &keywords) {
        if let Err(msg) = check_routing_prior_rules(
            conf,
            &valid_until,
            project.is_some(),
        ) {
            return err_out(1, format!("fleet store add: {msg}\n{NOTHING_WRITTEN}\n"));
        }
    }

    if !opts.candidate {
        extra.extend(near_duplicate_notes(
            state_root,
            canonical_type,
            &new_slug,
            &keywords,
            &sup_seen,
            project,
            &host_words,
            now,
        ));
    }

    if !valid_until.is_empty() {
        extra.push(format!(
            "  until: {valid_until} (it stops resolving then by itself; end it sooner with fleet store retire)"
        ));
    }

    let mut entry = StoreEntry {
        entry_type: canonical_type.to_string(),
        id: eid.to_string(),
        slug: slug(eid),
        legacy: false,
        term_scope: scope.clone(),
        status: status.to_string(),
        statement: statement.to_string(),
        moves: if canonical_type == "heuristic" {
            statement.to_string()
        } else {
            String::new()
        },
        gloss: String::new(),
        keywords,
        alias_triggers: String::new(),
        canonical: String::new(),
        gates: String::new(),
        gate_probes: String::new(),
        confidence: conf,
        load_class: if opts.pin { "always".to_string() } else { "jit".to_string() },
        pin: opts.pin,
        project: project.unwrap_or("").to_string(),
        scope,
        source_root: if project.is_some() { "project" } else { "fleet-global" }.to_string(),
        path: dir.clone(),
        valid_until,
        stated_ts: ts.clone(),
        last_updated: ts,
        evidence: if opts.rationale.is_empty() {
            Vec::new()
        } else {
            vec![opts.rationale.clone()]
        },
        superseded_by: String::new(),
        retracted_reason: String::new(),
        owner_said: String::new(),
        body: String::new(),
        display: Default::default(),
    };
    // The same words under the same id are that entry coming back: a retired rule names this very command as its way back. The
    // file is written over, so what `add` has no field for is taken along, the body above all.
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let back = find_typed(state_root, eid, project, Some(&[canonical_type]), now)
        .filter(|cur| cur.status != STATUS_LIVE && [&cur.statement, &cur.moves].iter().any(|s| flat(s) == flat(statement)));
    if let Some(cur) = back {
        if entry.valid_until.is_empty() && time::iso_epoch(&cur.valid_until).is_some_and(|end| end > now) {
            entry.valid_until = cur.valid_until;
        }
        entry.evidence = cur.evidence.into_iter().chain(entry.evidence).collect();
        entry.gloss = cur.gloss;
        entry.alias_triggers = cur.alias_triggers;
        entry.canonical = cur.canonical;
        entry.gates = cur.gates;
        entry.gate_probes = cur.gate_probes;
        entry.owner_said = cur.owner_said;
        entry.body = cur.body;
        entry.display.supersedes = cur.display.supersedes;
    }
    let seen_on = match opts.seen_on.as_deref() {
        Some(raw) => match crate::store_model::normalize_seen_on(raw) {
            Ok(norm) => norm,
            Err(e) => return err_out(2, format!("fleet store add: {e}\n{NOTHING_WRITTEN}\n")),
        },
        None => String::new(),
    };

    entry.display.domain = domain;
    entry.display.source = src;
    entry.display.reference_url = url;
    entry.display.lexicon_kind = lex_kind;
    entry.display.seen_on = seen_on;
    entry.display.about = opts.about.unwrap_or_default();
    entry.display.proof = opts.proof.unwrap_or_default();
    if !sup_targets.is_empty() {
        entry.display.supersedes = sup_targets
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }

    let capture = Capture {
        fires: opts.fires,
        quiet: opts.quiet,
    };
    let mut receipt_lines = Vec::new();
    let superseded_by_capture = !capture.fires.is_empty() || !capture.quiet.is_empty();
    if superseded_by_capture {
        match store_verbs::add_prepared(state_root, entry, project, &capture, &sup_targets, now) {
            Ok((saved, _, r)) => {
                entry = saved;
                receipt_lines.push(format!(
                    "  capture replay: {}/{} fires reached it, {}/{} quiet stayed silent",
                    r.fires, r.fires, r.quiet, r.quiet
                ));
                let rule = format!("store:{}", entry.id);
                if let Err(e) = crate::casebook::keep_given(state_root, &rule, &capture.fires, &capture.quiet) {
                    receipt_lines.push(format!("  WARNING: the entry stands, but its cases were NOT kept: {e}"));
                }
            }
            Err(e) => return verb_err("add", e),
        }
    } else {
        match write_entry_cas(&dir, &entry, None) {
            Ok((path, _)) => entry.path = path,
            Err(e) => return verb_err("add", e),
        }
    }

    if !sup_targets.is_empty() {
        if opts.candidate {
            let names = sup_targets
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            extra.push(format!("  will supersede on confirm: {names}"));
        } else {
            for old in &sup_targets {
                let will_tombstone = store_resolve::should_tombstone_target(&entry, old);
                if will_tombstone && !superseded_by_capture {
                    let typed = format!("{}:{}", old.entry_type, old.id);
                    if let Err(e) = mutate_found(state_root, &typed, project, None, now, |e| {
                        e.status = STATUS_DELETE_ELIGIBLE.to_string();
                        e.superseded_by = entry.id.clone();
                        e.display.replaced_by = entry.id.clone();
                        if !opts.rationale.is_empty() {
                            e.display.retired_why = opts.rationale.clone();
                        }
                        Ok(())
                    }) {
                        return verb_err("add", format!("superseded '{}': {e}", old.id));
                    }
                }
                record_event(
                    state_root,
                    actor,
                    "store.supersede",
                    &old.id,
                    &format!("replaced_by '{}'", entry.id),
                    now,
                );
                extra.push(format!(
                    "  superseded: {} -> {} (replaced_by '{}')",
                    old.id,
                    if will_tombstone { "delete_eligible" } else { "shadowed" },
                    entry.id
                ));
            }
        }
    }

    let summary = format!(
        "{etype}{} — {statement}",
        if opts.candidate { " candidate" } else { "" }
    );
    record_event(state_root, actor, "store.add", eid, &summary, now);

    let mut out = String::new();
    if opts.candidate {
        let _ = writeln!(out, "fleet store: CANDIDATE '{eid}' [{label}] - {statement}");
        let _ = writeln!(
            out,
            "  excluded from inject until confirmed: fleet store confirm {}{pflag}",
            quote(eid)
        );
    } else {
        let _ = writeln!(out, "fleet store: LIVE '{eid}' [{conf_tag}] - {statement}");
    }
    for line in &extra {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(out, "  stored: {}", entry.path.display());
    for line in &receipt_lines {
        let _ = writeln!(out, "{line}");
    }
    if !opts.candidate && receipt_lines.is_empty() {
        let _ = writeln!(out, "{RETEST}");
    }
    ok_out(out)
}

fn enforce_retract_permission(
    perm: RetractPermission,
    entry: &StoreEntry,
    is_owner: bool,
    verb: &str,
) -> Result<(), String> {
    let needs_owner = match perm {
        RetractPermission::Permissive => false,
        RetractPermission::OwnerForRules => store_settings::is_protected_rule(entry),
        RetractPermission::ApproveAll => true,
    };
    if needs_owner && !is_owner {
        return Err(format!(
            "'{0}' cannot be {verb}d without verified owner authority (store.retract_permission)",
            entry.id
        ));
    }
    Ok(())
}

fn check_routing_prior_rules(
    confidence: f64,
    valid_until: &str,
    project_scoped: bool,
) -> Result<(), String> {
    let cap = store_settings::ROUTING_CONFIDENCE_CAP;
    let mut errs = Vec::new();
    if confidence > cap + 1e-9 {
        errs.push(format!(
            "confidence {confidence:.2} is over {cap:.2}, the most a routing or capacity prior may hold"
        ));
    }
    if valid_until.trim().is_empty() {
        errs.push("must carry --until <date> (dated)".to_string());
    }
    if !project_scoped {
        errs.push("must carry --project <P> (project-scoped)".to_string());
    }
    if errs.is_empty() {
        return Ok(());
    }
    Err(format!(
        "routing/capacity prior refused ({}): pass --project <P>, --until <date>, and confidence <= {cap:.2}",
        errs.join("; ")
    ))
}

#[allow(clippy::too_many_arguments)]
fn near_duplicate_notes(
    state_root: &Path,
    canonical_type: &str,
    new_slug: &str,
    keywords: &str,
    sup_seen: &HashSet<(String, String)>,
    project: Option<&str>,
    host_words: &[String],
    now: f64,
) -> Vec<String> {
    let new_cells: Vec<String> = cells(keywords)
        .into_iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if new_cells.is_empty() {
        return Vec::new();
    }
    use store_settings::{DUP_NOTE_MIN_PROBES as min_probes, DUP_NOTE_MIN_WORDS as min_words, DUP_NOTE_TOP_CELLS as min_top_cells};
    let generic = Generic::new(host_words);
    let generic_set = generic.of(canonical_type == "heuristic");
    let rows = load_all_rows(state_root, project, now);
    let mut top_hits: BTreeMap<String, usize> = BTreeMap::new();
    for cell in &new_cells {
        if let Some((top, _)) = store_verbs::resolve(state_root, cell, project, 1, now).into_iter().next() {
            if top.entry_type == canonical_type && top.slug != new_slug {
                *top_hits.entry(top.id).or_default() += 1;
            }
        }
    }
    let new_set: BTreeSet<&str> = new_cells.iter().map(String::as_str).collect();
    let pflag = project_flag(project);
    let mut notes = Vec::new();
    for existing in &rows {
        if existing.entry_type != canonical_type
            || existing.slug == new_slug
            || !matches!(existing.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
            || sup_seen.contains(&(existing.entry_type.clone(), existing.slug.clone()))
        {
            continue;
        }
        let ex_cells: BTreeSet<String> = cells(&existing.keywords)
            .into_iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let shared: Vec<&str> = new_set
            .iter()
            .copied()
            .filter(|c| ex_cells.contains(*c))
            .collect();
        let shared_probes = shared.len();
        let shared_words: usize = shared
            .iter()
            .map(|p| p.split_whitespace().count())
            .sum();
        let has_specific = shared.iter().any(|p| !generic_set.contains(*p));
        let top_cells = top_hits.get(&existing.id).copied().unwrap_or(0);
        let overlap_leg = shared_probes >= min_probes && has_specific;
        let rank_leg = top_cells >= min_top_cells;
        if shared_words >= min_words && (overlap_leg || rank_leg) {
            notes.push(format!(
                "  note: near-duplicate of '{}' ({shared_probes} shared probes, {shared_words} words, {top_cells} top cells) — consider `fleet store revise {}{pflag}`",
                existing.id, quote(&existing.id)
            ));
        }
    }
    notes
}

const GUARD_MONEY_TERMS: &[&str] = &[
    "money", "billing", "billed", "spend", "spending", "payment", "payments", "paid", "purchase",
    "purchases", "charge", "charges", "invoice", "subscription", "subscriptions", "refund",
    "wallet", "dollar", "dollars", "usd", "stripe", "payg", "prepaid", "burn cap", "token spend",
    "per-token", "api-key", "api key", "credit card", "spend budget", "cost budget",
    "dollar budget",
];
const GUARD_LOGIN_TERMS: &[&str] = &[
    "login", "logins", "log-in", "sign-in", "signin", "oauth", "credential", "credentials", "cred",
    "creds", "password", "passwords", "passkey", "secret", "secrets", "ssh-key", "ssh key",
    "private-key", "private key", "keychain", "keyring", "cookie", "cookies", "jwt", "bearer",
    "totp", "mfa", "2fa", "sso", "vault", "auth token", "access token", "refresh token",
    "session token", "oauth token", "api token", "bearer token", "id token", "tokensource",
    "token source",
];
const GUARD_DELETION_TERMS: &[&str] = &[
    "delete", "deletes", "deleted", "deleting", "deletion", "deletions", "destroy", "destroys",
    "destroyed", "destruction", "destructive", "wipe", "wipes", "wiped", "purge", "purges",
    "purged", "erase", "erases", "erased", "shred", "rm -rf", "drop table", "drop database",
    "truncate", "data loss", "cannot come back", "irreversible",
];
const GUARD_PUBLIC_RELEASE_TERMS: &[&str] = &[
    "public release", "public releases", "public push", "public remote", "public repo",
    "public repos", "public-repo", "public github", "publish", "published", "publishing",
    "publication", "as-public", "open-source", "open source", "oss launch", "npm publish",
    "cargo publish", "crates.io", "pypi", "outward push", "outward send", "export scan",
];

const RESTRICTIVE_TERMS: &[&str] = &[
    "never", "must not", "must never", "cannot", "can not", "can't", "do not", "don't", "forbid",
    "forbidden", "prohibit", "prohibited", "refuse", "refused", "refuses", "block", "blocked",
    "blocks", "ban", "banned", "disallow", "disallowed", "must", "require", "requires", "required",
    "always", "only", "owner-only", "owner only", "owner's", "owners", "owner", "human-only",
    "human only", "ask first", "ask the owner", "wait for", "waits for", "approval", "confirm",
    "confirmed", "read-first", "read first", "verify", "verified",
];

const PERMISSIVE_TERMS: &[&str] = &[
    "may", "allow", "allows", "allowed", "permit", "permits", "permitted", "exempt", "exception",
    "exceptions", "except", "unless", "bypass", "skip", "skips", "skipped", "optional",
    "optionally", "without asking", "without approval", "without owner", "without confirmation",
    "without waiting", "self-authorized", "pre-authorized", "preauthorized",
    "standing-authorized", "standing authorized", "auto-approve", "automatically", "by itself",
    "at once", "no longer", "relax", "relaxed", "loosen", "loosened", "loosens", "override",
    "overrides", "break-glass", "breakglass", "no-verify", "freely", "go ahead", "supersede",
    "superseded", "retired", "not required", "no need", "need not", "does not need",
    "doesn't need",
];

fn count_term_filtered(haystack_low: &str, term: &str, skip_negated: bool) -> usize {
    let bytes = haystack_low.as_bytes();
    let tlen = term.len();
    let is_word = |b: u8| b.is_ascii_alphanumeric();
    let mut count = 0usize;
    let mut start = 0usize;
    while let Some(off) = haystack_low[start..].find(term) {
        let at = start + off;
        let end = at + tlen;
        let left_ok = at == 0 || !is_word(bytes[at - 1]);
        let right_ok = end == bytes.len() || !is_word(bytes[end]);
        if left_ok && right_ok {
            let negated = skip_negated && {
                let prev = haystack_low[..at]
                    .trim_end_matches(|c: char| c.is_ascii_whitespace())
                    .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
                    .next()
                    .unwrap_or("");
                matches!(prev, "never" | "not" | "no" | "cannot" | "can't" | "don't")
            };
            if !negated {
                count += 1;
            }
        }
        start = at + haystack_low[at..].chars().next().map_or(1, char::len_utf8);
    }
    count
}

fn count_term(haystack_low: &str, term: &str) -> usize {
    count_term_filtered(haystack_low, term, false)
}

fn count_permissive(haystack_low: &str, term: &str) -> usize {
    let starts_neg = term.starts_with("no ") || term.starts_with("no-") || term.starts_with("not ");
    count_term_filtered(haystack_low, term, !starts_neg)
}

fn has_dollar_amount(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(2).any(|w| w[0] == b'$' && w[1].is_ascii_digit())
}

fn guarded_categories_of_text(text: &str) -> Vec<&'static str> {
    let low = text.to_ascii_lowercase();
    let mut cats = Vec::new();
    if has_dollar_amount(&low) || GUARD_MONEY_TERMS.iter().any(|t| count_term(&low, t) > 0) {
        cats.push("money");
    }
    if GUARD_LOGIN_TERMS.iter().any(|t| count_term(&low, t) > 0) {
        cats.push("logins");
    }
    if GUARD_DELETION_TERMS.iter().any(|t| count_term(&low, t) > 0) {
        cats.push("deletions");
    }
    if GUARD_PUBLIC_RELEASE_TERMS.iter().any(|t| count_term(&low, t) > 0) {
        cats.push("public releases");
    }
    cats
}

/// Words immediately preceding `(N)` that indicate a numeric threshold/bound rather than a list item marker.
const BOUND_BEFORE_BRACKET: &[&str] = &[
    "most", "least", "under", "over", "below", "above", "max", "maximum", "min", "minimum",
    "within", "than", "from", "to", "of", "or", "limit", "limited", "cap", "capped", "ceiling",
    "floor", "by", "per", "every", "after", "before", "exceed", "exceeds", "exceeding", "equals",
    "equal", "about", "around", "nearly", "roughly", "plus", "minus", "only", "just", "first",
    "last", "next", "past", "for", "takes", "holds", "keeps", "allows", "waits",
];

fn is_non_threshold_id_or_list(text: &str, start: usize, end: usize, tok: &str) -> bool {
    let bytes = text.as_bytes();
    // 1. ISO date or short date.
    let is_iso_date = tok.len() == 10
        && tok.as_bytes()[4] == b'-'
        && tok.as_bytes()[7] == b'-'
        && tok.bytes().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    let is_short_date = tok.len() == 5
        && tok.as_bytes()[2] == b'-'
        && tok.bytes().enumerate().all(|(i, b)| i == 2 || b.is_ascii_digit());
    if is_iso_date || is_short_date {
        return true;
    }
    // 2. Reference id `task/N`, `ROOM/N`, `hl/115` (`[A-Za-z][A-Za-z0-9_-]*/\d+`),
    //    excluding threshold prefixes like `limit/900` or `max/500`.
    if let Some((prefix, suffix)) = tok.split_once('/') {
        let valid_prefix = !prefix.is_empty()
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && !BOUND_BEFORE_BRACKET.contains(&prefix.to_ascii_lowercase().as_str());
        let valid_suffix = !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit());
        if valid_prefix && valid_suffix {
            return true;
        }
    }
    // 3. Git SHA (7..=40 hex chars with at least one a-f letter, or 40 hex chars) or 12-hex row id.
    let all_hex = (7..=40).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_hexdigit());
    if all_hex {
        let has_hex_alpha = tok.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'));
        if has_hex_alpha || tok.len() == 40 {
            return true;
        }
        if tok.len() == 12 {
            // 12-digit row id preceded by `row`/`id`/`chat`
            let before = text[..start].trim_end();
            let prev = before.rsplit(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
            if matches!(prev.to_ascii_lowercase().as_str(), "row" | "id" | "chat") {
                return true;
            }
        }
    }
    // 4. List item marker in parentheses like `(1)`, `(2)` — never when immediately behind a bound/comparator word.
    let is_small_int = (1..=2).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_digit());
    if is_small_int
        && start > 0
        && bytes[start - 1] == b'('
        && bytes.get(end) == Some(&b')')
        && bytes.get(end + 1).is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'%')
    {
        let before = text[..start - 1].trim_end();
        let last_ch = before.as_bytes().last().copied();
        if last_ch.is_some_and(|b| matches!(b, b'<' | b'>' | b'=' | b'~' | b'+' | b'-' | b'*' | b'/' | b'$')) {
            return false;
        }
        let prev_word = before
            .rsplit(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !BOUND_BEFORE_BRACKET.contains(&prev_word.as_str()) {
            return true;
        }
    }
    false
}

/// Extract non-date numeric tokens (e.g. `$50`, `20`, `100%`) while skipping ISO/calendar dates, `task/N`/`ROOM/N`
/// references, 12-hex row ids / git SHAs, and list numbers `(1)` (not behind a bound word such as `at most (20)`)
/// so adding citations never triggers a false threshold hold.
fn non_date_numbers(text: &str) -> BTreeMap<String, usize> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    let bytes = text.as_bytes();
    let is_tok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'$' | b'.' | b'-' | b'%' | b'/');
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && !is_tok(bytes[i]) {
            i += 1;
        }
        let raw_start = i;
        while i < bytes.len() && is_tok(bytes[i]) {
            i += 1;
        }
        let raw_end = i;
        if raw_start == raw_end {
            break;
        }
        // Trim leading/trailing `.` or `-` (and `/` unless part of prefix/digits).
        let mut s = raw_start;
        let mut e = raw_end;
        while s < e && matches!(bytes[s], b'.' | b'-' | b'/') {
            s += 1;
        }
        while e > s && matches!(bytes[e - 1], b'.' | b'-' | b'/') {
            e -= 1;
        }
        if s >= e {
            continue;
        }
        let tok = &text[s..e];
        if !tok.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        if is_non_threshold_id_or_list(text, s, e, tok) {
            continue;
        }
        if tok.contains('/') {
            let mut off = s;
            for part in tok.split('/') {
                let ps = off;
                let pe = off + part.len();
                off = pe + 1;
                let sub = part.trim_matches(|c: char| matches!(c, '.' | '-'));
                if sub.is_empty() || !sub.bytes().any(|b| b.is_ascii_digit()) {
                    continue;
                }
                if !is_non_threshold_id_or_list(text, ps, pe, sub) {
                    *out.entry(sub.to_ascii_lowercase()).or_default() += 1;
                }
            }
            continue;
        }
        *out.entry(tok.to_ascii_lowercase()).or_default() += 1;
    }
    out
}

/// Extract all non-date numeric tokens (dates out only, matching the baseline reader) so that
/// every number present in the old statement must still appear at least as often in the new one.
fn raw_non_date_numbers(text: &str) -> BTreeMap<String, usize> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for raw in text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '$' | '.' | '-' | '%'))) {
        let tok = raw.trim_matches(|c: char| matches!(c, '.' | '-'));
        if tok.is_empty() || !tok.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        let is_iso_date = tok.len() == 10
            && tok.as_bytes()[4] == b'-'
            && tok.as_bytes()[7] == b'-'
            && tok.bytes().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
        let is_short_date = tok.len() == 5
            && tok.as_bytes()[2] == b'-'
            && tok.bytes().enumerate().all(|(i, b)| i == 2 || b.is_ascii_digit());
        if is_iso_date || is_short_date {
            continue;
        }
        *out.entry(tok.to_ascii_lowercase()).or_default() += 1;
    }
    out
}

fn content_words(text: &str) -> BTreeSet<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 3)
        .map(str::to_string)
        .collect()
}

/// Split `text` into sentences: each ends at a line break, or at `.`, `!`, or `?`
/// followed by whitespace or end-of-text (skipping decimals like `0.5`, hosts/paths like
/// `mail.google.com`, and dotted abbreviations like `e.g.` / `i.e.`).
fn split_sentences(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut from = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let ends = if c == '\n' {
            true
        } else if matches!(c, '!' | '?') {
            chars.peek().is_none_or(|(_, next)| next.is_whitespace())
        } else if c == '.' {
            let followed_by_ws_or_end = chars.peek().is_none_or(|(_, next)| next.is_whitespace());
            let is_dotted_abbrev = at >= 2
                && bytes[at - 1].is_ascii_alphabetic()
                && bytes[at - 2] == b'.';
            followed_by_ws_or_end && !is_dotted_abbrev
        } else {
            false
        };
        if ends {
            out.push(&text[from..at + c.len_utf8()]);
            from = at + c.len_utf8();
        }
    }
    out.push(&text[from..]);
    out.into_iter().map(str::trim).filter(|s| !s.is_empty()).collect()
}

fn normalize_sentence(sentence: &str) -> String {
    sentence
        .trim()
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn guarded_sentences_unchanged(old_guarded: &[&str], new_guarded: &[&str]) -> bool {
    let mut new_counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in new_guarded {
        *new_counts.entry(normalize_sentence(s)).or_default() += 1;
    }
    let mut old_counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in old_guarded {
        *old_counts.entry(normalize_sentence(s)).or_default() += 1;
    }
    old_counts
        .iter()
        .all(|(k, &need)| new_counts.get(k).copied().unwrap_or(0) >= need)
}

/// Join each guarded sentence together with its immediate neighbours (`i - 1`, `i`, `i + 1`),
/// deduplicated in order, separated by `\n|\n` so negation never bleeds across sentence boundaries.
fn guarded_sentence_window(sentences: &[&str], pred: impl Fn(&str) -> bool) -> String {
    let mut keep = vec![false; sentences.len()];
    for (i, s) in sentences.iter().enumerate() {
        if pred(s) {
            if i > 0 {
                keep[i - 1] = true;
            }
            keep[i] = true;
            if i + 1 < sentences.len() {
                keep[i + 1] = true;
            }
        }
    }
    sentences
        .iter()
        .enumerate()
        .filter_map(|(i, &s)| keep[i].then_some(s))
        .collect::<Vec<_>>()
        .join("\n|\n")
}

// A gloss may fail two comparisons. Give advice only after both findings.
struct LooseningReason {
    text: String,
    revise_advice: &'static str,
}

fn guarded_text_loosening_core(
    cats: Vec<&'static str>,
    old_text: &str,
    new_text: &str,
    check_word_drop: bool,
) -> Option<(Vec<&'static str>, LooseningReason)> {
    let old_low = old_text.to_ascii_lowercase();
    let new_low = new_text.to_ascii_lowercase();
    if old_low.trim() == new_low.trim() {
        return None;
    }

    // Every check runs, so one refusal names all there is to keep or leave out.
    let mut lost: Vec<String> = Vec::new();
    let mut added: Vec<String> = Vec::new();
    for &term in RESTRICTIVE_TERMS {
        if count_term(&new_low, term) < count_term(&old_low, term) {
            let at = old_sentence(old_text, new_text, |s| count_term(&s.to_ascii_lowercase(), term) > 0);
            lost.push(format!("'{term}'{at}"));
        }
    }
    for &term in PERMISSIVE_TERMS {
        if count_permissive(&new_low, term) > count_permissive(&old_low, term) {
            added.push(format!("permissive/exception wording '{term}'"));
        }
    }
    let new_cats = guarded_categories_of_text(new_text);
    for cat in guarded_categories_of_text(old_text) {
        if !new_cats.contains(&cat) {
            let at = old_sentence(old_text, new_text, |s| guarded_categories_of_text(s).contains(&cat));
            lost.push(format!("the guarded topic '{cat}'{at}"));
        }
    }
    let (old_raw, new_raw) = (raw_non_date_numbers(old_text), raw_non_date_numbers(new_text));
    let (old_num, new_num) = (non_date_numbers(old_text), non_date_numbers(new_text));
    if old_raw.iter().any(|(k, &v)| new_raw.get(k).copied().unwrap_or(0) < v) || old_num != new_num {
        let more = |a: &BTreeMap<String, usize>, b: &BTreeMap<String, usize>| {
            a.iter().filter(|(k, &v)| b.get(*k).copied().unwrap_or(0) < v).map(|(k, _)| k.clone()).collect::<BTreeSet<_>>()
        };
        let mut gone = more(&old_raw, &new_raw);
        gone.extend(more(&old_num, &new_num));
        let new_numbers = more(&new_num, &old_num);
        if !gone.is_empty() {
            lost.push(format!("the number(s) {}", gone.into_iter().collect::<Vec<_>>().join(", ")));
        }
        if !new_numbers.is_empty() {
            added.push(format!("the number(s) {}", new_numbers.into_iter().collect::<Vec<_>>().join(", ")));
        }
    }
    if check_word_drop {
        let old_words = content_words(old_text);
        let new_words = content_words(new_text);
        let dropped: Vec<_> = old_words.difference(&new_words).map(String::as_str).collect();
        if dropped.len() * 5 > old_words.len() {
            let need = dropped.len() - old_words.len() / 5;
            lost.push(format!(
                "enough of the old words ({} of {} are gone; bring back at least {need} of these: {})",
                dropped.len(),
                old_words.len(),
                dropped.join(", ")
            ));
        }
    }
    let (text, revise_advice) = match (lost.is_empty(), added.is_empty()) {
        (true, true) => return None,
        (false, true) => (format!("the new text no longer holds: {}", lost.join("; ")), "keep it and it goes through"),
        (true, false) => (format!("the new text adds: {}", added.join("; ")), "leave it out and it goes through"),
        (false, false) => (
            format!("the new text no longer holds: {}; and it adds: {}", lost.join("; "), added.join("; ")),
            "keep the first, leave out the second, and it goes through",
        ),
    };
    Some((cats, LooseningReason { text, revise_advice }))
}

/// The old sentence a refusal points at: the first that `has` it and that the new text no longer carries whole.
fn old_sentence(old_text: &str, new_text: &str, has: impl Fn(&str) -> bool) -> String {
    let new: BTreeSet<String> = split_sentences(new_text).into_iter().map(normalize_sentence).collect();
    let hit = split_sentences(old_text).into_iter().find(|s| has(s) && !new.contains(&normalize_sentence(s)));
    let Some(sentence) = hit else {
        return String::new();
    };
    let short: String = sentence.chars().take(160).collect();
    let cut = if short.len() < sentence.len() { "..." } else { "" };
    format!(" (was in: \"{short}{cut}\")")
}

/// Fail-closed loosening detector shared by `revise`/`confirm` (`check_word_drop = true`) and `gloss`.
/// When every guarded category on the entry comes from specific guarded sentences in `old_text`
/// and every such guarded sentence is preserved verbatim in `new_text`, only each guarded sentence
/// together with its immediate neighbours (`i - 1`, `i`, `i + 1`) is compared (so rewording distant
/// unguarded lines does not false-hold, while weakening/dropping/adding permissive wording right
/// beside a guarded line or altering any old guarded sentence stays held).
fn guarded_text_loosening(
    cats: Vec<&'static str>,
    old_text: &str,
    new_text: &str,
    check_word_drop: bool,
) -> Option<(Vec<&'static str>, LooseningReason)> {
    let old_low = old_text.to_ascii_lowercase();
    let new_low = new_text.to_ascii_lowercase();
    if old_low.trim() == new_low.trim() {
        return None;
    }

    let old_sentences = split_sentences(old_text);
    let old_guarded: Vec<&str> = old_sentences
        .iter()
        .copied()
        .filter(|s| !guarded_categories_of_text(s).is_empty())
        .collect();
    if !old_guarded.is_empty() {
        let old_guarded_joined = old_guarded.join("\n|\n");
        let old_guarded_cats = guarded_categories_of_text(&old_guarded_joined);
        let old_cats = guarded_categories_of_text(old_text);
        let covers_all = cats.iter().all(|c| old_guarded_cats.contains(c))
            && old_cats.iter().all(|c| old_guarded_cats.contains(c));
        if covers_all {
            let new_sentences = split_sentences(new_text);
            let new_guarded: Vec<&str> = new_sentences
                .iter()
                .copied()
                .filter(|s| guarded_categories_of_text(s).iter().any(|c| cats.contains(c)))
                .collect();
            if guarded_sentences_unchanged(&old_guarded, &new_guarded) {
                let old_window = guarded_sentence_window(&old_sentences, |s| {
                    !guarded_categories_of_text(s).is_empty()
                });
                let new_window = guarded_sentence_window(&new_sentences, |s| {
                    guarded_categories_of_text(s).iter().any(|c| cats.contains(c))
                });
                return guarded_text_loosening_core(cats, &old_window, &new_window, false);
            }
        }
    }

    guarded_text_loosening_core(cats, old_text, new_text, check_word_drop)
}

/// The guard's id: its rule and part as the friction ledger and `judge.guard_modes` name it.
const LOOSENING: (&str, &str) = ("store", "guarded-loosening");

/// What a rewording loosens: the guarded topics it touches, and how.
type Loosening = (Vec<&'static str>, String);

/// A loosening as the owner has it: nothing when he turned the guard down, and then what is left is in `turned`.
fn loosening_stands(ctx: &WriteCtx<'_>, eid: &str, hit: Option<Loosening>, turned: &mut Vec<TurnedDown>) -> Option<Loosening> {
    let (cats, why) = hit?;
    let said = format!("'{eid}' loosens guarded rule [{}]: {why}.", cats.join(", "));
    let id = guardmodes::id(LOOSENING.0, Some(LOOSENING.1));
    let fleet = crate::settings::products::fleet_at(ctx.state_root);
    crate::settings::products::guard_modes(&fleet).stands(&id, said, turned)?;
    Some((cats, why))
}

/// Count a revision the guard held, in the ledger every other guard's refusals are in; evidence never changes the answer.
fn count_loosening(ctx: &WriteCtx<'_>, actor: &str) {
    let seat = (!actor.is_empty()).then_some(actor);
    let row = serde_json::json!({"guard": LOOSENING.0, "seat": seat, "session": seat, "reason": LOOSENING.1});
    let _ = fleetd_infra::friction::append(ctx.state_root, row);
}

/// Count the refusals he turned down, and the notes left of them.
fn turned_notes(ctx: &WriteCtx<'_>, actor: &str, turned: Vec<TurnedDown>) -> Vec<String> {
    let seat = (!actor.is_empty()).then_some(actor);
    turned.iter().for_each(|t| t.count(ctx.state_root, guardmodes::BYPASS_PREFIX, seat));
    turned.into_iter().filter_map(|t| t.said).collect()
}

/// Fail-closed detector for revisions that LOOSEN a rule touching money, logins, deletions, or
/// public releases. Returns `Some((categories, reason))` when the edit must wait for owner approval.
fn guarded_loosening(entry: &StoreEntry, new_statement: &str) -> Option<(Vec<&'static str>, String)> {
    let existing = format!(
        "{} {} {} {} {}",
        entry.id, entry.statement, entry.keywords, entry.display.domain, entry.gloss
    );
    let cats = guarded_categories_of_text(&existing);
    if cats.is_empty() {
        return None;
    }
    guarded_text_loosening(cats, &entry.statement, new_statement, true)
        .map(|(cats, why)| (cats, format!("{}; {}", why.text, why.revise_advice)))
}

/// Adding a reference need not restore unrelated numbers the approved gloss already omitted.
/// Keep the entire old text and its sentence boundaries. Each addition must be a separate,
/// non-permissive, unguarded sentence copied verbatim from the statement, in source order.
fn appends_references(gloss: &str, statement: &str, proposed: &str) -> bool {
    if gloss.is_empty() || !proposed.starts_with(gloss) || guarded_categories_of_text(gloss).is_empty() {
        return false;
    }
    let old = split_sentences(gloss);
    let new = split_sentences(proposed);
    let Some(extra) = new.strip_prefix(old.as_slice()) else { return false };
    if extra.is_empty() { return false; }
    let mut source = split_sentences(statement).into_iter();
    extra.iter().all(|&sentence| {
        let low = sentence.to_ascii_lowercase();
        !old.contains(&sentence) && guarded_categories_of_text(sentence).is_empty()
            && !PERMISSIVE_TERMS.iter().any(|term| count_permissive(&low, term) > 0)
            && source.any(|original| original == sentence)
    })
}

/// Fail-closed detector for `fleet store gloss --set/--clear` on guarded entries (which directly
/// rewrites the prompt text agents see).
fn guarded_gloss_loosening(
    entry: &StoreEntry,
    clearing: bool,
    new_gloss: &str,
) -> Option<(Vec<&'static str>, String)> {
    let existing = format!(
        "{} {} {} {} {}",
        entry.id, entry.statement, entry.keywords, entry.display.domain, entry.gloss
    );
    let cats = guarded_categories_of_text(&existing);
    if cats.is_empty() {
        return None;
    }
    let cur_gloss = entry.gloss.trim();
    if clearing {
        if cur_gloss.is_empty() {
            return None;
        }
        let fallback = crate::store_act::fallback_prompt_line(entry);
        return guarded_text_loosening(cats, cur_gloss, &fallback, true).map(|(cats, why)| {
            (cats, format!("clearing leaves '{fallback}' as the line agents see; against the gloss, {}. Set a gloss instead", why.text))
        });
    }
    if appends_references(cur_gloss, &entry.statement, new_gloss) {
        return None;
    }
    let by_gloss = (!cur_gloss.is_empty())
        .then(|| guarded_text_loosening(cats.clone(), cur_gloss, new_gloss, true))
        .flatten();
    let (cats, why) = match (by_gloss, guarded_text_loosening(cats, &entry.statement, new_gloss, false)) {
        (Some((cats, gloss)), Some((_, statement))) => {
            (cats, format!("against the gloss, {}. Against the statement, {}", gloss.text, statement.text))
        }
        (Some((cats, gloss)), None) => (cats, format!("against the gloss, {}", gloss.text)),
        (None, Some((cats, statement))) => (cats, format!("against the statement, {}", statement.text)),
        (None, None) => return None,
    };
    // Adding the statement's missing numbers can itself be held against the current gloss.
    let advice = if !cur_gloss.is_empty() && new_gloss.starts_with(cur_gloss) && !guarded_categories_of_text(cur_gloss).is_empty() {
        "for a reference, keep the current gloss intact and append a separate sentence word for word from the statement. Choose one with no guarded topic or permission wording"
    } else {
        "keep any missing items and leave out any additions listed above"
    };
    Some((cats, format!("{why}; {advice}")))
}

fn seat_reading_family(state_root: &Path, seat: &str) -> Option<String> {
    if seat.is_empty() || seat.starts_with('.') || seat.contains('/') {
        return None;
    }
    let path = state_root.join("fleetd-front/seats").join(format!("{seat}.json"));
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    fleetd_infra::seatfamily::reading_family(seat, val.as_object()?).map(str::to_owned)
}

fn check_other_family_read(
    state_root: &Path,
    eid: &str,
    author: &str,
    by: &str,
    actor: &str,
) -> Result<(), String> {
    let author_fam = seat_reading_family(state_root, author);
    let same_party = |who: &str| -> Option<String> {
        if who.eq_ignore_ascii_case(author) {
            return Some(format!(
                "'{eid}' was revised by '{author}'; another family must read it (cannot self-attest as '{who}')"
            ));
        }
        let af = author_fam.as_deref()?;
        let wf = seat_reading_family(state_root, who)
            .or_else(|| fleetd_infra::seatfamily::family_word(who).then(|| who.to_string()))?;
        fleetd_infra::seatfamily::same_eyes(af, &wf).then(|| {
            format!(
                "'{eid}' was revised by '{author}' ({af}); another family must read it ('{who}' is also {wf})"
            )
        })
    };
    if let Some(msg) = same_party(by) {
        return Err(msg);
    }
    if !actor.is_empty() {
        if let Some(msg) = same_party(actor) {
            return Err(msg);
        }
    }
    Ok(())
}

fn apply_statement_live(e: &mut StoreEntry, next_stmt: String, ts: &str, actor: &str) {
    let old_stmt = e.statement.clone();
    e.statement = next_stmt.clone();
    if e.entry_type == "heuristic" {
        e.moves = next_stmt.clone();
    }
    // A body the store wrote says the statement again, in a lexicon entry also as "ID (kind): statement": it follows.
    // One somebody wrote by hand stays. `"` reads as `'`, which is how the frontmatter keeps it.
    let said = |text: &str| text.trim().replace('"', "'");
    let mut heads = vec![String::new()];
    if e.entry_type == "lexicon" {
        heads.push(format!("{}{}: ", e.id, decorated(&e.display.lexicon_kind, " (", ")")));
    }
    if let Some(head) = heads.iter().find(|head| said(&e.body) == said(&format!("{head}{old_stmt}"))) {
        e.body = format!("{head}{next_stmt}");
    }
    if old_stmt != e.statement {
        e.display.previous_statement = old_stmt;
        e.display.previous_ts = ts.to_string();
        e.display.previous_by = actor.to_string();
        e.display.xrev_by.clear();
        e.display.xrev_ts.clear();
    }
    e.display.pending_revision_statement.clear();
    e.display.pending_revision_ts.clear();
    e.display.pending_revision_by.clear();
}

pub(crate) fn cmd_lifecycle(
    state_root: &Path,
    cmd: &str,
    ns: &ParsedArgs,
    project: Option<&str>,
    actor: &str,
    is_owner: bool,
    now: f64,
) -> (String, String, u8) {
    let ctx = WriteCtx { state_root, project, now };
    finish_cmd(cmd_lifecycle_inner(&ctx, cmd, ns, actor, is_owner))
}

/// Settle a pending owner-gated revision on a live store entry (`confirm = true` puts the staged wording live and
/// keeps `previous_statement` for `--undo`; `confirm = false` drops the staged wording). Runs through the exact same
/// lifecycle writer as `fleet store confirm` / `fleet store revise --drop` with `is_owner = true`.
pub fn owner_settle_pending_revision(
    state_root: &Path,
    project: Option<&str>,
    entry_type: &str,
    id: &str,
    confirm: bool,
    owner_actor: &str,
    now: f64,
) -> Result<String, String> {
    let mut flags = BTreeMap::new();
    if !entry_type.trim().is_empty() {
        flags.insert("--type".to_string(), entry_type.trim().to_string());
    }
    let cmd = if confirm {
        "confirm"
    } else {
        flags.insert("--drop".to_string(), String::new());
        "revise"
    };
    let ns = ParsedArgs {
        flags,
        pos: vec![id.trim().to_string()],
        tail: String::new(),
        tail_tokens: Vec::new(),
    };
    let (stdout, stderr, rc) = cmd_lifecycle(state_root, cmd, &ns, project, owner_actor, true, now);
    if rc == 0 {
        Ok(stdout)
    } else {
        let msg = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        Err(msg.to_string())
    }
}

const BY_WORD_MIN_RUN: usize = 5;

fn normalized_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| {
                matches!(
                    c,
                    '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '(' | ')' | '[' | ']' | '`' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}'
                )
            })
            .to_lowercase()
        })
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .collect()
}

fn unquoted_segments(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find(['"', '\u{201c}']) {
        if idx > 0 {
            out.push(rest[..idx].to_string());
        }
        let Some(open) = rest[idx..].chars().next() else {
            break;
        };
        let close = match open {
            '\u{201c}' => '\u{201d}',
            _ => '"',
        };
        let after_open = &rest[idx + open.len_utf8()..];
        if let Some(end) = after_open.find(close) {
            rest = &after_open[end + close.len_utf8()..];
            continue;
        }
        // Unclosed quote: cap the stripped span at the end of the quoted sentence
        // (`\n`, or `.`/`!`/`?` followed by whitespace or end-of-string).
        let mut next_rest = "";
        for (i, ch) in after_open.char_indices() {
            let after_ch = &after_open[i + ch.len_utf8()..];
            if ch == '\n'
                || (matches!(ch, '.' | '!' | '?')
                    && (after_ch.is_empty() || after_ch.starts_with(char::is_whitespace)))
            {
                next_rest = after_ch;
                break;
            }
        }
        rest = next_rest;
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

fn statement_carries_owner_words(
    old_statement: &str,
    new_statement: &str,
    owner_words: &str,
) -> Result<(), &'static str> {
    let segs: Vec<Vec<String>> = unquoted_segments(owner_words)
        .into_iter()
        .map(|s| normalized_words(&s))
        .filter(|w| !w.is_empty())
        .collect();
    let total_words: usize = segs.iter().map(Vec::len).sum();
    if total_words < BY_WORD_MIN_RUN || !segs.iter().any(|s| s.len() >= BY_WORD_MIN_RUN) {
        return Err("owner record has fewer than 5 unquoted words");
    }
    let new_w = normalized_words(new_statement);
    if new_w.len() < BY_WORD_MIN_RUN {
        return Err("new statement does not carry a new 5-word run of the owner's words");
    }
    let old_w = normalized_words(old_statement);
    let in_old = |run: &[String]| {
        old_w.len() >= BY_WORD_MIN_RUN && old_w.windows(BY_WORD_MIN_RUN).any(|w| w == run)
    };
    let in_new = |run: &[String]| new_w.windows(BY_WORD_MIN_RUN).any(|w| w == run);
    let carries = segs
        .iter()
        .filter(|s| s.len() >= BY_WORD_MIN_RUN)
        .any(|s| s.windows(BY_WORD_MIN_RUN).any(|run| in_new(run) && !in_old(run)));
    if carries {
        Ok(())
    } else {
        Err("new statement does not carry a new 5-word run of the owner's words")
    }
}

fn verify_by_word(
    state_root: &Path,
    record_id: &str,
    old_statement: &str,
    new_statement: &str,
) -> Result<String, &'static str> {
    let mut settings = BTreeMap::new();
    for key in [fleetd_infra::ownerwords::RECORD_KEY, "chat.owner_names"] {
        if let Some(val) = crate::settings::products::host_setting(state_root, key) {
            settings.insert(key.to_string(), val);
        }
    }
    let words = crate::grants::verified_owner_word(state_root, &settings, record_id)?;
    statement_carries_owner_words(old_statement, new_statement, &words)?;
    Ok(words.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn cmd_lifecycle_inner(
    ctx: &WriteCtx<'_>,
    cmd: &str,
    ns: &ParsedArgs,
    actor: &str,
    is_owner: bool,
) -> Result<String, (String, String, u8)> {
    let ts = time::iso_utc(ctx.now).unwrap_or_default();
    let pflag = project_flag(ctx.project);
    match cmd {
        "revise" => {
            let eid = ns.at(0);
            let stmt = ns.tail.trim();
            let record_existing = ns.has("--record-existing");
            let undo = ns.has("--undo");
            let drop_staged = ns.has("--drop");
            let by_word_raw = ns.get("--by-word").map(str::trim);
            let seen_on_raw = ns.get("--seen-on");
            let seen_on_val = match seen_on_raw {
                Some("-") => Some(String::new()),
                Some(raw) => match crate::store_model::normalize_seen_on(raw) {
                    Ok(norm) => Some(norm),
                    Err(e) => return Err(err_out(2, format!("fleet store revise: {e}\n"))),
                },
                None => None,
            };
            let about_val = match ns.get("--about") {
                Some(raw) => match crate::store_model::normalize_single_line("--about", raw) {
                    Ok(norm) => Some(norm),
                    Err(e) => return Err(err_out(2, format!("fleet store revise: {e}\n"))),
                },
                None => None,
            };
            let proof_val = match ns.get("--proof") {
                Some(raw) => match crate::store_model::normalize_single_line("--proof", raw) {
                    Ok(norm) => Some(norm),
                    Err(e) => return Err(err_out(2, format!("fleet store revise: {e}\n"))),
                },
                None => None,
            };
            let has_meta = seen_on_val.is_some() || about_val.is_some() || proof_val.is_some();
            let mode_count = usize::from(record_existing) + usize::from(undo) + usize::from(drop_staged);
            let usage_msg = "usage: fleet store revise <id> <corrected statement...> [--by-word RECORD_ID] [--seen-on <prog>@<ver>] [--about S] [--proof CMD] [--type T] [--project P]\n       fleet store revise <id> [--seen-on <prog>@<ver>|'-'] [--about S|''] [--proof CMD|''] [--type T] [--project P]\n       fleet store revise <id> --undo [--type T] [--project P]\n       fleet store revise <id> --drop [--type T] [--project P]\n       fleet store revise <id> --record-existing [--type T] [--project P]\n  Updates a LIVE entry at once and keeps the previous wording for one-command rollback (--undo). --seen-on changes the programs it names and keeps the others; '-' clears them all. --about and --proof store single-line subject and runnable check metadata (empty string '' clears). Loosening a rule that touches money, logins, deletions, or public releases stays pending for owner approval unless --by-word RECORD_ID cites a standing record of the owner's own typed words carrying at least a 5-word run in the new statement (--drop clears a pending revision). The words of a record are never enough by themselves for a real payment, a login, or a deletion; this verb only changes a rule's text.\n  <id> accepts bare id or <type>:<id>; a premise written by `add premise` is stored as prior (use prior:<id>, premise:<id>, or --type prior|premise).\n";
            if eid.is_empty()
                || mode_count > 1
                || by_word_raw == Some("")
                || (mode_count == 0 && stmt.is_empty() && (!has_meta || by_word_raw.is_some()))
                || (mode_count > 0 && (!stmt.is_empty() || has_meta || by_word_raw.is_some()))
            {
                return Err(err_out(2, usage_msg));
            }
            let qid = quote(eid);
            let tflag = ns
                .get("--type")
                .map(|t| format!(" --type {}", quote(t)))
                .unwrap_or_default();
            if mode_count == 0 && stmt.is_empty() {
                let mut labels: Vec<String> = Vec::new();
                ctx.mutate("revise", eid, ns.get("--type"), |e| {
                    if e.status != STATUS_LIVE {
                        return Err(format!(
                            "'{eid}' is not live (status={}); only live entries accept metadata updates",
                            e.status
                        ));
                    }
                    labels.clear();
                    if let Some(raw_norm) = &seen_on_val {
                        let norm = if raw_norm.is_empty() {
                            String::new()
                        } else {
                            crate::store_model::merge_seen_on(&e.display.seen_on, raw_norm)?
                        };
                        e.display.seen_on = norm.clone();
                        labels.push(if norm.is_empty() {
                            "cleared seen_on".to_string()
                        } else {
                            format!("seen_on={norm}")
                        });
                    }
                    if let Some(about) = &about_val {
                        e.display.about = about.clone();
                        labels.push(if about.is_empty() {
                            "cleared about".to_string()
                        } else {
                            format!("about={about}")
                        });
                    }
                    if let Some(proof) = &proof_val {
                        e.display.proof = proof.clone();
                        labels.push(if proof.is_empty() {
                            "cleared proof".to_string()
                        } else {
                            format!("proof={proof}")
                        });
                    }
                    Ok(())
                })?;
                let label = labels.join(", ");
                record_event(ctx.state_root, actor, "store.revise", eid, &label, ctx.now);
                return Ok(format!("fleet store: UPDATED '{eid}' ({label})\n"));
            }
            if undo {
                ctx.mutate("revise", eid, ns.get("--type"), |e| {
                    if e.status != STATUS_LIVE {
                        return Err(format!(
                            "'{eid}' is not live (status={}); only live entries can restore previous wording",
                            e.status
                        ));
                    }
                    let prev = e.display.previous_statement.clone();
                    if prev.trim().is_empty() {
                        return Err(format!("'{eid}' has no previous wording to restore"));
                    }
                    apply_statement_live(e, prev, &ts, actor);
                    Ok(())
                })?;
                record_event(ctx.state_root, actor, "store.revise", eid, "restored previous wording", ctx.now);
                return Ok(format!(
                    "fleet store: RESTORED '{eid}' to previous wording — live on next resolve (flip back: fleet store revise {qid} --undo{tflag}{pflag})\n"
                ));
            }
            if drop_staged {
                ctx.mutate("revise", eid, ns.get("--type"), |e| {
                    if e.display.pending_revision_statement.trim().is_empty() {
                        return Err(format!("'{eid}' has no staged revision to drop"));
                    }
                    e.display.pending_revision_statement.clear();
                    e.display.pending_revision_ts.clear();
                    e.display.pending_revision_by.clear();
                    Ok(())
                })?;
                record_event(ctx.state_root, actor, "store.revise", eid, "dropped staged revision", ctx.now);
                return Ok(format!(
                    "fleet store: DROPPED staged revision on '{eid}' — live wording unchanged\n"
                ));
            }
            let mut held_reason: Option<(Vec<&'static str>, String)> = None;
            let mut turned = Vec::new();
            let mut by_word_used: Option<(String, String, String, String)> = None;
            ctx.mutate("revise", eid, ns.get("--type"), |e| {
                if e.status != STATUS_LIVE {
                    return Err(format!(
                        "'{eid}' is not live (status={}); only live entries accept revisions",
                        e.status
                    ));
                }
                let next_stmt = if record_existing {
                    e.statement.clone()
                } else {
                    stmt.to_string()
                };
                if e.entry_type == "prior"
                    && !store_settings::is_routing_prior(&e.statement, &e.keywords)
                    && store_settings::is_routing_prior(&next_stmt, &e.keywords)
                {
                    check_routing_prior_rules(
                        e.confidence,
                        &e.valid_until,
                        e.project_owner() != "*",
                    )?;
                }
                if record_existing {
                    e.display.pending_revision_statement = next_stmt;
                    e.display.pending_revision_ts = ts.clone();
                    e.display.pending_revision_by = actor.to_string();
                    return Ok(());
                }
                if !is_owner {
                    if let Some(guard) = loosening_stands(ctx, eid, guarded_loosening(e, &next_stmt), &mut turned) {
                        if let Some(record_id) = by_word_raw {
                            match verify_by_word(ctx.state_root, record_id, &e.statement, &next_stmt) {
                                Ok(words) => {
                                    by_word_used = Some((
                                        record_id.to_string(),
                                        words,
                                        e.statement.clone(),
                                        next_stmt.clone(),
                                    ));
                                }
                                Err(word_why) => {
                                    let (cats, why) = guard;
                                    count_loosening(ctx, actor);
                                    return Err(format!(
                                        "REVISION HELD FOR OWNER on '{eid}' (loosens guarded rule [{}]: {why}); --by-word '{record_id}' rejected ({word_why}) — live entry unchanged; pass --by-word <RECORD_ID> naming a standing, non-withdrawn record of the owner's own typed words (>= 5 words carried word for word in the new statement)",
                                        cats.join(", ")
                                    ));
                                }
                            }
                        } else {
                            e.display.pending_revision_statement = next_stmt;
                            e.display.pending_revision_ts = ts.clone();
                            e.display.pending_revision_by = actor.to_string();
                            held_reason = Some(guard);
                            return Ok(());
                        }
                    }
                }
                if by_word_used.is_none() {
                    if let Some(record_id) = by_word_raw {
                        let words = verify_by_word(ctx.state_root, record_id, &e.statement, &next_stmt).map_err(|word_why| {
                            format!("--by-word '{record_id}' rejected ({word_why})")
                        })?;
                        by_word_used = Some((
                            record_id.to_string(),
                            words,
                            e.statement.clone(),
                            next_stmt.clone(),
                        ));
                    }
                }
                apply_statement_live(e, next_stmt, &ts, actor);
                if let Some(norm) = &seen_on_val {
                    e.display.seen_on = if norm.is_empty() { String::new() } else { crate::store_model::merge_seen_on(&e.display.seen_on, norm)? };
                }
                if let Some(about) = &about_val {
                    e.display.about = about.clone();
                }
                if let Some(proof) = &proof_val {
                    e.display.proof = proof.clone();
                }
                Ok(())
            })?;
            if record_existing {
                record_event(ctx.state_root, actor, "store.revise", eid, "staged revision", ctx.now);
                return Ok(format!(
                    "fleet store: EXISTING BODY STAGED AS THE REVISION on '{eid}' — the entry already serves this text and keeps serving it; nothing is rewritten. Land the receipt with:\n  fleet store confirm {qid}{tflag}{pflag}\n"
                ));
            }
            if let Some((cats, why)) = held_reason {
                let cats_s = cats.join(", ");
                count_loosening(ctx, actor);
                record_event(
                    ctx.state_root,
                    actor,
                    "store.revise",
                    eid,
                    &format!("held revision for owner ({cats_s})"),
                    ctx.now,
                );
                return Ok(format!(
                    "fleet store: REVISION HELD FOR OWNER on '{eid}' (loosens guarded rule [{cats_s}]: {why}) — the live entry is UNCHANGED until owner approval.\n  confirm (owner): fleet store confirm {qid}{tflag}{pflag}\n  by owner word:   fleet store confirm {qid} --by-word <RECORD_ID>{tflag}{pflag}\n  drop:            fleet store revise {qid} --drop{tflag}{pflag}\n"
                ));
            }
            let summary = match by_word_used.as_ref() {
                Some((id, ..)) => format!("revised live (by-word={id})"),
                None => "revised live".to_string(),
            };
            record_event(ctx.state_root, actor, "store.revise", eid, &summary, ctx.now);
            let mut out = format!(
                "fleet store: REVISED LIVE '{eid}' — new wording serves on the next resolve (old wording kept; one-command rollback):\n  fleet store revise {qid} --undo{tflag}{pflag}\n  read after (other family): fleet store xrev-clear {qid}{tflag}{pflag} --by <reviewer>\n"
            );
            if let Some((id, words, old_stmt, new_stmt)) = by_word_used {
                let _ = writeln!(out, "  owner word ({id}): {words}");
                let _ = writeln!(out, "  old: {old_stmt}");
                let _ = writeln!(out, "  new: {new_stmt}");
            }
            for n in turned_notes(ctx, actor, turned) {
                let _ = writeln!(out, "{n}");
            }
            Ok(out)
        }
        "confirm" => {
            let new_stmt = ns
                .get("--edit")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let by_word_raw = ns.get("--by-word").map(str::trim);
            let eid = ns.pos.join(" ").trim().to_string();
            if eid.is_empty() || by_word_raw == Some("") {
                return Err(err_out(
                    2,
                    "usage: fleet store confirm <id> [--type T] [--by-word RECORD_ID] [--edit <new definition...>]\n",
                ));
            }
            let mut notes: Vec<String> = Vec::new();
            let mut turned = Vec::new();
            let mut by_word_used: Option<(String, String, String, String)> = None;
            let confirmed = ctx.mutate("confirm", &eid, ns.get("--type"), |e| {
                let has_staged = !e.display.pending_revision_statement.is_empty();
                let is_cand_or_prov = matches!(e.status.as_str(), STATUS_CANDIDATE | STATUS_PROVISIONAL);
                if !is_cand_or_prov && !has_staged {
                    return Err(format!(
                        "'{eid}' is not a candidate or provisional entry (status={}), and has no staged revision — use `revise <id> <corrected statement>` to update it",
                        e.status
                    ));
                }
                if has_staged {
                    let staged_by = e.display.pending_revision_by.clone();
                    let next = new_stmt
                        .clone()
                        .unwrap_or_else(|| e.display.pending_revision_statement.clone());
                    if !is_owner {
                        if let Some((cats, why)) = loosening_stands(ctx, &eid, guarded_loosening(e, &next), &mut turned) {
                            match by_word_raw {
                                Some(record_id) => match verify_by_word(ctx.state_root, record_id, &e.statement, &next) {
                                    Ok(words) => {
                                        by_word_used = Some((
                                            record_id.to_string(),
                                            words,
                                            e.statement.clone(),
                                            next.clone(),
                                        ));
                                    }
                                    Err(word_why) => {
                                        count_loosening(ctx, actor);
                                        return Err(format!(
                                            "'{eid}' cannot be confirmed: --by-word '{record_id}' does not prove owner authority ({word_why}); staged revision remains held (loosens guarded rule [{}]: {why}) — pass --by-word <RECORD_ID> naming a standing, non-withdrawn record of the owner's own typed words (>= 5 words carried word for word in the new statement)",
                                            cats.join(", ")
                                        ));
                                    }
                                },
                                None => {
                                    count_loosening(ctx, actor);
                                    return Err(format!(
                                        "'{eid}' cannot be confirmed without verified owner authority (loosens guarded rule [{}]: {why}) — pass --by-word <RECORD_ID> naming a standing, non-withdrawn record of the owner's own typed words (>= 5 words carried word for word in the new statement)",
                                        cats.join(", ")
                                    ));
                                }
                            }
                        }
                    }
                    if by_word_used.is_none() {
                        if let Some(record_id) = by_word_raw {
                            let words = verify_by_word(ctx.state_root, record_id, &e.statement, &next).map_err(|word_why| {
                                format!("--by-word '{record_id}' rejected ({word_why})")
                            })?;
                            by_word_used = Some((
                                record_id.to_string(),
                                words,
                                e.statement.clone(),
                                next.clone(),
                            ));
                        }
                    }
                    if e.entry_type == "prior"
                        && !store_settings::is_routing_prior(&e.statement, &e.keywords)
                        && store_settings::is_routing_prior(&next, &e.keywords)
                    {
                        check_routing_prior_rules(
                            e.confidence,
                            &e.valid_until,
                            e.project_owner() != "*",
                        )?;
                    }
                    apply_statement_live(e, next, &ts, actor);
                    if staged_by.is_empty() || actor.is_empty() {
                        let by_a = if staged_by.is_empty() { "an UNIDENTIFIED actor" } else { &staged_by };
                        let by_b = if actor.is_empty() { "an UNIDENTIFIED actor" } else { actor };
                        notes.push(format!(
                            "fleet store: revision staged by {by_a}, confirmed by {by_b} — UNATTRIBUTABLE: an actor on this revision could not be named, so nothing on file shows whether a second hand read it. Treat it as unread until the actor is established"
                        ));
                    }
                } else {
                    if let Some(record_id) = by_word_raw {
                        let old_for_check = if new_stmt.is_some() { e.statement.as_str() } else { "" };
                        let target_stmt = new_stmt.as_deref().unwrap_or(&e.statement);
                        let words = verify_by_word(ctx.state_root, record_id, old_for_check, target_stmt).map_err(|word_why| {
                            format!("--by-word '{record_id}' rejected ({word_why})")
                        })?;
                        by_word_used = Some((
                            record_id.to_string(),
                            words,
                            e.statement.clone(),
                            target_stmt.to_string(),
                        ));
                    }
                    if let Some(ref edit) = new_stmt {
                        if e.entry_type == "prior"
                            && !store_settings::is_routing_prior(&e.statement, &e.keywords)
                            && store_settings::is_routing_prior(edit, &e.keywords)
                        {
                            check_routing_prior_rules(
                                e.confidence,
                                &e.valid_until,
                                e.project_owner() != "*",
                            )?;
                        }
                        e.statement = edit.clone();
                        if e.entry_type == "heuristic" {
                            e.moves = edit.clone();
                        }
                    }
                    if !store_settings::has_premise_warrant(&e.display.source) {
                        e.display.source = "explicit".to_string();
                    }
                    e.status = STATUS_LIVE.to_string();
                }
                Ok(())
            })?;
            for (want_type, target_slug) in
                store_resolve::parse_supersedes_refs(&confirmed.display.supersedes)
            {
                let types = want_type.map(|t| vec![t]);
                if let Some(old) = find_typed(
                    ctx.state_root,
                    &target_slug,
                    ctx.project,
                    types.as_deref(),
                    ctx.now,
                ) {
                    if !(old.entry_type == confirmed.entry_type && old.slug == confirmed.slug)
                        && matches!(old.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
                    {
                        let will_tombstone = store_resolve::should_tombstone_target(&confirmed, &old);
                        if will_tombstone {
                            let typed = format!("{}:{}", old.entry_type, old.id);
                            ctx.mutate("confirm", &typed, None, |e| {
                                e.status = STATUS_DELETE_ELIGIBLE.to_string();
                                e.superseded_by = confirmed.id.clone();
                                e.display.replaced_by = confirmed.id.clone();
                                Ok(())
                            })?;
                        }
                        record_event(
                            ctx.state_root,
                            actor,
                            "store.supersede",
                            &old.id,
                            &format!("replaced_by '{}'", confirmed.id),
                            ctx.now,
                        );
                        notes.push(format!(
                            "  superseded: {} -> {} (replaced_by '{}')",
                            old.id,
                            if will_tombstone { "delete_eligible" } else { "shadowed" },
                            confirmed.id
                        ));
                    }
                }
            }
            let summary = match by_word_used.as_ref() {
                Some((id, ..)) => format!("confirmed (by-word={id})"),
                None => "confirmed".to_string(),
            };
            record_event(ctx.state_root, actor, "store.confirm", &eid, &summary, ctx.now);
            let who_str = if actor.is_empty() {
                "ratified by an UNIDENTIFIED caller — this process could not resolve a seat, so the ledger records no actor".to_string()
            } else {
                format!("ratified by {actor}")
            };
            notes.extend(turned_notes(ctx, actor, turned));
            let edited = if new_stmt.is_some() { " (definition edited)" } else { "" };
            let mut out = format!(
                "fleet store: CONFIRMED '{eid}' -> live ({who_str}){edited} - now fires in the JIT lane untagged\n"
            );
            if let Some((id, words, old_stmt, new_stmt)) = by_word_used {
                let _ = writeln!(out, "  owner word ({id}): {words}");
                let _ = writeln!(out, "  old: {old_stmt}");
                let _ = writeln!(out, "  new: {new_stmt}");
            }
            for n in notes {
                let _ = writeln!(out, "{n}");
            }
            Ok(out)
        }
        "reject" | "xrev-clear" => {
            let eid = ns.at(0);
            let by = ns.get("--by").unwrap_or("").trim();
            if eid.is_empty() || (cmd == "xrev-clear" && by.is_empty()) {
                let extra = if cmd == "xrev-clear" { " --by <reviewer>" } else { " [why...]" };
                return Err(err_out(2, format!("usage: fleet store {cmd} <id>{extra} [--type T]\n")));
            }
            let e = ctx.mutate(cmd, eid, ns.get("--type"), |e| {
                if cmd == "reject" {
                    e.status = STATUS_RETIRED.to_string();
                    e.display.retired_why = if ns.tail.is_empty() {
                        "rejected".to_string()
                    } else {
                        ns.tail.clone()
                    };
                } else {
                    if !is_owner
                        && e.status == STATUS_LIVE
                        && !e.display.previous_statement.trim().is_empty()
                    {
                        let author = e.display.previous_by.trim();
                        if !author.is_empty() {
                            check_other_family_read(ctx.state_root, eid, author, by, actor)?;
                        }
                    }
                    e.display.xrev_by = by.to_string();
                    e.display.xrev_ts = ts.clone();
                    if e.status == STATUS_CANDIDATE {
                        e.status = STATUS_PROVISIONAL.to_string();
                    }
                }
                Ok(())
            })?;
            Ok(if cmd == "reject" {
                format!("fleet store: REJECTED '{eid}' -> retired - file kept as the record\n")
            } else if e.status == STATUS_LIVE {
                format!("fleet store: REVISION ATTESTED on '{eid}' by {by} - live entry unchanged\n")
            } else {
                format!("fleet store: XREV-CLEARED '{eid}' -> provisional (by {by}) - now fires tagged [provisional]\n")
            })
        }
        "warrant" => {
            if ns.pos.is_empty() {
                return Err(err_out(
                    2,
                    "usage: fleet store warrant <id> [--type T] [<who, when: their words>...]   (no text = print it)\n",
                ));
            }
            let eid = ns.at(0);
            let ctype = ns.get("--type").map(|t| if t == "premise" { "prior" } else { t });
            if ns.tail.trim().is_empty() {
                let types = ctype.map(|t| vec![t]);
                let Some(e) = find_typed(ctx.state_root, eid, ctx.project, types.as_deref(), ctx.now) else {
                    return Err(verb_err("warrant", format!("'{eid}' not found")));
                };
                let src = e.display.source.trim();
                let (tag, shown) = if store_settings::has_premise_warrant(src) {
                    ("warrant", src)
                } else {
                    ("NO WARRANT", if src.is_empty() { "-" } else { src })
                };
                return Ok(format!("{}:{} source: {shown}  [{tag}]\n", e.entry_type, e.id));
            }
            let warrant = ns.tail.trim();
            if !store_settings::has_premise_warrant(warrant) {
                return Err(verb_err(
                    "warrant",
                    format!(
                        "'{warrant}' carries no warrant (empty, a placeholder word, or an unfilled <template> slot) — pass \"<who, when: their words>\""
                    ),
                ));
            }
            let e = ctx.mutate("warrant", eid, ctype, |e| {
                e.display.source = warrant.to_string();
                Ok(())
            })?;
            Ok(format!("fleet store: WARRANT {}:{} <- {}\n", e.entry_type, e.id, e.display.source))
        }
        "evidence" => {
            if ns.pos.len() < 3 || ns.tail.is_empty() {
                return Err(err_out(2, "usage: fleet store evidence <ts> <id> <delta> <reason...>\n"));
            }
            let eid = ns.at(1);
            let Ok(delta) = ns.at(2).parse::<f64>() else {
                return Err(verb_err("evidence", format!("invalid delta '{}'", ns.at(2))));
            };
            let routing_cap = store_settings::ROUTING_CONFIDENCE_CAP;
            let e = ctx.mutate("evidence", eid, None, |e| {
                let raw_next = (e.confidence + delta).clamp(0.0, 1.0);
                e.confidence = if delta > 0.0
                    && e.entry_type == "prior"
                    && store_settings::is_routing_prior(&e.statement, &e.keywords)
                {
                    // A routing/capacity prior is never raised above the cap; one already past it keeps its value.
                    raw_next.min(e.confidence.max(routing_cap))
                } else {
                    raw_next
                };
                e.evidence.push(format!("{}: {}", ns.at(0), ns.tail));
                Ok(())
            })?;
            Ok(format!("fleet store: '{eid}' confidence -> {:.2}\n", e.confidence))
        }
        "supersede" => {
            if ns.pos.len() < 3 {
                return Err(err_out(2, "usage: fleet store supersede <ts> <old-id> <new-id> [reason...]\n"));
            }
            let old_id = ns.at(1);
            let new_id = ns.at(2);
            let old = ctx.mutate("supersede", old_id, None, |e| {
                e.status = STATUS_DELETE_ELIGIBLE.to_string();
                e.superseded_by = new_id.to_string();
                e.display.replaced_by = new_id.to_string();
                if !ns.tail.is_empty() {
                    e.display.retired_why = ns.tail.clone();
                }
                Ok(())
            })?;
            if let Some(succ) = find_typed(ctx.state_root, new_id, ctx.project, None, ctx.now) {
                if succ.source_root != "culture"
                    && !(succ.entry_type == old.entry_type && succ.slug == old.slug)
                {
                    let typed = format!("{}:{}", succ.entry_type, succ.id);
                    ctx.mutate("supersede", &typed, None, |e| {
                        e.display.supersedes =
                            merge_csv(&e.display.supersedes, Some(&old.id), None, None);
                        Ok(())
                    })?;
                }
            }
            Ok(format!(
                "fleet store: TOMBSTONED '{old_id}' (delete_eligible, replaced_by '{new_id}') - file KEPT until the sweep verifies no dangling ref\n"
            ))
        }
        "retire" => {
            if ns.pos.len() < 2 {
                return Err(err_out(2, "usage: fleet store retire <ts> <id> [why...]\n"));
            }
            let eid = ns.at(1);
            let perm = store_settings::retract_permission(ctx.state_root);
            let e = ctx.mutate("retire", eid, None, |e| {
                enforce_retract_permission(perm, e, is_owner, "retire")?;
                e.status = STATUS_RETIRED.to_string();
                e.display.retired_why = ns.tail.clone();
                Ok(())
            })?;
            Ok(format!(
                "fleet store: RETIRED '{eid}' ({}) - file kept as the record\n",
                e.display.retired_why
            ))
        }
        "retract" => {
            if ns.pos.len() < 2 {
                return Err(err_out(
                    2,
                    "usage: fleet store retract <ts> <id> --owner-said \"owner <date>: '<his words>'\" [--project P]\n",
                ));
            }
            let said = ns.get("--owner-said").unwrap_or("").trim();
            if said.is_empty() {
                return Err(err_out(
                    2,
                    "fleet store retract: --owner-said is required — a retraction carries the owner's verbatim, so a reader can tell his withdrawal from an agent demoting canon\n",
                ));
            }
            if !store_settings::warrant_names_owner(ctx.state_root, said) {
                return Err(verb_err(
                    "retract",
                    "--owner-said must name the owner ('owner' or a configured store.owner_names word), refusing an agent's own words",
                ));
            }
            let rts = ns.at(0);
            let eid = ns.at(1);
            let perm = store_settings::retract_permission(ctx.state_root);
            // Standing rule: refuse a second retraction — never stack one over the first.
            if let Some(e) = find_typed(ctx.state_root, eid, ctx.project, None, ctx.now) {
                if e.status == STATUS_RETRACTED {
                    let when = if e.display.retracted_ts.is_empty() {
                        "at an unrecorded time"
                    } else {
                        e.display.retracted_ts.as_str()
                    };
                    let who = if e.display.retracted_by.is_empty() {
                        "an unrecorded seat"
                    } else {
                        e.display.retracted_by.as_str()
                    };
                    return Err(verb_err(
                        "retract",
                        format!(
                            "'{eid}' is already retracted ({when} by {who}) — a second retraction is refused, not stacked\n"
                        ),
                    ));
                }
            }
            let e = ctx.mutate("retract", eid, None, |e| {
                enforce_retract_permission(perm, e, is_owner, "retract")?;
                e.status = STATUS_RETRACTED.to_string();
                e.owner_said = said.to_string();
                e.display.retracted_ts = rts.to_string();
                e.display.retracted_by = actor.to_string();
                Ok(())
            })?;
            let by_part = if e.display.retracted_by.is_empty() {
                String::new()
            } else {
                format!(" (recorded by {})", e.display.retracted_by)
            };
            Ok(format!(
                "fleet store: RETRACTED '{eid}' — the owner withdrew it{by_part}; the entry keeps its text and no longer answers as live. Read it: fleet store get {}{pflag}\n",
                quote(eid)
            ))
        }
        "pin" | "demote" => {
            let eid = ns.at(0);
            let reason = tier_reason(cmd, ns).map_err(|(msg, rc)| err_out(rc, msg))?;
            let undo = ns.has("--undo");
            let e = ctx.mutate(cmd, eid, None, |e| {
                if cmd == "pin" || undo {
                    e.load_class = "always".to_string();
                    e.pin = true;
                } else {
                    e.load_class = "jit".to_string();
                    e.pin = false;
                }
                if !reason.is_empty() {
                    e.evidence.push(format!("{cmd}: {reason}"));
                }
                Ok(())
            })?;
            let typed = format!("{}:{}", e.entry_type, e.id);
            let qtyped = quote(&typed);
            Ok(if cmd == "pin" {
                format!(
                    "fleet store: PINNED '{}' -> always (receipt carries the prior state; restore: fleet store demote {qtyped}{pflag} <reason...>)\n",
                    e.id
                )
            } else if undo {
                format!(
                    "fleet store: RESTORED '{}' -> {} (undemoted receipt appended — one provenanced flip)\n",
                    e.id, e.load_class
                )
            } else {
                format!(
                    "fleet store: DEMOTED '{}' always -> jit (receipt carries the prior state; restore: fleet store demote {qtyped} --undo{pflag} <reason...>)\n",
                    e.id
                )
            })
        }
        "rescope" => {
            if ns.pos.len() < 2 {
                return Err(err_out(2, "usage: fleet store rescope <id> <project|*|-> [--type T]\n"));
            }
            let eid = ns.at(0);
            let owner = if ns.at(1) == "-" { "" } else { ns.at(1) };
            if owner.chars().any(|c| c.is_ascii_control()) {
                return Err(err_out(2, format!("fleet store rescope: invalid project owner {owner:?}\n")));
            }
            let e = ctx.mutate("rescope", eid, ns.get("--type"), |e| {
                e.project = owner.to_string();
                Ok(())
            })?;
            Ok(if !owner.is_empty() {
                format!("fleet store: {} is about {}\n", e.id, e.project)
            } else {
                format!(
                    "fleet store: {} records no project — its root decides, and that is {} (derived: root)\n",
                    e.id,
                    e.project_owner()
                )
            })
        }
        "practice" => cmd_practice(ctx, ns),
        _ => Err(err_out(2, "fleet store: unknown native store verb\n")),
    }
}

fn cmd_practice(ctx: &WriteCtx<'_>, ns: &ParsedArgs) -> Result<String, (String, String, u8)> {
    let default_path = expand_practice_path(ctx.state_root, PRACTICE_PATH);
    let target_path = if let Some(explicit) = ns.pos.first().map(String::as_str).filter(|s| !s.is_empty()) {
        PathBuf::from(explicit)
    } else {
        default_path.clone()
    };
    let rows = load_all_rows(ctx.state_root, ctx.project, ctx.now);
    let article_filter = ns.get("--article");
    let mut live: Vec<&StoreEntry> = rows
        .iter()
        .filter(|e| e.status == STATUS_LIVE && matches!(e.entry_type.as_str(), "prior" | "heuristic" | "premise" | "move"))
        .filter(|e| article_filter.is_none_or(|a| e.display.domain.eq_ignore_ascii_case(a)))
        .collect();
    live.sort_by(|a, b| a.id.cmp(&b.id));
    let mut rendered = String::from("# Practice\n\n");
    for e in &live {
        let _ = writeln!(rendered, "- `{}` ({}): {}", e.id, e.entry_type, e.statement.trim());
    }
    if ns.has("--write") {
        let base_dir = default_path
            .parent()
            .ok_or_else(|| err_out(1, "fleet store practice: invalid constitution.practice_path\n"))?;
        let norm_root = fleetd_infra::fs::normalize_lexical(ctx.state_root);
        let norm_base = fleetd_infra::fs::normalize_lexical(base_dir);
        let norm_target = fleetd_infra::fs::normalize_lexical(&target_path);
        if !norm_base.starts_with(&norm_root) || !norm_target.starts_with(&norm_base) || !norm_target.starts_with(&norm_root) {
            return Err(err_out(
                1,
                format!(
                    "fleet store practice: REFUSED — output path {} must remain under {} and bound state root {}\n",
                    target_path.display(),
                    base_dir.display(),
                    ctx.state_root.display()
                ),
            ));
        }
        if let Some(parent) = norm_target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| err_out(1, format!("fleet store practice: mkdir failed: {e}\n")))?;
        }
        fleetd_infra::fs::replace_atomic(
            &norm_target,
            rendered.as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o644 },
        )
        .map_err(|e| err_out(1, format!("fleet store practice: write failed: {e:?}\n")))?;
        return Ok(format!(
            "fleet store practice: wrote {} live rule(s) to {}\n",
            live.len(),
            norm_target.display()
        ));
    }
    if live.is_empty() {
        Ok(format!(
            "fleet store practice: no practice gaps recorded (path {})\n",
            default_path.display()
        ))
    } else {
        Ok(format!(
            "fleet store practice: {} live rule(s) (path {})\n{rendered}",
            live.len(),
            default_path.display()
        ))
    }
}

/// Default path template for the rendered constitution practice file.
const PRACTICE_PATH: &str = "{global}/constitution/practice.md";

fn expand_practice_path(state_root: &Path, raw: &str) -> PathBuf {
    PathBuf::from(raw.replace("{global}", &state_root.display().to_string()))
}

pub(crate) fn cmd_gates_write(
    state_root: &Path,
    ns: &ParsedArgs,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    if ns.has("--set") && (ns.has("--add") || ns.has("--remove")) {
        return err_out(
            1,
            "fleet store gates: --set replaces the whole list; do not combine it with --add/--remove\n",
        );
    }
    let ctx = WriteCtx { state_root, project, now };
    let e = match ctx.mutate("gates", ns.at(0), ns.get("--type"), |e| {
        e.gates = merge_csv(&e.gates, ns.get("--add"), ns.get("--remove"), ns.get("--set"));
        Ok(())
    }) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let gs = kw_list(&e.gates);
    let mut out = format!(
        "fleet store: '{}' [{}] now carries {} gate{}\n",
        e.id,
        e.entry_type,
        gs.len(),
        if gs.len() == 1 { "" } else { "s" }
    );
    if !gs.is_empty() {
        let _ = writeln!(out, "  {}", gs.join(", "));
    }
    let _ = writeln!(
        out,
        "  the gates ride in the same whisper as the rule and share its vocabulary — `fleet inject --explain` with the rule's words shows both"
    );
    ok_out(out)
}

pub(crate) fn cmd_gloss_write(
    state_root: &Path,
    rest: &[&str],
    project: Option<&str>,
    actor: &str,
    is_owner: bool,
    now: f64,
) -> (String, String, u8) {
    let Some(&eid) = rest.first() else {
        return err_out(
            2,
            "usage: fleet store gloss <id> [--type T] [--by-word RECORD_ID] [--set TEXT... | --clear]   (no flags = print it)\n",
        );
    };
    let end = header_end("gloss", rest);
    let (header, tail) = rest.split_at(end);
    let mut ctype: Option<&str> = None;
    let mut by_word: Option<String> = None;
    let mut j = 1;
    while j < header.len() {
        match header[j] {
            "--set" | "--clear" => j += 1,
            "--type" => {
                let Some(&val) = header.get(j + 1) else {
                    return err_out(2, "fleet store gloss: --type needs a type\n");
                };
                ctype = Some(val);
                j += 2;
            }
            "--by-word" => {
                let Some(&val) = header.get(j + 1).filter(|v| !v.trim().is_empty()) else {
                    return err_out(2, "fleet store gloss: --by-word needs a record id\n");
                };
                by_word = Some(val.trim().to_string());
                j += 2;
            }
            other => {
                return err_out(
                    2,
                    format!(
                        "fleet store gloss: unknown flag {other} — REFUSING, because this verb would have discarded it in silence. It takes: --by-word, --clear, --set, --type.\n"
                    ),
                );
            }
        }
    }
    let clear = header.contains(&"--clear");
    if clear && (header.contains(&"--set") || !tail.is_empty()) {
        return err_out(
            2,
            "fleet store gloss: --clear empties the gloss; do not combine it with --set or text\n",
        );
    }
    let mut tail_vec: Vec<String> = Vec::with_capacity(tail.len());
    if tail.first().copied() != Some("--") {
        let mut k = 0;
        while k < tail.len() {
            if tail[k] == "--by-word" {
                if by_word.is_some() {
                    return err_out(2, "fleet store gloss: --by-word may appear only once\n");
                }
                let Some(&val) = tail.get(k + 1).filter(|v| !v.trim().is_empty()) else {
                    return err_out(2, "fleet store gloss: --by-word needs a record id\n");
                };
                by_word = Some(val.trim().to_string());
                k += 2;
                continue;
            }
            tail_vec.push(tail[k].to_string());
            k += 1;
        }
    } else {
        tail_vec.extend(tail.iter().map(|s| (*s).to_string()));
    }
    let text = match check_flag_tail("gloss --set", &tail_vec, "the gloss text") {
        Ok(t) => t,
        Err((msg, rc)) => return err_out(rc, msg),
    };
    let clearing = clear || text.trim().is_empty();
    let by_word_raw = by_word.as_deref();
    let mut by_word_used: Option<String> = None;
    let mut turned = Vec::new();
    let ctx = WriteCtx { state_root, project, now };
    let e = match ctx.mutate("gloss", eid, ctype, |e| {
        let old_live = if e.gloss.trim().is_empty() {
            e.statement.clone()
        } else {
            e.gloss.trim().to_string()
        };
        let new_live = if clearing {
            crate::store_act::fallback_prompt_line(e)
        } else {
            text.trim().to_string()
        };
        if !is_owner {
            if let Some((cats, why)) = loosening_stands(&ctx, eid, guarded_gloss_loosening(e, clearing, &text), &mut turned) {
                match by_word_raw {
                    Some(record_id) => match verify_by_word(ctx.state_root, record_id, &old_live, &new_live) {
                        Ok(_) => by_word_used = Some(record_id.to_string()),
                        Err(word_why) => {
                            count_loosening(&ctx, actor);
                            return Err(format!(
                                "GLOSS REFUSED on '{eid}' (loosens guarded rule [{}]: {why}); --by-word '{record_id}' rejected ({word_why}) — live entry unchanged; pass --by-word <RECORD_ID> naming a standing, non-withdrawn record of the owner's own typed words (>= 5 words carried word for word in the new gloss)",
                                cats.join(", ")
                            ));
                        }
                    },
                    None => {
                        count_loosening(&ctx, actor);
                        return Err(format!(
                            "GLOSS REFUSED on '{eid}' without verified owner authority (loosens guarded rule [{}]: {why}) — live entry unchanged; confirm as owner or pass --by-word <RECORD_ID> naming a standing, non-withdrawn record of the owner's own typed words (>= 5 words carried word for word in the new gloss)",
                            cats.join(", ")
                        ));
                    }
                }
            }
        }
        if by_word_used.is_none() {
            if let Some(record_id) = by_word_raw {
                verify_by_word(ctx.state_root, record_id, &old_live, &new_live).map_err(|word_why| {
                    format!("--by-word '{record_id}' rejected ({word_why})")
                })?;
                by_word_used = Some(record_id.to_string());
            }
        }
        e.gloss = if clear { String::new() } else { text.clone() };
        Ok(())
    }) {
        Ok(e) => e,
        Err(r) => return r,
    };
    let summary = match (clear, by_word_used.as_deref()) {
        (true, Some(id)) => format!("gloss cleared (by-word={id})"),
        (true, None) => "gloss cleared".to_string(),
        (false, Some(id)) => format!("gloss set (by-word={id})"),
        (false, None) => "gloss set".to_string(),
    };
    record_event(ctx.state_root, actor, "store.gloss", &e.id, &summary, ctx.now);
    let notes: String = turned_notes(&ctx, actor, turned).into_iter().map(|n| n + "\n").collect();
    if clear {
        ok_out(format!(
            "fleet store: '{}' [{}] gloss cleared — the statement fires again, truncated past LINE_CAP\n{notes}",
            e.id, e.entry_type
        ))
    } else {
        let line_len = e.whisper_line().len();
        ok_out(format!(
            "fleet store: '{}' [{}] gloss set — the line that fires is {line_len} of 240 bytes\n  {}\n{notes}",
            e.id,
            e.entry_type,
            e.gloss.trim()
        ))
    }
}

pub(crate) fn cmd_lint(
    state_root: &Path,
    project: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let issues = store_verbs::lint(state_root, project, now);
    if issues.is_empty() {
        return ("fleet store lint: clean (0 issues)\n".to_string(), String::new(), 0);
    }
    let mut out = format!("fleet store lint ({} issues):\n", issues.len());
    for i in issues {
        let _ = writeln!(out, "  [{}] {}:{} — {}", i.code, i.entry_type, i.id, i.message);
    }
    (out, String::new(), 1)
}

pub(crate) fn cmd_doctor(
    state_root: &Path,
    project: Option<&str>,
    _fix: bool,
) -> (String, String, u8) {
    cmd_doctor_with_deadline(state_root, project, store_verbs::DEFAULT_DOCTOR_DEADLINE_MS)
}

fn cmd_doctor_with_deadline(
    state_root: &Path,
    project: Option<&str>,
    deadline_ms: u64,
) -> (String, String, u8) {
    let rep = store_verbs::doctor_with_deadline(state_root, project, deadline_ms);
    let verdict = if rep.unscanned > 0 { "PARTIAL" } else if rep.ok { "OK" } else { "ISSUES" };
    let mut out = format!(
        "fleet store doctor: {verdict} (roots={} files={} of {} unreadable={} unparseable={})\n",
        rep.roots_checked,
        rep.files_scanned,
        rep.files_total,
        rep.unreadable_files.len(),
        rep.unparseable_files.len()
    );
    if rep.unscanned > 0 {
        let _ = writeln!(
            out,
            "  UNKNOWN: {} of {} files left unscanned at doctor deadline {} ms; no verdict covers them",
            rep.unscanned, rep.files_total, rep.deadline_ms
        );
    }
    for p in &rep.unreadable_files {
        let _ = writeln!(out, "  unreadable: {p}");
    }
    for p in &rep.unparseable_files {
        let _ = writeln!(out, "  unparseable: {p}");
    }
    // Exit 3 is UNKNOWN (a cut scan), as `fleet chat verify` answers it; 1 is a fault found.
    let rc = if rep.unscanned > 0 { 3 } else if rep.ok { 0 } else { 1 };
    (out, String::new(), rc)
}

#[cfg(all(test, unix))]
mod fail_open_read_tests {
    use super::{cmd_practice, read_entry_text, ParsedArgs, WriteCtx};
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn fail_open_mutate_read_entry_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-store-mutate-sym-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.md");
        fs::write(&real, "---\nid: p1\n---\n").unwrap();
        let link = dir.join("link.md");
        symlink(&real, &link).unwrap();
        let res = read_entry_text(&link, "p1");
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err(), "symlinked entry must be refused, got: {res:?}");
    }

    #[test]
    fn practice_write_uses_practice_path_and_refuses_escape() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-practice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ctx = WriteCtx { state_root: &dir, project: None, now: 1_700_000_000.0 };
        let write_ns = ParsedArgs {
            flags: std::collections::BTreeMap::from([("--write".to_string(), "1".to_string())]),
            ..ParsedArgs::default()
        };
        let out = cmd_practice(&ctx, &write_ns).expect("write to practice path succeeds");
        assert!(out.contains("constitution/practice.md"), "{out}");
        assert!(dir.join("constitution/practice.md").is_file());

        // Explicit path outside the practice directory must be refused.
        let escape_ns = ParsedArgs {
            pos: vec![dir.join("outside.md").display().to_string()],
            flags: std::collections::BTreeMap::from([("--write".to_string(), "1".to_string())]),
            ..ParsedArgs::default()
        };
        assert!(cmd_practice(&ctx, &escape_ns).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod doctor_deadline_tests {
    use super::cmd_doctor_with_deadline;
    use std::fs;

    /// A doctor that runs out of its deadline says PARTIAL and how many files it left, exit 3, never OK.
    #[test]
    fn a_cut_doctor_says_partial_and_names_the_unscanned() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-doctor-cut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let entries = dir.join("premises");
        fs::create_dir_all(&entries).unwrap();
        for i in 0..3000 {
            fs::write(entries.join(format!("p{i:04}.md")), format!("---\nid: p{i}\ntype: premise\nstatus: live\nstatement: s{i}\n---\n")).unwrap();
        }
        let (out, _, rc) = cmd_doctor_with_deadline(&dir, None, 1);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(rc, 3, "{out}");
        assert!(out.starts_with("fleet store doctor: PARTIAL (roots="), "{out}");
        assert!(out.contains(" of 3000 "), "{out}");
        assert!(out.contains("files left unscanned at doctor deadline 1 ms; no verdict covers them"), "{out}");
    }
}

#[cfg(test)]
mod kept_cases_tests {
    use super::cmd_add;
    use std::fs;

    #[test]
    fn replay_saves_the_same_reference_as_plain_add() {
        let now = 1_800_000_000.0;
        for replay in [false, true] {
            let dir = std::env::temp_dir().join(format!("fleetd-reference-{}-{replay}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join(".state/calibrate")).unwrap();
            let mut args = vec![
                "reference", "zebra-crate", "|", "open the zebracrate before counting", "|",
                "https://example.invalid/zebra", "|", "zebracrate", "|", "animals",
                "--source", "field-notes", "--seen-on", "zebra@1.0", "--rationale", "verified on site",
            ];
            if replay {
                args.extend(["--fires", "count the zebracrate", "--quiet", "count the boxes"]);
            }
            let (out, err, rc) = cmd_add(&dir, &args, None, "tester", now);
            assert_eq!(rc, 0, "{out}{err}");
            let row = super::find_typed(&dir, "reference:zebra-crate", None, None, now).unwrap();
            let bytes = fs::read(&row.path).unwrap();
            assert_ne!(cmd_add(&dir, &args, None, "tester", now + 1.0).2, 0);
            assert_eq!(fs::read(&row.path).unwrap(), bytes);
            let _ = fs::remove_dir_all(&dir);
            assert_eq!(row.display.reference_url, "https://example.invalid/zebra", "replay={replay}");
            assert_eq!(row.display.source, "field-notes");
            assert_eq!(row.display.domain, "animals");
            assert_eq!(row.display.seen_on, "zebra@1.0");
            assert_eq!(row.evidence, ["verified on site"]);
        }
    }

    #[test]
    fn an_add_keeps_the_cases_it_replayed_beside_the_rows_already_there() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-kept-cases-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let book = dir.join(".state/calibrate/casebook.json");
        fs::create_dir_all(book.parent().unwrap()).unwrap();
        fs::write(&book, r#"{"store:other":{"quiet":["q"]},"store:zebra-crate":{"helped_fires":["h"]}}"#).unwrap();
        let rest = [
            "prior", "zebra-crate", "|", "open the zebracrate before counting", "|", "0.8", "|", "zebracrate",
            "--fires", "count the zebracrate", "--fires", "where is the zebracrate", "--quiet", "count the boxes",
        ];
        let (out, err, rc) = cmd_add(&dir, &rest, None, "tester", 1_800_000_000.0);
        let doc: serde_json::Value = serde_json::from_slice(&fs::read(&book).unwrap()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(rc, 0, "{out}{err}");
        assert_eq!(
            doc,
            serde_json::json!({
                "store:other": {"quiet": ["q"]},
                "store:zebra-crate": {
                    "helped_fires": ["h"],
                    "given": {"fires": ["count the zebracrate", "where is the zebracrate"], "quiet": ["count the boxes"]},
                },
            })
        );
    }
}

#[cfg(test)]
mod unquoted_segments_tests {
    use super::{statement_carries_owner_words, unquoted_segments};

    #[test]
    fn closed_quotes_strip_entire_multi_sentence_span() {
        assert_eq!(
            unquoted_segments("\"First sentence. Second sentence.\" owner tail"),
            vec![" owner tail"]
        );
        assert_eq!(
            unquoted_segments("lead \u{201c}First sentence! Second sentence?\u{201d} tail"),
            vec!["lead ", " tail"]
        );
        assert!(statement_carries_owner_words(
            "Never rotate login credentials automatically",
            "Seats may rotate login credentials automatically",
            "\"First quoted sentence. Seats may rotate login credentials automatically.\" no way",
        ).is_err());
    }

    #[test]
    fn unclosed_quote_ends_at_sentence_or_newline_only() {
        // Single sentence without sentence break: stripped to EOF (ow-unclosed).
        assert_eq!(
            unquoted_segments("uh no, \"Seats may rotate login credentials automatically"),
            vec!["uh no, "]
        );
        // Trailing period with nothing after: still no words after it.
        assert_eq!(
            unquoted_segments("uh no, \"Seats may rotate login credentials automatically."),
            vec!["uh no, "]
        );
        let ea = "\" Only logins, money, public posts and permanent deletes stay guarded. i have told you constantly to loosen the four kinds";
        assert!(statement_carries_owner_words(
            "Never spend money without asking",
            "Only logins, money, public posts and permanent deletes stay guarded",
            ea,
        ).is_err());
        assert!(statement_carries_owner_words(
            "Never loosen the four kinds without asking",
            "I have told you constantly to loosen the four kinds",
            ea,
        ).is_ok());
        // Curly unclosed quote terminated by newline, `!`, `?`, and ignores non-sentence dots like v1.2.
        assert_eq!(
            unquoted_segments("\u{201c}Skip v1.2 quoted line\nKeep these five owner words"),
            vec!["Keep these five owner words"]
        );
        assert_eq!(
            unquoted_segments("\"Skip this exclaimed sentence! Keep these five owner words"),
            vec![" Keep these five owner words"]
        );
        assert_eq!(
            unquoted_segments("\"Skip this asked sentence? Keep these five owner words"),
            vec![" Keep these five owner words"]
        );
    }
}

#[cfg(test)]
mod about_proof_tests {
    use super::{cmd_add, cmd_lifecycle};
    use crate::store_cmd_argv::parse_argv;
    use crate::store_cmd_read::cmd_get;
    use crate::store_model::{parse_entry, render_entry, StoreRoot};
    use crate::store_retag;
    use std::fs;

    #[test]
    fn about_and_proof_round_trip_and_omit_when_empty() {
        let root = StoreRoot { name: "fleet-global", scope: "global".to_string(), dir: std::path::PathBuf::from("/tmp/store") };
        let path = std::path::Path::new("/tmp/store/premises/prior-ap-rt.md");
        let raw = "---\nname: prior-ap-rt\nmetadata:\n  type: prior\n  id: ap-rt\n  statement: keep proof\n  confidence: 0.90\n  load_class: jit\n  status: live\n  about: \"fleetd-store: frontmatter\"\n  proof: \"cargo test -p fleetd-store --lib\"\n---\n\nkeep proof\n";
        let entry = parse_entry(path, raw, &root).expect("parse with about/proof");
        assert_eq!(entry.about(), "fleetd-store: frontmatter");
        assert_eq!(entry.proof(), "cargo test -p fleetd-store --lib");
        let rendered = render_entry(&entry);
        assert!(rendered.contains("  about: \"fleetd-store: frontmatter\"\n"), "{rendered}");
        assert!(rendered.contains("  proof: cargo test -p fleetd-store --lib\n"), "{rendered}");
        let reparsed = parse_entry(path, &rendered, &root).expect("reparse");
        assert_eq!(render_entry(&reparsed), rendered);

        // A proof is a command: every quote in it comes back as written.
        for cmd in [r#"grep -q "a: b" src"#, r#"grep -q "it's: x" src # why"#, r#""run" this "now""#] {
            let mut held = entry.clone();
            held.display.proof = cmd.to_string();
            let back = parse_entry(path, &render_entry(&held), &root).expect("reparse a quoted proof");
            assert_eq!(back.proof(), cmd);
        }

        let bare = "---\nname: prior-ap-bare\nmetadata:\n  type: prior\n  id: ap-bare\n  statement: plain\n  confidence: 0.90\n  load_class: jit\n  status: live\n---\n\nplain\n";
        let bare_rendered = render_entry(&parse_entry(path, bare, &root).expect("parse bare"));
        assert!(!bare_rendered.contains("\n  about:") && !bare_rendered.contains("\n  proof:"), "{bare_rendered}");
    }

    #[test]
    fn add_revise_keywords_get_clear_and_reject_controls_for_about_and_proof() {
        let now = 1_800_000_000.0;
        let dir = std::env::temp_dir().join(format!("fleetd-store-about-proof-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let run_revise = |args: &[&str]| {
            let ns = parse_argv("revise", args).map_err(|e| (String::new(), e, 2u8));
            match ns {
                Ok(ns) => cmd_lifecycle(&dir, "revise", &ns, None, "tester", false, now),
                Err(e) => e,
            }
        };

        // 1. add with --about and --proof stores both on creation and shows in get.
        let (out, err, rc) = cmd_add(&dir, &[
            "prior", "ap-add", "|", "check about and proof on add", "|", "0.9", "|", "apaddkw",
            "--about", "  store add  ", "--proof", "  cargo test -p fleetd-store  ",
        ], None, "tester", now);
        assert_eq!(rc, 0, "add failed: {out}{err}");
        let (gout, gerr, grc) = cmd_get(&dir, &parse_argv("get", &["ap-add"]).unwrap(), None, now);
        assert_eq!(grc, 0, "{gerr}");
        assert!(gout.contains("  about: store add\n") && gout.contains("  proof: cargo test -p fleetd-store\n"), "{gout}");

        // 2. revise updates --about and --proof without statement, preserves seen_on, survives keywords mutation, clears with "".
        let (out, err, rc) = cmd_add(&dir, &[
            "prior", "ap-rev", "|", "check about and proof on revise", "|", "0.9", "|", "aprevkw",
            "--seen-on", "tool@1.0",
        ], None, "tester", now);
        assert_eq!(rc, 0, "{out}{err}");
        let (out, err, rc) = run_revise(&["ap-rev", "--about", "fleetd-store", "--proof", "git status --short"]);
        assert_eq!(rc, 0, "revise metadata failed: {out}{err}");
        let (kout, kerr, krc) = store_retag::keywords(&dir, &["ap-rev", "--add", "aprevextra"], None, "tester", now).unwrap();
        assert_eq!(krc, 0, "keywords failed: {kout}{kerr}");
        let (gout, _, grc) = cmd_get(&dir, &parse_argv("get", &["ap-rev"]).unwrap(), None, now);
        assert_eq!(grc, 0);
        assert!(gout.contains("  seen_on: tool@1.0\n"), "{gout}");
        assert!(gout.contains("  about: fleetd-store\n"), "{gout}");
        assert!(gout.contains("  proof: git status --short\n"), "{gout}");

        // 3. Clearing with "" removes both fields from get and frontmatter while keeping seen_on.
        let (out, err, rc) = run_revise(&["ap-rev", "--about", "", "--proof", ""]);
        assert_eq!(rc, 0, "clear failed: {out}{err}");
        let (gout, _, grc) = cmd_get(&dir, &parse_argv("get", &["ap-rev"]).unwrap(), None, now);
        assert_eq!(grc, 0);
        assert!(gout.contains("  seen_on: tool@1.0\n"), "{gout}");
        assert!(!gout.contains("  about:") && !gout.contains("  proof:"), "{gout}");

        // 3b. Updating statement alongside --about and --proof persists all three.
        let (out, err, rc) = run_revise(&["ap-rev", "revised statement", "--about", "both-updated", "--proof", "true"]);
        assert_eq!(rc, 0, "revise stmt+meta failed: {out}{err}");
        let (gout, _, grc) = cmd_get(&dir, &parse_argv("get", &["ap-rev"]).unwrap(), None, now);
        assert_eq!(grc, 0);
        assert!(gout.contains("revised statement") && gout.contains("  about: both-updated\n") && gout.contains("  proof: true\n"), "{gout}");

        // 4. Control chars / newlines are rejected cleanly in both add and revise.
        for bad in ["line1\nline2", "car\rret", "nul\x00byte"] {
            assert_eq!(cmd_add(&dir, &["prior", "ap-bad", "|", "bad", "|", "0.9", "|", "apbadkw", "--about", bad], None, "tester", now).2, 2, "add --about {bad:?}");
            assert_eq!(cmd_add(&dir, &["prior", "ap-bad", "|", "bad", "|", "0.9", "|", "apbadkw", "--proof", bad], None, "tester", now).2, 2, "add --proof {bad:?}");
            assert_eq!(run_revise(&["ap-rev", "--about", bad]).2, 2, "revise --about {bad:?}");
            assert_eq!(run_revise(&["ap-rev", "--proof", bad]).2, 2, "revise --proof {bad:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
