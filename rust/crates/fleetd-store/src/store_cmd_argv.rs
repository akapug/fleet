
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlagKind {
    Switch,
    One,
    Rest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TailPolicy {
    None,
    Guarded,
    Literal,
}

pub(crate) struct VerbSpec {
    pub flags: &'static [(&'static str, FlagKind)],
    pub pos: usize,
    pub tail: TailPolicy,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedArgs {
    pub flags: BTreeMap<String, String>,
    pub pos: Vec<String>,
    pub tail: String,
    pub tail_tokens: Vec<String>,
}

impl ParsedArgs {
    pub fn has(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }

    pub fn at(&self, idx: usize) -> &str {
        self.pos.get(idx).map(String::as_str).unwrap_or("")
    }
}

impl VerbSpec {
    fn flag_kind(&self, name: &str) -> Option<FlagKind> {
        self.flags.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
    }
}

const fn spec(flags: &'static [(&'static str, FlagKind)], pos: usize, tail: TailPolicy) -> VerbSpec {
    VerbSpec { flags, pos, tail }
}

pub(crate) fn verb_spec(cmd: &str) -> Option<VerbSpec> {
    use FlagKind::{One, Rest, Switch};
    use TailPolicy::{Guarded, Literal, None as NoTail};
    let s = match cmd {
        "list" => spec(&[("--all", Switch), ("--candidates", Switch), ("--retire-queue", Switch), ("--type", One), ("--unread", Switch)], 0, NoTail),
        "get" => spec(&[], 1, NoTail),
        "resolve" => spec(&[("--act", Switch)], 0, Literal),
        "pinned" => spec(&[("--stats", Switch)], 0, NoTail),
        "keywords" => spec(&[
            ("--add", One), ("--entry-path", One), ("--expect", One), ("--inspect-operation", Switch),
            ("--json", Switch), ("--operation", One), ("--remove", One), ("--set", One),
            ("--state-root", One), ("--type", One), ("--undo-operation", One),
        ], 1, NoTail),
        "gates" => spec(&[("--add", One), ("--remove", One), ("--set", One), ("--type", One)], 1, NoTail),
        "counts" => spec(&[], 0, NoTail),
        "events" => spec(&[("--limit", One)], 0, NoTail),
        "lint" => spec(&[("--all", Switch)], 0, NoTail),
        "gloss" => spec(&[("--by-word", One), ("--clear", Switch), ("--set", Rest), ("--type", One)], 1, NoTail),
        "doctor" => spec(&[("--fix", Switch)], 0, NoTail),
        "miss" => spec(&[
            ("--artifact", One), ("--claimer", One), ("--owner", One), ("--said", One),
            ("--scope", One), ("--side-artifact", One), ("--transcript", One), ("--turn", One),
        ], 0, NoTail),
        "noise" => spec(&[("--all", Switch), ("--json", Switch)], 0, NoTail),
        "whispers" => spec(&[("--hours", One), ("--json", Switch), ("--seat", One), ("--stats", Switch)], 0, NoTail),
        "coverage" => spec(&[("--json", Switch), ("--store", Switch)], 0, NoTail),
        "revise" => spec(&[("--about", One), ("--by-word", One), ("--drop", Switch), ("--proof", One), ("--record-existing", Switch), ("--seen-on", One), ("--type", One), ("--undo", Switch)], 1, Guarded),
        "confirm" => spec(&[("--by-word", One), ("--edit", Rest), ("--force-new", Switch), ("--rescope", Switch), ("--type", One)], 1, NoTail),
        "reject" => spec(&[("--type", One)], 1, Literal),
        "xrev-clear" => spec(&[("--by", One), ("--force-new", Switch), ("--type", One)], 1, NoTail),
        "practice" => spec(&[("--article", One), ("--write", Switch)], 0, Guarded),
        "warrant" => spec(&[("--type", One)], 1, Literal),
        "evidence" | "supersede" => spec(&[], 3, Literal),
        "retire" => spec(&[], 2, Literal),
        "retract" => spec(&[("--owner-said", One)], 2, Literal),
        "demote" => spec(&[("--undo", Switch)], 1, Literal),
        "pin" => spec(&[], 1, Literal),
        "rescope" => spec(&[("--type", One)], 2, NoTail),
        "share" => spec(
            &[
                ("--as", One),
                ("--because", One),
                ("--census", Switch),
                ("--fires", One),
                ("--folder", One),
                ("--force", Switch),
                ("--json", Switch),
                ("--keywords", One),
                ("--quiet", One),
            ],
            1,
            NoTail,
        ),
        _ => return None,
    };
    Some(s)
}

