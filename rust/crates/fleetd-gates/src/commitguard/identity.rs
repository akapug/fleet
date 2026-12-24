
use std::collections::BTreeSet;
use std::io::Write;

use super::git::Repo;

pub const SETTING_KEY: &str = "identity_guard.allowed_identities";
pub const SKIP_ENV: &str = "FAB_IDENTITY_SKIP";
const VARS: [(&str, &str); 2] = [("author", "GIT_AUTHOR_IDENT"), ("committer", "GIT_COMMITTER_IDENT")];

#[derive(Debug, PartialEq, Eq)]
pub enum Judged {
    Ok,
    Found(String),
    Unknown(String),
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Python's `str.casefold` for the identities git carries: Unicode lower-casing plus the sharp-s fold.
fn fold(text: &str) -> String {
    text.to_lowercase().replace('\u{df}', "ss")
}

pub fn identity_of(raw: &str) -> Option<String> {
    raw.find('>').map(|end| normalize(&raw[..=end]))
}

pub fn allowed_set(text: &str) -> BTreeSet<String> {
    text.lines().map(normalize).filter(|e| !e.is_empty()).map(|e| fold(&e)).collect()
}

/// The allowed identity (as it is spelled in `text`) that `identity` misspells: at most three letters away. A
/// noreply address carries a number, and two of its digits swapped read like the right one: the refusal must show
/// both and where they part.
pub fn misspelled(identity: &str, text: &str) -> Option<String> {
    let got: Vec<char> = fold(&normalize(identity)).chars().collect();
    text.lines().map(normalize).filter(|e| !e.is_empty())
        .map(|e| (distance(&got, &fold(&e).chars().collect::<Vec<_>>()), e))
        .filter(|(d, _)| (1..=3).contains(d)).min_by_key(|(d, _)| *d).map(|(_, e)| e)
}

fn distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut left = i + 1;
        let mut up_left = i;
        for (j, y) in b.iter().enumerate() {
            let here = (up_left + usize::from(x != y)).min(left + 1).min(row[j + 1] + 1);
            up_left = row[j + 1];
            row[j] = left;
            left = here;
        }
        row[b.len()] = left;
    }
    row[b.len()]
}

/// Where two spellings part: each side's middle, without the beginning and the end they share.
fn parting(a: &str, b: &str) -> (String, String) {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    (a[head..a.len() - tail].iter().collect(), b[head..b.len() - tail].iter().collect())
}

pub fn judge(identity: Option<&str>, allowed: &BTreeSet<String>) -> Judged {
    let Some(identity) = identity else { return Judged::Unknown("git named no identity".into()) };
    if allowed.is_empty() {
        return Judged::Unknown("no allowed identities are configured".into());
    }
    let identity = normalize(identity);
    if allowed.contains(&fold(&identity)) { Judged::Ok } else { Judged::Found(identity) }
}

fn git_identity(repo: &Repo, var: &str) -> (Option<String>, Option<String>) {
    let o = repo.git(&["var", var]);
    if !o.ok() {
        let why = o.err_text();
        let why = if why.is_empty() { format!("git var exited {}", o.rc.unwrap_or(-1)) } else { why };
        return (None, Some(format!("{var}: {why}")));
    }
    match identity_of(&o.text()) {
        Some(id) => (Some(id), None),
        None => (None, Some(format!("{var} printed no identity"))),
    }
}

/// The identity this checkout's own config gives a commit that names none on its command line, when it is an
/// allowed one: a seat that typed another over it is told to type none.
fn checkout_identity(repo: &Repo, allowed: &BTreeSet<String>) -> Option<String> {
    const TYPED: [&str; 7] = [
        "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT", "GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL", "EMAIL",
    ];
    let said = |key: &str| {
        let o = repo.git_read(&["config", "--get", key], None, &TYPED, 4096);
        o.ok().then(|| normalize(&o.text())).filter(|v| !v.is_empty())
    };
    let own = format!("{} <{}>", said("user.name")?, said("user.email")?);
    (judge(Some(&own), allowed) == Judged::Ok).then_some(own)
}

