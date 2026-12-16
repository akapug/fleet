//! The outbound guard on `fleet chat post` and the meld door's rows (gen3 fleetd/chatread/parts/outboundguard.py `scan`, `check`):
//! a body that holds an environment dump (`declare -x` lines) or a secret's shape is refused, naming the variable NAMES or the
//! pattern labels only, never a value. The shapes are the one list both secret scanners read, setting `secret_guard.patterns`
//! (fab's catalog; its default is gen3's DEFAULT_PATTERNS_JSON, fleetd_infra::regex::SECRET_PATTERNS_DEFAULT), compiled by the base crate's one engine.

use crate::settings::Settings;
use fleetd_infra::regex::{python, secret_patterns, secret_patterns_default, Regex};
use std::collections::BTreeSet;
use std::sync::OnceLock;

pub const PATTERNS_KEY: &str = fleetd_infra::regex::SECRET_PATTERNS_KEY;

#[derive(Clone, Copy)]
enum Prefilter {
    None,
    Needle(&'static str),
    BareHex64,
}

fn default_prefilter(label: &str) -> Prefilter {
    match label {
        "anthropic key" => Prefilter::Needle("sk-ant-"),
        "api key" => Prefilter::Needle("sk-"),
        "github token" => Prefilter::Needle("gh"),
        "github pat" => Prefilter::Needle("github_pat_"),
        "aws access key" => Prefilter::Needle("AKIA"),
        "slack token" => Prefilter::Needle("xox"),
        "private key" => Prefilter::Needle("-----BEGIN "),
        "jwt" => Prefilter::Needle("eyJ"),
        "bearer header" => Prefilter::Needle("Bearer"),
        "seat token env" => Prefilter::Needle("ANTHROPIC_AUTH_TOKEN"),
        "bare seat token" => Prefilter::BareHex64,
        _ => Prefilter::None,
    }
}

struct Fixed {
    declare_x: Regex,
    export_var: Regex,
    assign_var: Regex,
    defaults: Vec<(String, Regex, Prefilter)>,
}

fn fixed() -> &'static Fixed {
    static F: OnceLock<Fixed> = OnceLock::new();
    F.get_or_init(|| Fixed {
        declare_x: python(r"(?m)(?:^|[ \t]+)declare[ \t]+-x[ \t]+([A-Za-z_][A-Za-z0-9_]*)(?:[ \t]*=|[ \t]*$)").expect("DECLARE_X regex is valid"),
        export_var: python(r"(?m)(?:^|[ \t]+)export[ \t]+([A-Za-z_][A-Za-z0-9_]*)[ \t]*=").expect("EXPORT_VAR regex is valid"),
        assign_var: python(r"\A(?:^|[ \t]+)(?:declare[ \t]+-x[ \t]+|export[ \t]+)?([A-Za-z_][A-Za-z0-9_]*)[ \t]*[:=]").expect("ASSIGN_VAR regex is valid"),
        defaults: secret_patterns_default()
            .into_iter()
            .map(|(l, r)| {
                let p = default_prefilter(&l);
                (l, r, p)
            })
            .collect(),
    })
}

/// `_compiled_patterns`: the setting's custom list when set and compiling, else None (callers use `fixed().defaults`).
fn custom_patterns(settings: Option<&Settings>) -> Option<Vec<(String, Regex, Prefilter)>> {
    let raw = settings.and_then(|s| s.foreign(PATTERNS_KEY)).and_then(|v| v.as_str().map(str::to_string)).filter(|s| !s.is_empty())?;
    secret_patterns(&raw).ok().map(|p| p.into_iter().map(|(l, r)| (l, r, Prefilter::None)).collect())
}

/// `scan`: (environment variables dumped, secret variables, pattern labels), each sorted and once. Never a value.
pub fn scan(text: &str, settings: Option<&Settings>) -> (Vec<String>, Vec<String>, Vec<String>) {
    if text.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let f = fixed();
    let group = |rx: &Regex| rx.captures_iter(text).filter_map(|c| c.get(1).map(|m| m.as_str().to_string())).collect::<Vec<_>>();
    let mut env = if text.contains("declare") { group(&f.declare_x) } else { Vec::new() };
    let exports = if text.contains("export") { group(&f.export_var) } else { Vec::new() };
    if exports.len() >= 2 || (!env.is_empty() && !exports.is_empty()) {
        env.extend(exports);
    }
    let (mut secrets, mut labels) = (BTreeSet::new(), BTreeSet::new());
    let custom = custom_patterns(settings);
    let all_pats = custom.as_deref().unwrap_or(&f.defaults);
    let active: Vec<&(String, Regex, Prefilter)> = all_pats
        .iter()
        .filter(|(_, _, pre)| match *pre {
            Prefilter::None => true,
            Prefilter::Needle(n) => text.contains(n),
            Prefilter::BareHex64 => text.len() >= 64,
        })
        .collect();
    if !active.is_empty() {
        for line in py_splitlines(text) {
            let Some((label, _, _)) = active.iter().copied().find(|(_, rx, pre)| match *pre {
                Prefilter::None => rx.is_match(line),
                Prefilter::Needle(n) => line.contains(n) && rx.is_match(line),
                Prefilter::BareHex64 => line.trim_matches([' ', '\t']).len() == 64 && rx.is_match(line),
            }) else {
                continue;
            };
            if let Some(c) = f.assign_var.captures(line) {
                secrets.insert(c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default());
            } else if line.contains("ANTHROPIC_AUTH_TOKEN") {
                secrets.insert("ANTHROPIC_AUTH_TOKEN".to_string());
            } else {
                labels.insert(label.clone());
            }
        }
    }
    let env: BTreeSet<String> = env.into_iter().collect();
    (env.into_iter().collect(), secrets.into_iter().collect(), labels.into_iter().collect())
}

