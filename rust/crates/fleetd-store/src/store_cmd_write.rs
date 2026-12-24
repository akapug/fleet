
use crate::events::receipts;
use crate::store_cmd_argv::{header_end, project_flag, split_pipe, ParsedArgs};
use fleetd_infra::shell::quote;
use crate::store_cmd_read::{find_typed, kw_list, merge_csv};
use crate::store_model::{
    cells, load_all_rows, lock_dir, parse_entry, publish_entry, read_host_generic_words,
    scoped_roots, slug, unfuse_keywords, write_entry_cas, Fence, Generic, StoreEntry,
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

const ADD_USAGE: &str = "\
usage: fleet store add <type> <id> | <statement> [| ...] [--source S] [--rationale <text...>] [--candidate] [--pin] [--supersedes <id>]... [--fires <case>]... [--quiet <case>]... [--until <UTC instant|NNh|NNd>]
  prior: <id> | <statement> [| conf [| keywords [| domain]]]
  premise: <id> | <statement> [| keywords [| domain]]
  lexicon: <term> | <definition> [| kind [| keywords [| domain]]]
  heuristic: <id> | <move> [| trigger-csv [| domain]]
  reference: <id> | <summary> [| url [| keywords [| domain]]]
  --pin: mint it already in the pinned lane (load_class=always, pin:true) so every seat sees it at start — the one-step form the memory guard names for filing a base rule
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
            "--source" | "--until" => {
                if !seen.insert(tok) {
                    return Err(format!("{tok} may appear only once"));
                }
                let Some(&val) = tail.get(i + 1) else {
                    return Err(format!("{tok} needs a value"));
                };
                if val.starts_with("--") {
                    return Err(format!("{tok} needs a value before {val}"));
                }
                if val.trim().is_empty() {
                    return Err(format!("{tok} needs a value"));
                }
                if tok == "--source" {
                    out.source = Some(val.to_string());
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

fn parse_until(raw: &str, now: f64) -> Result<String, String> {
    let s = raw.trim();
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

/// The entry a write verb would change and the root it lives in, or the verb's own refusal (`mutate_found`'s and
/// `dry_check`'s one resolve).
fn writable(
    state_root: &Path,
    eid: &str,
    project: Option<&str>,
    types_filter: Option<&[&str]>,
    now: f64,
) -> Result<(PathBuf, crate::store_model::StoreRoot), String> {
    let found = find_typed(state_root, eid, project, types_filter, now)
        .ok_or_else(|| format!("'{eid}' not found"))?;
    let root = scoped_roots(state_root, &BTreeMap::new(), project)
        .into_iter()
        .find(|r| r.name == found.source_root)
        .ok_or_else(|| format!("'{eid}': root {} not in this lens", found.source_root))?;
    Ok((found.path, root))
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
        return err_out(2, ADD_USAGE);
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
        match parse_until(raw_u, now) {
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
        return err_out(2, ADD_USAGE);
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
                let _ = writeln!(err, "                          fleet store confirm {eid}{pflag}  (lands the staged correction under the SAME id)");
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
        && !store_settings::has_premise_warrant(state_root, &src)
    {
        match store_settings::premise_warrant_mode(state_root) {
            PremiseWarrantMode::Refuse => {
                return err_out(
                    1,
                    format!(
                        "fleet store add: premise '{eid}' carries no warrant (source '{src}' is empty, in store.premise_placeholder_sources, or an unfilled <template> slot) — pass --source \"<who, when: their words>\" (or set store.premise_warrant=report)\n{NOTHING_WRITTEN}\n"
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

    if canonical_type == "prior" && store_settings::is_routing_prior(state_root, statement, &keywords) {
        if let Err(msg) = check_routing_prior_rules(
            state_root,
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
    entry.display.domain = domain;
    entry.display.source = src;
    entry.display.reference_url = url;
    entry.display.lexicon_kind = lex_kind;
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
        let req = store_verbs::AddRequest {
            entry_type: canonical_type.to_string(),
            id: entry.id.clone(),
            statement: entry.statement.clone(),
            keywords: entry.keywords.clone(),
            gloss: String::new(),
            gates: String::new(),
            load_class: if opts.pin { "always".to_string() } else { "jit".to_string() },
            status: entry.status.clone(),
            confidence: entry.confidence,
            pin: opts.pin,
            project: project.map(str::to_string),
            valid_until: entry.valid_until.clone(),
            body: String::new(),
        };
        let sup_ids: Vec<String> = sup_targets
            .iter()
            .map(|t| format!("{}:{}", t.entry_type, t.id))
            .collect();
        match store_verbs::add_captured_with_options(
            state_root,
            req,
            &capture,
            &sup_ids,
            opts.force_new,
            now,
        ) {
            Ok((saved, _, r)) => {
                entry.path = saved.path;
                receipt_lines.push(format!(
                    "  capture replay: {}/{} fires reached it, {}/{} quiet stayed silent",
                    r.fires, r.fires, r.quiet, r.quiet
                ));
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
    state_root: &Path,
    confidence: f64,
    valid_until: &str,
    project_scoped: bool,
) -> Result<(), String> {
    let cap = store_settings::routing_confidence_cap(state_root);
    let mut errs = Vec::new();
    if confidence > cap + 1e-9 {
        errs.push(format!(
            "confidence {confidence:.2} exceeds store.routing_confidence_cap ({cap:.2})"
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
    let (min_words, min_probes, min_top_cells) = store_settings::dup_note_thresholds(state_root);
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
            if eid.is_empty() || (stmt.is_empty() && !record_existing) {
                return Err(err_out(
                    2,
                    "usage: fleet store revise <id> <corrected statement...> [--type T] [--record-existing] [--project P]\n  Stages a correction to a LIVE entry; it keeps serving its current statement until `fleet store confirm <id> [--project P]`. --record-existing takes NO statement: it stages the entry's CURRENT body as the revision.\n  <id> accepts bare id or <type>:<id>; a premise written by `add premise` is stored as prior (use prior:<id>, premise:<id>, or --type prior|premise).\n",
                ));
            }
            ctx.mutate("revise", eid, ns.get("--type"), |e| {
                if e.status != STATUS_LIVE {
                    return Err(format!(
                        "'{eid}' is not live (status={}); only live entries accept staged revisions",
                        e.status
                    ));
                }
                let next_stmt = if record_existing {
                    e.statement.clone()
                } else {
                    stmt.to_string()
                };
                if e.entry_type == "prior"
                    && store_settings::is_routing_prior(ctx.state_root, &next_stmt, &e.keywords)
                {
                    check_routing_prior_rules(
                        ctx.state_root,
                        e.confidence,
                        &e.valid_until,
                        e.project_owner() != "*",
                    )?;
                }
                e.display.pending_revision_statement = next_stmt;
                e.display.pending_revision_ts = ts.clone();
                e.display.pending_revision_by = actor.to_string();
                Ok(())
            })?;
            record_event(ctx.state_root, actor, "store.revise", eid, "staged revision", ctx.now);
            let qid = quote(eid);
            let tflag = ns
                .get("--type")
                .map(|t| format!(" --type {}", quote(t)))
                .unwrap_or_default();
            Ok(if record_existing {
                format!(
                    "fleet store: EXISTING BODY STAGED AS THE REVISION on '{eid}' — the entry already serves this text and keeps serving it; nothing is rewritten. Land the receipt with:\n  fleet store confirm {qid}{tflag}{pflag}\n"
                )
            } else {
                format!(
                    "fleet store: REVISION STAGED on '{eid}' — the live entry is UNCHANGED and still firing. Land it with:\n  fleet store confirm {qid}{tflag}{pflag}\n"
                )
            })
        }
        "confirm" => {
            let new_stmt = ns
                .get("--edit")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let eid = ns.pos.join(" ").trim().to_string();
            if eid.is_empty() {
                return Err(err_out(
                    2,
                    "usage: fleet store confirm <id> [--type T] [--edit <new definition...>]\n",
                ));
            }
            let mut notes: Vec<String> = Vec::new();
            let confirmed = ctx.mutate("confirm", &eid, ns.get("--type"), |e| {
                let has_staged = !e.display.pending_revision_statement.is_empty();
                let is_cand_or_prov = matches!(e.status.as_str(), STATUS_CANDIDATE | STATUS_PROVISIONAL);
                if !is_cand_or_prov && !has_staged {
                    return Err(format!(
                        "'{eid}' is not a candidate or provisional entry (status={}), and has no staged revision — use `revise <id> <corrected statement>` to stage one",
                        e.status
                    ));
                }
                if has_staged {
                    let staged_by = e.display.pending_revision_by.clone();
                    let next = new_stmt
                        .clone()
                        .unwrap_or_else(|| e.display.pending_revision_statement.clone());
                    if e.entry_type == "prior"
                        && store_settings::is_routing_prior(ctx.state_root, &next, &e.keywords)
                    {
                        check_routing_prior_rules(
                            ctx.state_root,
                            e.confidence,
                            &e.valid_until,
                            e.project_owner() != "*",
                        )?;
                    }
                    e.statement = next.clone();
                    if e.entry_type == "heuristic" {
                        e.moves = next;
                    }
                    e.display.pending_revision_statement.clear();
                    e.display.pending_revision_ts.clear();
                    e.display.pending_revision_by.clear();
                    if staged_by.is_empty() || actor.is_empty() {
                        let by_a = if staged_by.is_empty() { "an UNIDENTIFIED actor" } else { &staged_by };
                        let by_b = if actor.is_empty() { "an UNIDENTIFIED actor" } else { actor };
                        notes.push(format!(
                            "fleet store: revision staged by {by_a}, confirmed by {by_b} — UNATTRIBUTABLE: an actor on this revision could not be named, so nothing on file shows whether a second hand read it. Treat it as unread until the actor is established"
                        ));
                    }
                } else {
                    if let Some(ref edit) = new_stmt {
                        if e.entry_type == "prior"
                            && store_settings::is_routing_prior(ctx.state_root, edit, &e.keywords)
                        {
                            check_routing_prior_rules(
                                ctx.state_root,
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
                    if !store_settings::has_premise_warrant(ctx.state_root, &e.display.source) {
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
            record_event(ctx.state_root, actor, "store.confirm", &eid, "confirmed", ctx.now);
            let who_str = if actor.is_empty() {
                "ratified by an UNIDENTIFIED caller — this process could not resolve a seat, so the ledger records no actor".to_string()
            } else {
                format!("ratified by {actor}")
            };
            let edited = if new_stmt.is_some() { " (definition edited)" } else { "" };
            let mut out = format!(
                "fleet store: CONFIRMED '{eid}' -> live ({who_str}){edited} - now fires in the JIT lane untagged\n"
            );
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
                let (tag, shown) = if store_settings::has_premise_warrant(ctx.state_root, src) {
                    ("warrant", src)
                } else {
                    ("NO WARRANT", if src.is_empty() { "-" } else { src })
                };
                return Ok(format!("{}:{} source: {shown}  [{tag}]\n", e.entry_type, e.id));
            }
            let warrant = ns.tail.trim();
            if !store_settings::has_premise_warrant(ctx.state_root, warrant) {
                return Err(verb_err(
                    "warrant",
                    format!(
                        "'{warrant}' carries no warrant (empty, in store.premise_placeholder_sources, or an unfilled <template> slot) — pass \"<who, when: their words>\""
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
            let routing_cap = store_settings::routing_confidence_cap(ctx.state_root);
            let e = ctx.mutate("evidence", eid, None, |e| {
                let raw_next = (e.confidence + delta).clamp(0.0, 1.0);
                e.confidence = if delta > 0.0
                    && e.entry_type == "prior"
                    && store_settings::is_routing_prior(ctx.state_root, &e.statement, &e.keywords)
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
    let raw_setting = read_practice_path_setting(ctx.state_root);
    let default_path = expand_practice_path(ctx.state_root, &raw_setting);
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

fn read_practice_path_setting(state_root: &Path) -> String {
    let default = "{global}/constitution/practice.md".to_string();
    let Ok(bytes) = fleetd_infra::fs::read_regular(&state_root.join("settings.json")) else {
        return default;
    };
    let Ok(doc) = fleetd_infra::json::decode::<serde_json::Map<String, serde_json::Value>>(&bytes) else {
        return default;
    };
    doc.get("constitution.practice_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(default)
}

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
    now: f64,
) -> (String, String, u8) {
    let Some(&eid) = rest.first() else {
        return err_out(
            2,
            "usage: fleet store gloss <id> [--type T] [--set TEXT... | --clear]   (no flags = print it)\n",
        );
    };
    let end = header_end("gloss", rest);
    let (header, tail) = rest.split_at(end);
    let mut ctype: Option<&str> = None;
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
            other => {
                return err_out(
                    2,
                    format!(
                        "fleet store gloss: unknown flag {other} — REFUSING, because this verb would have discarded it in silence. It takes: --set, --type.\n"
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
    let tail_vec: Vec<String> = tail.iter().map(|s| (*s).to_string()).collect();
    let text = match check_flag_tail("gloss --set", &tail_vec, "the gloss text") {
        Ok(t) => t,
        Err((msg, rc)) => return err_out(rc, msg),
    };
    let ctx = WriteCtx { state_root, project, now };
    let e = match ctx.mutate("gloss", eid, ctype, |e| {
        e.gloss = if clear { String::new() } else { text.clone() };
        Ok(())
    }) {
        Ok(e) => e,
        Err(r) => return r,
    };
    if clear {
        ok_out(format!(
            "fleet store: '{}' [{}] gloss cleared — the statement fires again, truncated past LINE_CAP\n",
            e.id, e.entry_type
        ))
    } else {
        let line_len = e.whisper_line().len();
        ok_out(format!(
            "fleet store: '{}' [{}] gloss set — the line that fires is {line_len} of 240 bytes\n  {}\n",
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
    fix: bool,
) -> (String, String, u8) {
    let rep = store_verbs::doctor(state_root, project, fix);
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
            "  UNKNOWN: {} of {} files left unscanned at store.doctor_deadline_ms {} ms; no verdict covers them",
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
    fn practice_write_honours_constitution_practice_path_and_refuses_escape() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-practice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"constitution.practice_path": "{global}/custom-const/view.md"}"#,
        ).unwrap();
        let ctx = WriteCtx { state_root: &dir, project: None, now: 1_700_000_000.0 };
        let write_ns = ParsedArgs {
            flags: std::collections::BTreeMap::from([("--write".to_string(), "1".to_string())]),
            ..ParsedArgs::default()
        };
        let out = cmd_practice(&ctx, &write_ns).expect("write to configured practice path succeeds");
        assert!(out.contains("custom-const/view.md"), "{out}");
        assert!(dir.join("custom-const/view.md").is_file());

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
    use super::cmd_doctor;
    use std::fs;

    /// A doctor that runs out of `store.doctor_deadline_ms` says PARTIAL and how many files it left, exit 3, never OK.
    #[test]
    fn a_cut_doctor_says_partial_and_names_the_unscanned() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-doctor-cut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let entries = dir.join("premises");
        fs::create_dir_all(&entries).unwrap();
        for i in 0..3000 {
            fs::write(entries.join(format!("p{i:04}.md")), format!("---\nid: p{i}\ntype: premise\nstatus: live\nstatement: s{i}\n---\n")).unwrap();
        }
        fs::write(dir.join("settings.json"), r#"{"store.doctor_deadline_ms": 1}"#).unwrap();
        let (out, _, rc) = cmd_doctor(&dir, None, false);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(rc, 3, "{out}");
        assert!(out.starts_with("fleet store doctor: PARTIAL (roots="), "{out}");
        assert!(out.contains(" of 3000 "), "{out}");
        assert!(out.contains("files left unscanned at store.doctor_deadline_ms 1 ms; no verdict covers them"), "{out}");
    }
}