pub fn report(found: &[(String, String)], own: Option<&str>, allow: &str, setting: &str, warned: &[String], err: &mut dyn Write) -> i32 {
    for why in warned {
        let _ = writeln!(err, "[fab identity] WARNING: {why} -- identity NOT checked for that side of this commit.");
    }
    if found.is_empty() {
        return 0;
    }
    let _ = writeln!(err, "[fab identity] REFUSED: this commit's identity is not one of the allowed commit identities; name yours with git config user.name / user.email, or add it to the fab setting {setting} (the command is below).");
    for (label, identity) in found {
        let _ = writeln!(err, "[fab identity]   {label}: {identity}");
    }
    for identity in found.iter().map(|(_, id)| id).collect::<BTreeSet<_>>() {
        if let Some(right) = misspelled(identity, allow) {
            let (wrote, meant) = parting(identity, &right);
            let _ = writeln!(err, "[fab identity] MISSPELLED: an allowed one is {right} -- yours has `{wrote}` where it has `{meant}`. Copy it, or drop -c user.name / -c user.email where the repository's own config names it.");
        }
    }
    if let Some(own) = own {
        let _ = writeln!(err, "[fab identity] This checkout already names {own}, which is allowed: run the same commit again without\n[fab identity] its `-c user.name`/`-c user.email`, `--author` and GIT_AUTHOR_*/GIT_COMMITTER_* words, and git fills it in.");
        return 1;
    }
    let _ = write!(
        err,
        "[fab identity] The allowed identities are the `{setting}` setting\n\
[fab identity] (fab settings explain {setting}). Owner ruling (task/6710):\n\
[fab identity] no commit is authored or committed under an identity\n\
[fab identity] that setting does not carry.\n\
[fab identity] Set yours -- git config user.name / user.email -- or\n\
[fab identity] add it: fab settings set {setting} '[\"Name <mail>\"]' --because <why>\n\
[fab identity] Skip this one commit: {SKIP_ENV}=1, honoured only under the\n\
[fab identity] bypass lease naming it (land.bnw_lease skips=)\n"
    );
    1
}

pub fn main(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    let option = |flag: &str| {
        let mut value = None;
        for (i, t) in args.iter().enumerate() {
            if t == flag && i + 1 < args.len() {
                value = Some(args[i + 1].clone());
            } else if let Some(v) = t.strip_prefix(&format!("{flag}=")) {
                value = Some(v.to_owned());
            }
        }
        value
    };
    let allow = option("--allow").unwrap_or_default();
    let allowed = allowed_set(&allow);
    let setting = option("--setting").unwrap_or_else(|| SETTING_KEY.to_owned());
    if allowed.is_empty() {
        let _ = write!(err, "[fab identity] WARNING: no allowed identities were configured (the hook carries none) --\n[fab identity] identity check SKIPPED; reinstall: fab work install-guard --apply\n");
        return 0;
    }
    let (mut found, mut warned) = (Vec::new(), Vec::new());
    for (label, var) in VARS {
        let (identity, why) = git_identity(repo, var);
        match judge(identity.as_deref(), &allowed) {
            Judged::Found(id) => found.push((label.to_owned(), id)),
            Judged::Unknown(detail) => warned.push(why.unwrap_or(detail)),
            Judged::Ok => {}
        }
    }
    let own = if found.is_empty() { None } else { checkout_identity(repo, &allowed) };
    report(&found, own.as_deref(), &allow, &setting, &warned, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judge_folds_case_and_whitespace_and_keeps_unknown_apart() {
        let allowed = allowed_set("Ann Example <ann@example.com>\n\n  Bob   <bob@example.com> ");
        assert_eq!(judge(Some("ann example  <ANN@example.com>"), &allowed), Judged::Ok);
        assert_eq!(judge(Some("Eve <eve@example.com>"), &allowed), Judged::Found("Eve <eve@example.com>".into()));
        assert!(matches!(judge(None, &allowed), Judged::Unknown(_)));
        assert!(matches!(judge(Some("Ann <ann@example.com>"), &BTreeSet::new()), Judged::Unknown(_)));
        assert_eq!(identity_of("Ann Example <ann@example.com> 1700000000 +0000").as_deref(), Some("Ann Example <ann@example.com>"));
        assert_eq!(identity_of("no address here"), None);
    }

    #[test]
    fn a_misspelled_allowed_identity_is_shown_beside_the_right_one() {
        let allow = "Bob <bob@example.com>\nAnn Example <215816+ann@example.com>";
        let said = |id: &str| {
            let mut err = Vec::new();
            assert_eq!(report(&[("author".into(), id.into()), ("committer".into(), id.into())], None, allow, SETTING_KEY, &[], &mut err), 1);
            String::from_utf8(err).unwrap()
        };
        let near = said("Ann Example <216815+ann@example.com>");
        assert_eq!(near.matches("MISSPELLED").count(), 1, "{near}");
        assert!(near.contains("an allowed one is Ann Example <215816+ann@example.com> -- yours has `6815` where it has `5816`"), "{near}");
        assert!(said("Ann Exmple <215816+ann@example.com>").contains("yours has `` where it has `a`"));
        assert!(!said("Eve Other <eve@example.org>").contains("MISSPELLED"));
        assert!(!said("Ann Example <ann@example.com>").contains("MISSPELLED"), "an address without its number is another one, not a slip");
    }
}