pub(crate) fn is_writecmd_verb(cmd: &str) -> bool {
    matches!(
        cmd,
        "revise" | "confirm" | "reject" | "xrev-clear" | "practice" | "warrant"
            | "evidence" | "supersede" | "retire" | "retract" | "demote" | "pin" | "rescope"
    )
}

pub(crate) fn project_flag(project: Option<&str>) -> String {
    project
        .filter(|p| !p.trim().is_empty())
        .map(|p| format!(" --project {}", fleetd_infra::shell::quote(p)))
        .unwrap_or_default()
}

pub(crate) fn usage(cmd: &str) -> Option<String> {
    let spec = verb_spec(cmd)?;
    let mut parts: Vec<String> = vec![format!("usage: fleet store {cmd}")];
    let words: &[&str] = match cmd {
        "evidence" => &["<ts>", "<id>", "<delta>"],
        "supersede" => &["<ts>", "<old-id>", "<new-id>"],
        "retire" | "retract" => &["<ts>", "<id>"],
        "rescope" => &["<id>", "<project|*|->"],
        "share" => &["<memory-lesson|path>"],
        _ if spec.pos == 1 => &["<id>"],
        _ => &[],
    };
    parts.extend(words.iter().map(|w| w.to_string()));
    let has_tail = spec.tail != TailPolicy::None;
    let mut opts: Vec<String> = spec
        .flags
        .iter()
        .map(|(flag, kind)| if *kind == FlagKind::Switch { format!("[{flag}]") } else { format!("[{flag} V]") })
        .collect();
    opts.sort();
    let tail_first = !matches!(cmd, "pin" | "demote");
    if tail_first && has_tail {
        parts.push("<text...>".to_string());
    }
    parts.extend(opts);
    parts.push("[--project P]".to_string());
    if !tail_first && has_tail {
        parts.push("<text...>".to_string());
    }
    let mut out = parts.join(" ");
    if cmd == "revise" {
        out.push_str("\n  <id> accepts bare id or <type>:<id>; a premise written by `add premise` is stored as prior (use prior:<id>, premise:<id>, or --type prior|premise).");
    }
    if matches!(cmd, "revise" | "confirm" | "gloss") {
        out.push_str("\n  --by-word RECORD_ID requires a standing owner-words record whose own typed words (at least 5 words) appear word for word in the new statement. The words of a record are never enough by themselves for a real payment, a login, or a deletion; this verb only changes a rule's text.");
    }
    Some(out)
}

pub(crate) fn header_end(cmd: &str, rest: &[&str]) -> usize {
    if !matches!(cmd, "pin" | "demote" | "gloss" | "reject" | "confirm") {
        return rest.iter().position(|w| *w == "--").unwrap_or(rest.len());
    }
    let spec = verb_spec(cmd);
    let flag_kind = |tok: &str| -> Option<FlagKind> {
        if tok == "--project" {
            Some(FlagKind::One)
        } else {
            spec.as_ref().and_then(|s| s.flag_kind(tok))
        }
    };
    let mut i = 0;
    let mut positional = false;
    while i < rest.len() {
        let tok = rest[i];
        if tok == "--" || (matches!(cmd, "reject" | "confirm") && tok == "--edit") {
            return i;
        }
        if let Some(kind) = flag_kind(tok) {
            i += if kind == FlagKind::One { 2 } else { 1 };
        } else if tok.starts_with("--") {
            i += 1;
        } else if !positional {
            positional = true;
            i += 1;
        } else {
            return i;
        }
    }
    rest.len()
}