/// str.splitlines: \n, \r\n, \r and the other line boundaries Python splits on.
fn py_splitlines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    if text.is_ascii()
        && ['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e'].iter().all(|&c| !text.contains(c))
    {
        return vec![text];
    }
    let (mut out, mut start, mut skip_lf) = (Vec::new(), 0, false);
    for (i, c) in text.char_indices() {
        if skip_lf {
            skip_lf = false;
            if c == '\n' {
                start = i + 1;
                continue;
            }
        }
        if matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..i]);
            start = i + c.len_utf8();
            skip_lf = c == '\r';
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `check`: the refusal of an outbound body, or None when it is clean.
pub fn check(text: &str, prog: &str, settings: Option<&Settings>) -> Option<String> {
    let (env, secrets, labels) = scan(text, settings);
    let (has_env, has_secret) = (!env.is_empty(), !secrets.is_empty() || !labels.is_empty());
    if !has_env && !has_secret {
        return None;
    }
    let offending: Vec<&str> = env.iter().chain(&secrets).collect::<BTreeSet<_>>().into_iter().map(String::as_str).collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let clauses: Vec<String> = [("variable", "variables", &offending), ("pattern", "patterns", &label_refs)]
        .into_iter()
        .filter(|(_, _, items)| !items.is_empty())
        .map(|(s, p, items)| format!("{}: {}", if items.len() == 1 { s } else { p }, items.join(", ")))
        .collect();
    let cause = match (has_env, has_secret) {
        (true, false) => "an environment dump",
        (false, true) => "a secret shape",
        _ => "an environment dump and secret shape",
    };
    let detail = if clauses.is_empty() { String::new() } else { format!(" ({})", clauses.join("; ")) };
    Some(format!("{prog}: refusing outbound post — body holds {cause}{detail}; pass chat text on stdin or in single quotes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dump_or_a_secret_shape_is_refused_by_name_only() {
        assert_eq!(check("all good here", "fleet chat", None), None);
        let dump = "declare -x HOME=\"/root\"\ndeclare -x PATH=\"/bin\"";
        assert_eq!(check(dump, "fleet chat", None).unwrap(), "fleet chat: refusing outbound post — body holds an environment dump (variables: HOME, PATH); pass chat text on stdin or in single quotes");
        let key = concat!("token is ghp_", "abcdefghijklmnopqrstuvwx");
        assert_eq!(check(key, "fleet chat meld", None).unwrap(), "fleet chat meld: refusing outbound post — body holds a secret shape (pattern: github token); pass chat text on stdin or in single quotes");
        let set = concat!("GITHUB_TOKEN=ghp_", "abcdefghijklmnopqrstuvwx");
        assert!(check(set, "fleet chat", None).unwrap().contains("(variable: GITHUB_TOKEN)"));
    }

    #[test]
    fn default_prefilters_preserve_every_default_secret_shape_and_env_dump() {
        let cases: [(&str, String); 11] = [
            ("anthropic key", format!("{}abcdefgh", "sk-ant-")),
            ("api key", format!("{}12345678901234567890", "sk-")),
            ("github token", format!("{}_12345678901234567890", "gho")),
            ("github pat", format!("{}12345678901234567890", "github_pat_")),
            ("aws access key", format!("{}1234567890ABCDEF", "AKIA")),
            ("slack token", format!("{}b-1234567890", "xox")),
            ("private key", format!("{}RSA PRIVATE KEY-----", "-----BEGIN ")),
            ("jwt", format!("{}12345678901234567890.{}12345678901234567890", "eyJ", "eyJ")),
            ("bearer header", format!("Authorization: {} 1234567890123456", "Bearer")),
            ("seat token env", format!("{} = 1234567890abcdef", "ANTHROPIC_AUTH_TOKEN")),
            ("bare seat token", format!("  {}\t", "a".repeat(64))),
        ];
        for (label, sample) in cases {
            let (env, secrets, labels) = scan(&sample, None);
            assert!(
                !secrets.is_empty() || labels.iter().any(|l| l == label),
                "prefilter dropped default shape {label:?}: env={env:?} secrets={secrets:?} labels={labels:?}"
            );
        }
        let exports = "export FOO=1\nexport BAR=2";
        assert_eq!(scan(exports, None).0, vec!["BAR".to_string(), "FOO".to_string()]);
        assert_eq!(scan(&"x".repeat(256), None), (Vec::new(), Vec::new(), Vec::new()));
    }
}
