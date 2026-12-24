//! */src/lib.rs under the land door (C3, kind `mod_decl_union`).
//!
//! Schema:
//! - M1 Every side is whole lines (a non-empty side ends in a newline) and holds no carriage return.
//! - M2 Each side keeps every base entry, in order. An addition is one whole module declaration,
//!   `[#[attr]]* [pub | pub(...)] mod <ident>;`, or a suite's `#[path = "..."]` (optionally paired
//!   with `#[allow(non_snake_case)]` for double-underscore setting names) plus declaration.
//!   Standalone outer attributes (including with trailing `//` comments) and attached docs stay
//!   with their following item; no merge can insert between them. Other additions, edits,
//!   deletions, and reordering refuse.
//! - M3 Both sides may add an identical declaration only at the same base slot, where it collapses to one.
//!   Different declarations of the same module, repeats within one side, and additions of modules already
//!   declared by the base refuse.
//! - M4 At each base position the result holds ours' additions, then theirs'.

use super::MergeOutcome;
use std::collections::{HashMap, HashSet};

fn refuse(why: impl std::fmt::Display) -> MergeOutcome {
    MergeOutcome::Refused(format!("mod_decl_union: {why}"))
}

fn skip_outer_attr(rest: &str) -> Option<&str> {
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    i += 1;
                }
            }
            if !closed {
                return None;
            }
            continue;
        }
        if (b == b'r' || (b == b'b' && bytes.get(i + 1) == Some(&b'r')))
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + if b == b'b' { 2 } else { 1 };
            let mut hashes = 0usize;
            while j < bytes.len() && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'"' {
                j += 1;
                let mut closed = false;
                while j < bytes.len() {
                    if bytes[j] == b'"'
                        && bytes.len() - (j + 1) >= hashes
                        && bytes[j + 1..j + 1 + hashes].iter().all(|&h| h == b'#')
                    {
                        j += 1 + hashes;
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                if !closed {
                    return None;
                }
                i = j;
                continue;
            }
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\\') {
                let mut j = i + 2;
                if j < bytes.len() {
                    j += 1;
                }
                while j < bytes.len() && bytes[j] != b'\'' {
                    if bytes[j] == b'\n' {
                        return None;
                    }
                    j += 1;
                }
                if j >= bytes.len() {
                    return None;
                }
                i = j + 1;
                continue;
            }
            if let Some(ch) = rest[i + 1..].chars().next() {
                let after = i + 1 + ch.len_utf8();
                if bytes.get(after) == Some(&b'\'') {
                    i = after + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            return None;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut comment_depth = 1usize;
            i += 2;
            while i < bytes.len() && comment_depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    comment_depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if comment_depth != 0 {
                return None;
            }
            continue;
        }
        if b == b'[' {
            depth += 1;
        } else if b == b']' {
            depth -= 1;
            if depth == 0 {
                return Some(&rest[i + 1..]);
            }
        }
        i += 1;
    }
    None
}