pub(crate) fn parse_argv(cmd: &str, rest: &[&str]) -> Result<ParsedArgs, String> {
    let spec = verb_spec(cmd).ok_or_else(|| "unknown native store verb".to_string())?;
    let has_tail = spec.tail != TailPolicy::None;
    let mut flags: BTreeMap<String, String> = BTreeMap::new();
    let mut pos: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut tail_tokens: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut escaped = false;
    let mut rest_target: Option<String> = None;
    let mut rest_words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        let literal = matches!(cmd, "pin" | "demote" | "reject") && !words.is_empty();
        if !escaped
            && !literal
            && tok == "--"
            && (spec.pos > 0 || has_tail || rest_target.is_some())
        {
            tail_tokens.push(tok.to_string());
            escaped = true;
            i += 1;
            continue;
        }
        let (name, eq, attached) = match tok.split_once('=') {
            Some((l, r)) => (l, true, r),
            None => (tok, false, ""),
        };
        let shape = if escaped || literal { None } else { spec.flag_kind(name) };
        if let Some(kind) = shape {
            if !seen.insert(name.to_string()) {
                return Err(format!("{name} may appear only once"));
            }
            if eq && attached.is_empty() {
                return Err(format!("{name}= needs a value after the equals"));
            }
            match kind {
                FlagKind::Switch => {
                    if eq {
                        return Err(format!("{name} takes no value"));
                    }
                    flags.insert(name.to_string(), "1".to_string());
                    i += 1;
                    continue;
                }
                FlagKind::Rest => {
                    if eq {
                        return Err(format!(
                            "{name} takes its value as the remaining arguments, not with ="
                        ));
                    }
                    rest_target = Some(name.to_string());
                    i += 1;
                    continue;
                }
                FlagKind::One => {
                    if eq {
                        flags.insert(name.to_string(), attached.to_string());
                        i += 1;
                        continue;
                    }
                    if i + 1 >= rest.len() || rest[i + 1].starts_with("--") {
                        return Err(format!("{name} needs a value"));
                    }
                    flags.insert(name.to_string(), rest[i + 1].to_string());
                    i += 2;
                    continue;
                }
            }
        }
        if rest_target.is_some() {
            rest_words.push(tok.to_string());
            i += 1;
            continue;
        }
        let filled = has_tail && pos.len() >= spec.pos;
        let takes_prose = filled && (spec.tail == TailPolicy::Literal || escaped);
        if !escaped && tok.starts_with("--") && !takes_prose {
            return Err(format!("unknown flag {tok}"));
        }
        if filled {
            words.push(tok.to_string());
            tail_tokens.push(tok.to_string());
        } else {
            pos.push(tok.to_string());
        }
        i += 1;
    }
    if let Some(target) = rest_target {
        flags.insert(target, rest_words.join(" "));
    }
    Ok(ParsedArgs {
        flags,
        pos,
        tail: words.join(" ").trim().to_string(),
        tail_tokens,
    })
}

pub(crate) fn format_parse_error(cmd: &str, err: &str) -> String {
    let mut takes: Vec<&str> = verb_spec(cmd)
        .map(|s| s.flags.iter().map(|(k, _)| *k).collect())
        .unwrap_or_default();
    takes.sort_unstable();
    let suffix = if takes.is_empty() {
        " It takes no flags.".to_string()
    } else {
        format!(" It takes: {}.", takes.join(", "))
    };
    format!("fleet store {cmd}: {err}.{suffix}\n")
}

