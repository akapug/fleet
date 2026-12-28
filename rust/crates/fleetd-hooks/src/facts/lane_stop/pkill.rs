//! Process-reach (`pkill.*`) and POSIX ERE fact readers.

use std::fs;
use std::path::Path;

use fleetd_infra::fs::read_regular;
use serde_json::{json, Value};

use crate::facts::{is_py_space, LiveFactContext};

pub(crate) fn current_euid() -> Option<u32> {
    Some(fleetd_infra::peer::effective_uid())
}

pub(super) fn read_pkill_euid(_: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(Value::String(current_euid().ok_or("cannot read euid")?.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EreEmpty { Match, NoMatch, Bad, TooBig }

fn is_posix_class(name: &str) -> bool {
    matches!(name, "alnum" | "alpha" | "blank" | "cntrl" | "digit" | "graph" | "lower" | "print" | "punct" | "space" | "upper" | "xdigit")
}

fn parse_ere_bound(pat: &str, open: usize) -> Option<(usize, u64, Option<u64>, bool)> {
    let b = pat.as_bytes();
    let rel = b[open + 1..].iter().position(|&c| c == b'}')?;
    let inner = &pat[open + 1..open + 1 + rel];
    if inner.is_empty()
        || !inner.bytes().all(|c| c.is_ascii_digit() || c == b',')
        || !inner.bytes().any(|c| c.is_ascii_digit())
        || inner.bytes().filter(|&c| c == b',').count() > 1
    {
        return None;
    }
    let (lo_s, hi_s) = inner.split_once(',').map_or((inner, Some(inner)), |(a, c)| (a, (!c.is_empty()).then_some(c)));
    let lo = if lo_s.is_empty() { 0u64 } else { lo_s.parse::<u64>().unwrap_or(u64::MAX) };
    let hi = hi_s.map(|h| h.parse::<u64>().unwrap_or(u64::MAX));
    Some((rel, lo, hi, inner.contains(',')))
}

fn ere_matches_empty(pat: &str) -> EreEmpty {
    fn alt(s: &str, i: &mut usize) -> EreEmpty {
        let (mut res, b) = (seq(s, i), s.as_bytes());
        while *i < b.len() && b[*i] == b'|' {
            *i += 1;
            res = match (res, seq(s, i)) {
                (EreEmpty::TooBig, _) | (_, EreEmpty::TooBig) => EreEmpty::TooBig,
                (EreEmpty::Bad, _) | (_, EreEmpty::Bad) => EreEmpty::Bad,
                (EreEmpty::Match, _) | (_, EreEmpty::Match) => EreEmpty::Match,
                _ => EreEmpty::NoMatch,
            };
        }
        res
    }
    fn seq(s: &str, i: &mut usize) -> EreEmpty {
        let (b, mut all, mut err) = (s.as_bytes(), true, None);
        while *i < b.len() && b[*i] != b'|' && b[*i] != b')' {
            if matches!(b[*i], b'*' | b'+' | b'?') { return EreEmpty::Bad; }
            let mut nullable = if matches!(b[*i], b'^' | b'$') { *i += 1; true }
                else if b[*i] == b'(' {
                    *i += 1; let inner = alt(s, i);
                    if *i >= b.len() || b[*i] != b')' { return EreEmpty::Bad; }
                    *i += 1;
                    match inner { EreEmpty::Match => true, EreEmpty::NoMatch => false, other => { err = err.or(Some(other)); false } }
                } else if b[*i] == b'[' { if translate_ere_bracket(s, i, &mut String::new()).is_err() { return EreEmpty::Bad; } false }
                else if b[*i] == b'\\' { *i += 1; let Some(ch) = s[*i..].chars().next() else { return EreEmpty::Bad; }; *i += ch.len_utf8(); false }
                else if let Some(ch) = s[*i..].chars().next() { *i += ch.len_utf8(); false }
                else { break };
            while *i < b.len() {
                if matches!(b[*i], b'*' | b'?') { nullable = true; *i += 1; }
                else if b[*i] == b'+' { *i += 1; }
                else if b[*i] == b'{' {
                    let Some((rel, lo, hi, _)) = parse_ere_bound(s, *i) else { break; };
                    if lo > 32_767 || hi.is_some_and(|h| h > 32_767) { err = Some(EreEmpty::TooBig); }
                    else if hi.is_some_and(|h| h < lo) { return EreEmpty::Bad; }
                    else if lo == 0 { nullable = true; }
                    *i += rel + 2;
                } else { break; }
            }
            all = all && nullable;
        }
        err.unwrap_or(if all { EreEmpty::Match } else { EreEmpty::NoMatch })
    }
    let (s, mut idx) = (&pat[..pat.find('\0').unwrap_or(pat.len())], 0);
    let res = alt(s, &mut idx); if idx != s.len() { EreEmpty::Bad } else { res }
}

pub(super) fn read_pkill_matches_empty(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let pat = args.as_str().ok_or("pkill.matches_empty wants a pattern")?;
    if pat.chars().all(is_py_space) { return Ok(json!({ "empty": true, "why": "the pattern is empty" })); }
    Ok(match ere_matches_empty(pat) {
        EreEmpty::Match => json!({ "empty": true, "why": "the pattern matches the empty string, so it matches every command line" }),
        EreEmpty::NoMatch | EreEmpty::Bad => json!({ "empty": false, "why": null }),
        EreEmpty::TooBig => json!({ "empty": null, "why": "regcomp failed with 15, which is not a bad pattern" }),
    })
}

fn push_class_lit(out: &mut String, ch: char) {
    if matches!(ch, '\\' | '[' | ']' | '&' | '~' | '-') { out.push('\\'); }
    out.push(ch);
}

fn translate_ere_bracket(pat: &str, i: &mut usize, out: &mut String) -> Result<(), String> {
    let (b, open, close) = (pat.as_bytes(), '[', ']');
    out.push(open);
    *i += 1;
    if *i < b.len() && b[*i] == b'^' { out.push('^'); *i += 1; }
    let (mut first, mut prev) = (true, None::<char>);
    while *i < b.len() {
        if b[*i] == b']' && !first { out.push(close); *i += 1; return Ok(()); }
        if b[*i] == b']' && first { out.push_str("\\]"); *i += 1; first = false; prev = Some(']'); continue; }
        first = false;
        if b[*i] == b'[' && *i + 1 < b.len() && matches!(b[*i + 1], b':' | b'.' | b'=') {
            let (d, start) = (b[*i + 1], *i + 2);
            let Some(rel) = b[start..].windows(2).position(|w| w == [d, b']']) else { return Err("unclosed posix bracket class".into()); };
            let inner = &pat[start..start + rel];
            if d == b':' {
                if !is_posix_class(inner) { return Err("unknown posix character class".into()); }
                out.push_str("[:"); out.push_str(inner); out.push_str(":]");
            } else {
                for ch in inner.chars() { push_class_lit(out, ch); }
            }
            *i = start + rel + 2; prev = None; continue;
        }
        let Some(ch) = pat[*i..].chars().next() else { return Err("unclosed bracket".into()); };
        *i += ch.len_utf8();
        if ch == '-' && prev.is_some() && *i < b.len() && b[*i] != b']' {
            let Some(next) = pat[*i..].chars().next() else { return Err("unclosed bracket".into()); };
            *i += next.len_utf8();
            if prev.is_some_and(|p| p > next) { return Err("inverted bracket range".into()); }
            out.push('-'); push_class_lit(out, next); prev = None; continue;
        }
        push_class_lit(out, ch);
        prev = Some(ch);
    }
    Err("unclosed bracket".into())
}

fn compile_ere(pat: &str, icase: bool, exact: bool) -> Result<fleetd_infra::regex::Regex, String> {
    let pat = &pat[..pat.find('\0').unwrap_or(pat.len())];
    let b = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 16);
    out.push_str(if icase { "(?si)" } else { "(?s)" });
    if exact { out.push_str("^(?:"); }
    let (mut i, mut at_atom_start, lb, rb) = (0usize, true, '{', '}');
    while i < b.len() {
        let Some(ch) = pat[i..].chars().next() else { break };
        if at_atom_start && matches!(ch, '*' | '+' | '?') { return Err("leading quantifier in ERE".into()); }
        match ch {
            '(' | '|' => { out.push(ch); i += 1; at_atom_start = true; continue; }
            ')' => { out.push(ch); i += 1; }
            '[' => translate_ere_bracket(pat, &mut i, &mut out)?,
            '\\' => {
                i += 1;
                let Some(esc) = pat[i..].chars().next() else { return Err("trailing backslash in ERE".into()); };
                i += esc.len_utf8();
                match esc {
                    'w' | 'W' | 's' | 'S' | 'b' | 'B' => { out.push('\\'); out.push(esc); }
                    '<' | '>' => out.push_str("\\b"),
                    '`' => out.push_str("\\A"),
                    '\'' => out.push_str("\\z"),
                    c if c.is_ascii_punctuation() => { out.push('\\'); out.push(c); }
                    c => out.push(c),
                }
            }
            c if c == lb => {
                if let Some((rel, lo, hi, has_comma)) = (!at_atom_start).then(|| parse_ere_bound(pat, i)).flatten() {
                    if lo > 32_767 || hi.is_some_and(|h| h > 32_767 || h < lo) { return Err("invalid ERE bound".into()); }
                    out.push(lb);
                    out.push_str(&lo.to_string());
                    if has_comma {
                        out.push(',');
                        if let Some(h) = hi { out.push_str(&h.to_string()); }
                    }
                    out.push(rb);
                    i += rel + 2;
                } else {
                    out.push_str("\\{");
                    i += 1;
                }
            }
            c if c == rb => { out.push_str("\\}"); i += 1; }
            _ => { out.push(ch); i += ch.len_utf8(); }
        }
        at_atom_start = false;
    }
    if exact { out.push_str(")$"); }
    fleetd_infra::regex::Regex::new(&out).map_err(|e| e.to_string())
}

pub(super) struct PkillQuery {
    full: bool,
    icase: bool,
    exact: bool,
    inverse: bool,
    single: bool,
    euid: Option<Vec<u32>>,
    ruid: Option<Vec<u32>>,
    ppid: Option<Vec<u32>>,
    pub(super) pgid: Option<Vec<u32>>,
    pub(super) sid: Option<Vec<u32>>,
    pat: Option<String>,
}

fn is_pkill_signal_word(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('-').filter(|r| !r.is_empty()) else { return false };
    if rest.bytes().all(|b| b.is_ascii_digit()) { return true; }
    let name = rest.strip_prefix("SIG").unwrap_or(rest);
    name.len() >= 2
        && name.as_bytes()[0].is_ascii_uppercase()
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-'))
}

fn extend_id_filter(slot: &mut Option<Vec<u32>>, raw: Option<&str>, allow_root: bool) {
    let Some(text) = raw else { *slot = None; return; };
    let mut parsed = Vec::new();
    for tok in text.split(',').filter(|t| !t.is_empty()) {
        if let Ok(id) = tok.parse::<u32>() { parsed.push(id); }
        else if allow_root && tok == "root" { parsed.push(0); }
        else { *slot = None; return; }
    }
    if !parsed.is_empty() { slot.get_or_insert_with(Vec::new).extend(parsed); }
}

fn take_id_arg(slot: &mut Option<Vec<u32>>, inline: Option<&str>, argv: &[String], i: &mut usize, allow_root: bool) {
    let val = inline.or_else(|| { *i += 1; argv.get(*i).map(String::as_str) });
    extend_id_filter(slot, val, allow_root);
}

fn replace_zero_id(slot: &mut Option<Vec<u32>>, own: Option<u32>) {
    if let Some(ref mut v) = slot {
        if let Some(p) = own {
            for x in v.iter_mut() { if *x == 0 { *x = p; } }
        } else {
            *slot = None;
        }
    }
}

#[cfg(target_os = "linux")]
fn read_proc_pgrp_sid_opt(path: &Path) -> (Option<u32>, Option<u32>) {
    let Ok(raw) = read_regular(path) else { return (None, None) };
    let stat = String::from_utf8_lossy(&raw);
    let Some(close) = stat.rfind(')') else { return (None, None) };
    let mut fields = stat[close + 1..].split_whitespace();
    (fields.nth(2).and_then(|v| v.parse().ok()), fields.next().and_then(|v| v.parse().ok()))
}

pub(super) fn parse_pkill_argv(argv: &[String], default_euid: Option<u32>) -> Option<PkillQuery> {
    let (mut full, mut icase, mut exact, mut inverse, mut single) = (false, false, false, false, false);
    let (mut euid, mut ruid, mut ppid, mut pgid, mut sid) = (None, None, None, None, None);
    let (mut euid_set, mut ruid_set, mut has_selector) = (false, false, false);
    let (mut pat, mut after_dd, mut i) = (None::<String>, false, 0usize);
    while i < argv.len() {
        let s = argv[i].as_str();
        if after_dd {
            if pat.is_some() { return None; }
            pat = Some(s.to_string());
        } else if s == "--" {
            after_dd = true;
        } else if s.starts_with("--") {
            let (opt, eq_val) = s.split_once('=').map_or((s, None), |(k, v)| (k, Some(v)));
            match opt {
                "--full" | "--ful" | "--fu" => {
                    full = true;
                    if let Some(v) = eq_val {
                        if pat.is_some() { return None; }
                        pat = Some(v.to_string());
                    }
                }
                "--ignore-case" => icase = true,
                "--exact" => exact = true,
                "--inverse" => { inverse = true; has_selector = true; }
                "--newest" | "--oldest" => single = true,
                "--euid" => { has_selector = true; euid_set = true; take_id_arg(&mut euid, eq_val, argv, &mut i, true); }
                "--uid" => { has_selector = true; ruid_set = true; take_id_arg(&mut ruid, eq_val, argv, &mut i, true); }
                "--parent" => { has_selector = true; take_id_arg(&mut ppid, eq_val, argv, &mut i, false); }
                "--pgroup" => { has_selector = true; take_id_arg(&mut pgid, eq_val, argv, &mut i, false); }
                "--session" => { has_selector = true; take_id_arg(&mut sid, eq_val, argv, &mut i, false); }
                "--signal" | "--queue" | "--delimiter" => { if eq_val.is_none() { i += 1; } }
                "--group" | "--terminal" | "--pidfile" | "--older" | "--runstates" | "--cgroup" | "--ns" | "--nslist" => {
                    has_selector = true;
                    if eq_val.is_none() { i += 1; }
                }
                _ => {}
            }
        } else if s.starts_with('-') && s.len() > 1 {
            if !is_pkill_signal_word(s) {
                for (off, ch) in s[1..].char_indices() {
                    let rest = &s[1 + off + ch.len_utf8()..];
                    let inline = (!rest.is_empty()).then_some(rest);
                    match ch {
                        'f' => full = true,
                        'i' => icase = true,
                        'x' => exact = true,
                        'v' => { inverse = true; has_selector = true; }
                        'n' | 'o' => single = true,
                        'u' => { has_selector = true; euid_set = true; take_id_arg(&mut euid, inline, argv, &mut i, true); break; }
                        'U' => { has_selector = true; ruid_set = true; take_id_arg(&mut ruid, inline, argv, &mut i, true); break; }
                        'P' => { has_selector = true; take_id_arg(&mut ppid, inline, argv, &mut i, false); break; }
                        'g' => { has_selector = true; take_id_arg(&mut pgid, inline, argv, &mut i, false); break; }
                        's' => { has_selector = true; take_id_arg(&mut sid, inline, argv, &mut i, false); break; }
                        'G' | 't' | 'F' | 'O' | 'r' => { has_selector = true; if rest.is_empty() { i += 1; } break; }
                        'q' | 'd' => { if rest.is_empty() { i += 1; } break; }
                        _ => {}
                    }
                }
            }
        } else {
            if pat.is_some() { return None; }
            pat = Some(s.to_string());
        }
        i += 1;
    }
    if !euid_set && !ruid_set { euid = default_euid.map(|u| vec![u]); }
    if pat.is_none() && !has_selector { return None; }
    if pgid.as_ref().is_some_and(|v| v.contains(&0)) || sid.as_ref().is_some_and(|v| v.contains(&0)) {
        let (own_pgid, own_sid) = fleetd_infra::proc::own_pgid_and_sid();
        replace_zero_id(&mut pgid, own_pgid);
        replace_zero_id(&mut sid, own_sid);
    }
    Some(PkillQuery { full, icase, exact, inverse, single, euid, ruid, ppid, pgid, sid, pat })
}

#[cfg(target_os = "linux")]
fn read_proc_status_ids(path: &Path) -> Option<(u32, u32, u32)> {
    let raw = read_regular(path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let (mut ruid, mut euid, mut ppid) = (None, None, None);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut it = rest.split_whitespace();
            ruid = it.next().and_then(|v| v.parse().ok());
            euid = it.next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("PPid:") {
            ppid = rest.trim().parse().ok();
        }
    }
    Some((ruid?, euid?, ppid?))
}

#[cfg(target_os = "linux")]
fn read_proc_pgrp_sid(path: &Path) -> Option<(u32, u32)> {
    let (pgid, sid) = read_proc_pgrp_sid_opt(path);
    Some((pgid?, sid?))
}

#[cfg(target_os = "linux")]
fn count_pkill_matches(q: &PkillQuery, re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    count_pkill_matches_in(Path::new("/proc"), q, re)
}

#[cfg(target_os = "linux")]
pub(super) fn count_pkill_matches_in(proc_root: &Path, q: &PkillQuery, re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    let self_pid = std::process::id();
    let entries = fs::read_dir(proc_root).ok()?;
    let real_proc = proc_root == Path::new("/proc");
    let need_status = q.euid.is_some() || q.ruid.is_some() || q.ppid.is_some();
    let need_stat = q.pgid.is_some() || q.sid.is_some();
    let check_pattern_first = !q.inverse && re.is_some();
    let read_hay = |base: &Path| -> Option<String> {
        if q.full {
            let raw = read_regular(&base.join("cmdline")).ok()?;
            (!raw.is_empty()).then(|| String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string())
        } else {
            let raw = read_regular(&base.join("comm")).ok()?;
            Some(String::from_utf8_lossy(&raw).trim().to_string())
        }
    };
    let mut count = 0u64;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == self_pid { continue; }
        let base = entry.path();
        if real_proc {
            if let Some(want) = q.euid.as_ref() {
                if let Ok(meta) = fs::metadata(&base) {
                    let dir_uid = meta.uid();
                    if dir_uid != 0 && !want.contains(&dir_uid) { continue; }
                }
            }
        }
        if check_pattern_first {
            let Some(regex) = re else { continue };
            let Some(hay) = read_hay(&base) else { continue };
            if !regex.is_match(&hay) { continue; }
        }
        let mut ppid_ok = true;
        if need_status {
            let Some((ruid, euid, ppid)) = read_proc_status_ids(&base.join("status")) else { continue };
            if q.euid.as_ref().is_some_and(|want| !want.contains(&euid)) { continue; }
            if q.ruid.as_ref().is_some_and(|want| !want.contains(&ruid)) { continue; }
            if q.ppid.as_ref().is_some_and(|want| !want.contains(&ppid)) { ppid_ok = false; }
        }
        let mut pgrp_ok = true;
        if need_stat {
            let Some((pgid, sid)) = read_proc_pgrp_sid(&base.join("stat")) else { continue };
            if q.pgid.as_ref().is_some_and(|want| !want.contains(&pgid)) { pgrp_ok = false; }
            if q.sid.as_ref().is_some_and(|want| !want.contains(&sid)) { pgrp_ok = false; }
        }
        let pat_ok = if check_pattern_first {
            true
        } else {
            match re {
                Some(regex) => { let Some(hay) = read_hay(&base) else { continue }; regex.is_match(&hay) }
                None => true,
            }
        };
        let sel_match = ppid_ok && pgrp_ok && pat_ok;
        if if q.inverse { !sel_match } else { sel_match } {
            count += 1;
        }
    }
    Some(count)
}

#[cfg(target_os = "macos")]
fn count_pkill_matches(q: &PkillQuery, re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    let self_pid = std::process::id();
    let pids = match q.euid.as_ref() {
        Some(uids) => {
            let mut merged = Vec::new();
            for &uid in uids {
                merged.extend(fleetd_infra::proc::macos_list_pids_for_uid(uid).ok()?);
            }
            merged.sort_unstable();
            merged.dedup();
            merged
        }
        None => fleetd_infra::proc::macos_list_all_pids().ok()?,
    };
    let mut count = 0u64;
    for pid in pids {
        if pid == self_pid { continue; }
        let Ok(Some(info)) = fleetd_infra::proc::macos_bsdinfo(pid) else { continue };
        if q.euid.as_ref().is_some_and(|want| !want.contains(&info.uid)) { continue; }
        if q.ruid.as_ref().is_some_and(|want| !want.contains(&info.ruid)) { continue; }
        let ppid_ok = q.ppid.as_ref().is_none_or(|want| want.contains(&info.ppid));
        let sid_ok = q.sid.as_ref().is_none_or(|want| u32::try_from(info.sid).ok().is_some_and(|s| want.contains(&s)));
        let pgrp_ok = q.pgid.as_ref().is_none_or(|want| want.contains(&info.pgid)) && sid_ok;
        let pat_ok = match re {
            Some(regex) => {
                let hay = if q.full {
                    let Ok(args2) = fleetd_infra::proc::macos_procargs2(pid) else { continue };
                    let raw = args2.cmdline_bytes();
                    if raw.is_empty() { continue; }
                    String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string()
                } else {
                    info.comm.trim().to_string()
                };
                regex.is_match(&hay)
            }
            None => true,
        };
        let sel_match = ppid_ok && pgrp_ok && pat_ok;
        if if q.inverse { !sel_match } else { sel_match } {
            count += 1;
        }
    }
    Some(count)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn count_pkill_matches(_q: &PkillQuery, _re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    None
}

pub(super) fn read_pkill_reach(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let arr = args.as_array().ok_or("pkill.reach wants argv")?;
    let mut argv = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v.as_str().ok_or("pkill.reach argv elements must be strings")?;
        argv.push(s.to_string());
    }
    let Some(q) = parse_pkill_argv(&argv, current_euid()) else {
        return Ok(Value::Null);
    };
    let re = match q.pat.as_deref() {
        Some(p) => match compile_ere(p, q.icase, q.exact) {
            Ok(r) => Some(r),
            Err(_) => return Ok(Value::Null),
        },
        None => None,
    };
    let Some(mut count) = count_pkill_matches(&q, re.as_ref()) else {
        return Ok(Value::Null);
    };
    if q.single {
        count = count.min(1);
    }
    Ok(Value::Number(count.into()))
}