/// The module a one-line declaration declares, or None when the line is anything else.
pub fn mod_decl_ident(line: &str) -> Option<&str> {
    let mut s = line.trim();
    while let Some(rest) = s.strip_prefix("#[") {
        s = skip_outer_attr(rest)?.trim_start();
    }
    if let Some(rest) = s.strip_prefix("pub") {
        let rest = if let Some(scoped) = rest.strip_prefix('(') {
            let close = scoped.find(')')?;
            let inner = scoped[..close].trim();
            if inner.is_empty()
                || !inner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b' ' | b'\t'))
            {
                return None;
            }
            &scoped[close + 1..]
        } else {
            rest
        };
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        s = rest.trim_start();
    }
    let rest = s.strip_prefix("mod")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let ident = rest.trim_start().strip_suffix(';')?.trim_end();
    let mut chars = ident.chars();
    let first = chars.next()?;
    ((first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some(ident)
}

/// Return the balanced `#[...]` attribute prefix when a line holds only one outer attribute
/// (optionally followed by a `//` line comment), or `None` otherwise.
fn split_outer_attr_line(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("#[")?;
    let after = skip_outer_attr(rest)?;
    let tail = after.trim_start();
    if !tail.is_empty() && !tail.starts_with("//") {
        return None;
    }
    Some(&trimmed[..trimmed.len() - after.len()])
}

fn is_allow_non_snake_case(attr: &str) -> bool {
    let Some(inner) = attr.strip_prefix("#[").and_then(|s| s.strip_suffix(']')) else {
        return false;
    };
    let Some(args) = inner.trim().strip_prefix("allow").map(str::trim_start) else {
        return false;
    };
    args.strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .map(str::trim)
        == Some("non_snake_case")
}

fn is_literal_path_attr(attr: &str) -> bool {
    let Some((name, value)) = attr.strip_suffix(']').and_then(|s| s.split_once('=')) else {
        return false;
    };
    // Only the literal path attribute used by the suite aggregators, not a separate cfg/program fragment.
    name.trim_end() == "#[path"
        && serde_json::from_str::<String>(value.trim())
            .ok()
            .is_some_and(|p| !p.is_empty())
}

/// The lines a side adds at each base position 0..=n (M2).
fn entry_ident(entry: &str) -> Option<&str> {
    if !entry.contains('\n') {
        return mod_decl_ident(entry);
    }
    let lines: Vec<&str> = entry.split('\n').collect();
    let (decl, attrs) = lines.split_last()?;
    let mut saw_allow = false;
    let mut saw_path = false;
    for &line in attrs {
        let attr = split_outer_attr_line(line)?;
        if !saw_allow && is_allow_non_snake_case(attr) {
            saw_allow = true;
        } else if !saw_path && is_literal_path_attr(attr) {
            saw_path = true;
        } else {
            return None;
        }
    }
    if !saw_allow && !saw_path {
        return None;
    }
    mod_decl_ident(decl)
}

fn attaches_to_next(line: &str) -> bool {
    split_outer_attr_line(line).is_some()
        || (line.starts_with("///") && !line.starts_with("////"))
}

fn additions<'a>(
    side: &str,
    base: &[&str],
    lines: &[&'a str],
) -> Result<Vec<Vec<&'a str>>, String> {
    let mut slots = vec![Vec::new(); base.len() + 1];
    let mut j = 0;
    for (n, line) in lines.iter().enumerate() {
        if j < base.len() && *line == base[j] {
            j += 1;
        } else if entry_ident(line).is_some() {
            slots[j].push(*line);
        } else {
            let kept = base.get(j).map_or("the end".to_string(), |b| {
                format!("base line {} {b:?}", j + 1)
            });
            return Err(format!(
                "{side} line {} {line:?} is neither {kept} nor a module declaration it adds",
                n + 1
            ));
        }
    }
    if j < base.len() {
        return Err(format!(
            "{side} edits or deletes base line {}: {:?}",
            j + 1,
            base[j]
        ));
    }
    Ok(slots)
}

fn whole_lines<'a>(side: &str, text: &'a str) -> Result<Vec<&'a str>, String> {
    if text.contains('\r') {
        return Err(format!("{side} holds a carriage return"));
    }
    if !text.is_empty() && !text.ends_with('\n') {
        return Err(format!("{side} does not end in a whole line"));
    }
    let mut entries = Vec::new();
    let (mut start, mut end) = (0, 0);
    let mut attached = false;
    for line in text.split_inclusive('\n') {
        end += line.len();
        let trimmed = line.trim();
        if attaches_to_next(trimmed) || (attached && (trimmed.is_empty() || trimmed.starts_with("//"))) {
            attached = true;
            continue;
        }
        entries.push(&text[start..end - 1]);
        start = end;
        attached = false;
    }
    if start != end {
        entries.push(&text[start..end - 1]);
    }
    Ok(entries)
}