pub(crate) fn writes(args: &[&str]) -> bool {
    let mut owned: Vec<&str> = args.to_vec();
    if let Some(first) = owned.first().copied() {
        let end = 1 + header_end(first, &owned[1..]);
        if let Some(idx) = owned[..end].iter().position(|w| *w == "--project") {
            if idx + 1 >= owned.len() {
                return false;
            }
            owned.drain(idx..idx + 2);
        }
    }
    let Some((&cmd, rest)) = owned.split_first() else {
        return false;
    };
    if matches!(rest, ["--help"] | ["-h"]) {
        return false;
    }
    if cmd == "add" {
        return true;
    }
    if cmd == "gloss" {
        let end = header_end(cmd, rest);
        return rest[..end].iter().any(|f| matches!(*f, "--set" | "--clear"));
    }
    if !is_writecmd_verb(cmd) && !matches!(cmd, "keywords" | "gates" | "doctor" | "share") {
        return false;
    }
    let Ok(ns) = parse_argv(cmd, rest) else {
        return false;
    };
    match cmd {
        "doctor" => ns.has("--fix"),
        "practice" => ns.has("--write"),
        "share" => !ns.has("--census"),
        "gates" => ["--add", "--remove", "--set"].iter().any(|f| ns.has(f)),
        "warrant" => !ns.tail.trim().is_empty(),
        "keywords" => {
            !ns.has("--inspect-operation")
                && ["--add", "--remove", "--set", "--undo-operation"]
                    .iter()
                    .any(|f| ns.has(f))
        }
        _ => true,
    }
}

pub(crate) fn take_skip<'a>(args: &[&'a str]) -> Result<(usize, Vec<&'a str>), String> {
    let mut out = args.to_vec();
    let Some(idx) = out.iter().position(|w| *w == "--skip") else {
        return Ok((0, out));
    };
    let val = out
        .get(idx + 1)
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| "--skip wants a line count (0 or more)".to_string())?;
    out.drain(idx..idx + 2);
    Ok((val, out))
}

pub(crate) fn text_page(text: &str, budget_bytes: usize, next_cmd: impl Fn(usize) -> String) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut cut = false;
    for line in &lines {
        let raw = line.as_bytes();
        let mut cur = (*line).to_string();
        if out.is_empty() && raw.len() >= budget_bytes {
            let mut end = budget_bytes.min(raw.len());
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            let kept = &line[..end];
            let dropped = raw.len().saturating_sub(kept.len());
            cur = format!(
                "{kept} … [+{dropped} bytes of this line cut at setting chat.read_budget_bytes; | cat prints it whole]"
            );
            cut = true;
        }
        let add = cur.len() + usize::from(!out.is_empty());
        if !out.is_empty() && used + add > budget_bytes {
            break;
        }
        used += add;
        out.push(cur);
    }
    if out.len() == lines.len() {
        return if cut {
            format!("{}\n", out.join("\n"))
        } else {
            text.to_string()
        };
    }
    let rem = lines.len() - out.len();
    let plural = if rem == 1 { "line" } else { "lines" };
    let more = format!(
        "fleet: {rem} {plural} not printed (read budget {budget_bytes}B, setting chat.read_budget_bytes); next: {}",
        next_cmd(out.len())
    );
    out.push(more);
    format!("{}\n", out.join("\n"))
}

pub(crate) fn split_pipe(raw: &str, arity: usize, grammar: &str) -> Result<Vec<String>, String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for c in raw.chars() {
        if esc {
            if c != '|' {
                cur.push('\\');
            }
            cur.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '|' {
            parts.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    if esc {
        cur.push('\\');
    }
    parts.push(cur.trim().to_string());
    if parts.len() > arity {
        return Err(format!(
            "got {} `|` fields, max is {arity} ({grammar}) — escape a literal pipe in the statement as `\\|`",
            parts.len()
        ));
    }
    Ok(parts)
}
