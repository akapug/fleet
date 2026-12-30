
use serde_json::Value;

pub const SKIP_ENV: &str = "FLEET_SHA_GUARD_SKIP";
const REFUSE_PREFIX_MIN: usize = 10;

pub fn refusal() -> String {
    format!("fleet chat: refusing to post a padded short sha — resolve it ($(git rev-parse <prefix>)), or to correct it set {SKIP_ENV}=1 and quote the correct sha beside it")
}

fn hex(c: char) -> bool { c.is_ascii_digit() || ('a'..='f').contains(&c) }
fn word(c: char) -> bool { c == '_' || c.is_alphanumeric() }

/// `tokens`: each `\b[0-9a-f]{40}\b` once, in order.
pub fn tokens(text: &str) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    for i in 0..cs.len().saturating_sub(39) {
        if (i > 0 && word(cs[i - 1])) || (i + 40 < cs.len() && word(cs[i + 40])) || !cs[i..i + 40].iter().all(|c| hex(*c)) {
            continue;
        }
        let tok: String = cs[i..i + 40].iter().collect();
        if !out.contains(&tok) { out.push(tok); }
    }
    out
}

/// One measured token: (token, the prefix that resolves, the object it resolves to).
pub type Finding = (String, Option<String>, Option<String>);

/// `findings`: each token of the text the caller's checkout can't name, as the client measured it.
pub fn findings(text: &str, measured: Option<&Value>) -> Vec<Finding> {
    let (mut toks, mut out) = (tokens(text), Vec::new());
    for got in measured.and_then(Value::as_array).into_iter().flatten() {
        let Some(tok) = got.get("token").and_then(Value::as_str).filter(|t| toks.iter().any(|x| x == t)) else { continue };
        let (prefix, real) = (got.get("prefix"), got.get("real"));
        if prefix.is_none_or(Value::is_null) && real.is_none_or(Value::is_null) {
            out.push((tok.to_string(), None, None));
        } else if let (Some(p), Some(r)) = (prefix.and_then(Value::as_str), real.and_then(Value::as_str)) {
            let ok = (7..=12).contains(&p.len()) && p.chars().all(hex) && tok.starts_with(p)
                && matches!(r.len(), 40 | 64) && r.chars().all(hex) && r != tok;
            if !ok { continue; }
            out.push((tok.to_string(), Some(p.to_string()), Some(r.to_string())));
        } else {
            continue;
        }
        toks.retain(|t| t != tok);
    }
    out
}

fn padded(f: &Finding) -> bool { f.1.as_ref().is_some_and(|p| p.len() >= REFUSE_PREFIX_MIN) }

fn corrected(text: &str, tok: &str, found: &[Finding]) -> bool {
    let head = &tok[..REFUSE_PREFIX_MIN];
    tokens(text).iter().any(|t| t != tok && !found.iter().any(|f| f.0 == *t) && t.starts_with(head))
}

fn lines(text: &str, f: &Finding, found: &[Finding], skip: bool) -> String {
    let (tok, prefix, real) = f;
    let mid = prefix.as_deref().map_or_else(String::new, |p| format!(
        "Its {}-char prefix {p} DOES resolve here, to a DIFFERENT object:\n      you wrote:  {tok}\n      resolves:   {}\n  If you meant that object, the rest of the token is not its hex —\n  a padded short sha looks exactly like this.\n",
        p.len(), real.as_deref().unwrap_or("")
    ));
    let tail = match (padded(f), skip, prefix) {
        (true, true, _) if corrected(text, tok, found) => format!("  Sent: {SKIP_ENV}=1 and the correct sha is quoted beside it, a correction."),
        (true, true, _) => format!(
            "  REFUSED — {SKIP_ENV}=1 admits only a correction, and this message does not quote\n  the correct sha. Quote the correct sha beside it: {}",
            real.as_deref().unwrap_or("")
        ),
        (true, false, Some(p)) => format!(
            "  REFUSED — a {}-char prefix resolving to a different object is measured, not ambiguous.\n  Resolve it instead: TIP=$(git rev-parse {p}) and interpolate $TIP.\n  Quoting this token to correct it is the one honest case: {SKIP_ENV}=1,\n  with the correct sha quoted beside it.",
            p.len()
        ),
        _ => format!("fleet: WARNING, sent anyway: {tok} names no object in this checkout; that does not prove it wrong (another repo, a fork, a lane not fetched here)"),
    };
    format!("{mid}{tail}")
}

/// `judge`: (refused?, the warning blocks), from what the client measured (`client.shas`, `client.sha_skip`).
pub fn judge(text: &str, client: Option<&Value>) -> (bool, Vec<String>) {
    let skip = crate::render::truthy(client.and_then(|c| c.get("sha_skip")));
    let found = findings(text, client.and_then(|c| c.get("shas")));
    let said = found.iter().map(|f| lines(text, f, &found, skip)).collect();
    (found.iter().any(|f| padded(f) && !(skip && corrected(text, &f.0, &found))), said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_last_line_of_a_sha_warning_says_what_it_warns_of() {
        let tok = "0123456789abcdef0123456789abcdef01234567";
        let near = json!({"shas": [{"token": tok, "prefix": "0123456", "real": "0123456fffffffffffffffffffffffffffffffff"}]});
        for client in [json!({"shas": [{"token": tok, "prefix": null, "real": null}]}), near] {
            let (refused, said) = judge(&format!("land {tok}"), Some(&client));
            let last = said[0].lines().last().unwrap();
            assert!(!refused && last.contains(tok) && last.contains("checkout") && last.to_lowercase().contains("sent"), "{last:?}");
        }
        let two = "89abcdef0123456789abcdef0123456789abcdef";
        let (_, said) = judge(&format!("land {tok} and {two}"), Some(&json!({"shas": [{"token": tok, "prefix": null, "real": null}, {"token": two, "prefix": null, "real": null}]})));
        assert!(said.len() == 2 && said.iter().zip([tok, two]).all(|(s, t)| s.lines().last().unwrap().contains(t)), "each on its own: {said:?}");
    }

    #[test]
    fn a_padded_prefix_is_refused_and_an_unknown_sha_only_warned() {
        let tok = "0123456789abcdef0123456789abcdef01234567";
        let real = "0123456789ffffffffffffffffffffffffffffff";
        let client = json!({"shas": [{"token": tok, "prefix": "0123456789", "real": real}]});
        let (refused, said) = judge(&format!("land {tok} now"), Some(&client));
        assert!(refused && said[0].contains("REFUSED — a 10-char prefix"));
        let unknown = json!({"shas": [{"token": tok, "prefix": null, "real": null}]});
        let (refused, said) = judge(&format!("land {tok}"), Some(&unknown));
        let warned: Vec<&str> = said[0].lines().collect();
        assert!(!refused && warned.len() == 1 && warned[0].contains(tok) && warned[0].contains("sent anyway"), "{:?}", said[0]);
        assert_eq!(judge("no sha here", Some(&client)), (false, vec![]));
    }
}