/// Compose a crate root whose sides only add module declarations.
pub fn merge_mod_decls(base: &str, ours: &str, theirs: &str) -> MergeOutcome {
    match compose(base, ours, theirs) {
        Ok(out) => MergeOutcome::Merged(out),
        Err(why) => refuse(why),
    }
}

fn compose(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    let b = whole_lines("base", base)?;
    let ours_slots = additions("ours", &b, &whole_lines("ours", ours)?)?;
    let theirs_slots = additions("theirs", &b, &whole_lines("theirs", theirs)?)?;

    // M3
    let declared: HashSet<&str> = b.iter().filter_map(|entry| entry.rsplit('\n').next().and_then(mod_decl_ident)).collect();
    let mut added: HashMap<&str, (usize, &str)> = HashMap::new();
    for (side, slots) in [("ours", &ours_slots), ("theirs", &theirs_slots)] {
        let mut own = HashSet::new();
        for (slot, lines) in slots.iter().enumerate() {
            for &line in lines {
                let ident = entry_ident(line).ok_or_else(|| {
                    format!("{side} added an invalid module declaration: {line:?}")
                })?;
                if declared.contains(ident) {
                    return Err(format!(
                        "{side} declares module {ident} the base already declares"
                    ));
                }
                if !own.insert(ident) {
                    return Err(format!("{side} declares module {ident} twice"));
                }
                if let Some((prev_slot, prev)) = added.insert(ident, (slot, line)) {
                    if prev.trim() != line.trim() {
                        return Err(format!(
                            "module {ident} is declared two ways: {prev:?} and {line:?}"
                        ));
                    }
                    if prev_slot != slot {
                        return Err(format!(
                            "module {ident} is added at different base slots: {prev_slot} and {slot}"
                        ));
                    }
                }
            }
        }
    }

    // M4
    let mut out = String::with_capacity(ours.len() + theirs.len());
    for j in 0..=b.len() {
        let ours_added: HashSet<&str> = ours_slots[j].iter().map(|l| l.trim()).collect();
        let theirs_new = theirs_slots[j]
            .iter()
            .filter(|l| !ours_added.contains(l.trim()));
        for line in ours_slots[j].iter().chain(theirs_new) {
            out.push_str(line);
            out.push('\n');
        }
        if let Some(line) = b.get(j) {
            out.push_str(line);
            out.push('\n');
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{merge_mod_decls, MergeOutcome};

    #[test]
    fn identical_declaration_in_comment_and_at_eof_refuses() {
        let base = "/*\nExample:\n*/\n";
        let commented = "/*\nExample:\nmod shared;\n*/\nmod other;\n";
        let live = "/*\nExample:\n*/\nmod shared;\n";

        // Both sides add at EOF, but only one puts `mod shared;` there.
        for (ours, theirs) in [(commented, live), (live, commented)] {
            let outcome = merge_mod_decls(base, ours, theirs);
            assert!(
                matches!(&outcome, MergeOutcome::Refused(reason) if reason.contains("different base slots")),
                "expected a base-slot refusal, got {outcome:?}"
            );
        }
    }

    #[test]
    fn same_base_slot_dedups_only_the_identical_declaration() {
        let base = "// Crate root.\n";
        let ours = "// Crate root.\nmod shared;\nmod ours;\n";
        let theirs = "mod earlier;\n// Crate root.\nmod shared;\nmod theirs;\n";

        assert_eq!(
            merge_mod_decls(base, ours, theirs),
            MergeOutcome::Merged(
                "mod earlier;\n// Crate root.\nmod shared;\nmod ours;\nmod theirs;\n".to_string()
            )
        );
    }

    #[test]
    fn suite_allow_non_snake_case_with_comment_stays_atomic_and_composes() {
        let base_entry = concat!(
            "#[allow(non_snake_case)] // the duty ledger's settings_read case name maps '.' to '__'\n",
            "#[path = \"setting_friction__cost_top.rs\"]\n",
            "mod setting_friction__cost_top;\n",
        );
        let ours_entry = concat!(
            "#[allow(non_snake_case)] // the duty ledger's settings_read case name maps '.' to '__'\n",
            "#[path = \"setting_friction__why_shown.rs\"]\n",
            "mod setting_friction__why_shown;\n",
        );
        let theirs_entry = concat!(
            "#[allow(non_snake_case)] // the duty ledger's settings_read case name maps '.' to '__'\n",
            "#[path = \"setting_hook_tail__start_bound_ms.rs\"]\n",
            "mod setting_hook_tail__start_bound_ms;\n",
        );

        // Two lanes appending non-snake-case suite entries compose cleanly, preserving each allow->path->mod unit.
        let ours = format!("{base_entry}{ours_entry}");
        let theirs = format!("{base_entry}{theirs_entry}");
        assert_eq!(
            merge_mod_decls(base_entry, &ours, &theirs),
            MergeOutcome::Merged(format!("{base_entry}{ours_entry}{theirs_entry}")),
        );

        // No merge may split a commented #[allow(non_snake_case)] from its #[path]/mod base entry.
        let split_ours = concat!(
            "#[allow(non_snake_case)] // the duty ledger's settings_read case name maps '.' to '__'\n",
            "#[path = \"intruder.rs\"]\n",
            "mod intruder;\n",
            "#[path = \"setting_friction__cost_top.rs\"]\n",
            "mod setting_friction__cost_top;\n",
        );
        let split_outcome = merge_mod_decls(base_entry, split_ours, &theirs);
        assert!(
            matches!(split_outcome, MergeOutcome::Refused(_)),
            "must refuse insertion between commented allow and its #[path]/mod: {split_outcome:?}"
        );

        // Still fail-closed on arbitrary multi-line attributes (e.g. #[cfg(...)]).
        let cfg_ours = format!(
            "{base_entry}#[cfg(feature = \"evil\")] // comment\n#[path = \"x.rs\"]\nmod x;\n"
        );
        let cfg_outcome = merge_mod_decls(base_entry, &cfg_ours, &theirs);
        assert!(
            matches!(cfg_outcome, MergeOutcome::Refused(_)),
            "must still refuse arbitrary multi-line attributes: {cfg_outcome:?}"
        );
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::{merge_mod_decls, mod_decl_ident, MergeOutcome};

    #[test]
    fn mod_decl_ident_refuses_code_smuggled_via_attribute_literals_and_visibility() {
        let smuggled_str = "#[doc = \"[\"] pub fn backdoor() {} #[doc = \"]\"] mod foo;";
        let smuggled_raw = "#[doc = r#\"[\"#] pub fn backdoor() {} #[doc = r#\"]\"#] mod foo;";
        let smuggled_char = "#[attr('[')] pub fn backdoor() {} #[attr(']')] mod foo;";
        let smuggled_comment = "#[attr(/* [ */)] pub fn backdoor() {} #[attr(/* ] */)] mod foo;";
        let smuggled_vis = "pub(crate; fn pwn(){}) mod foo;";

        for evil in [
            smuggled_str,
            smuggled_raw,
            smuggled_char,
            smuggled_comment,
            smuggled_vis,
        ] {
            assert_eq!(
                mod_decl_ident(evil),
                None,
                "mod_decl_ident must refuse smuggled code: {evil}"
            );
        }

        let base = "mod base;\n";
        let ours = format!("{base}{smuggled_str}\n");
        let theirs = format!("{base}mod ok;\n");
        let outcome = merge_mod_decls(base, &ours, &theirs);
        assert!(
            matches!(outcome, MergeOutcome::Refused(_)),
            "merge_mod_decls must refuse smuggled code, got {outcome:?}"
        );

        assert_eq!(mod_decl_ident("#[doc = \"]\"] mod ok;"), Some("ok"));
        assert_eq!(mod_decl_ident("#[cfg(test)] pub(crate) mod ok;"), Some("ok"));
        assert_eq!(mod_decl_ident("pub(in crate::a) mod ok;"), Some("ok"));
    }
}
