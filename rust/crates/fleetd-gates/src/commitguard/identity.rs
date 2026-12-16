//! WHO WROTE THIS COMMIT (gen3 land/pushhook/scanners/identity_guard.py, task/6710): refuse a commit whose author or
//! committer identity is not one of the `identity_guard.allowed_identities` the installer baked into the hook as `--allow`.
//! The identity is asked of git (`git var GIT_AUTHOR_IDENT` / `GIT_COMMITTER_IDENT`), never reconstructed; the comparison is
//! whitespace-collapsed and case-folded. A side git cannot name WARNS (UNKNOWN is not OK and not FOUND). Exit 0 or 1.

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

/// gen3 `identity_of`: `Name <email>` up to the first `>`, normalized; None when the line carries none.
pub fn identity_of(raw: &str) -> Option<String> {
    raw.find('>').map(|end| normalize(&raw[..=end]))
}

/// gen3 `allowed_set`: one identity per line, normalized and folded.
pub fn allowed_set(text: &str) -> BTreeSet<String> {
    text.lines().map(normalize).filter(|e| !e.is_empty()).map(|e| fold(&e)).collect()
}

/// gen3 `judge`.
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

/// gen3 `report`: the operator's lines; the exit code.
pub fn report(found: &[(String, String)], setting: &str, warned: &[String], err: &mut dyn Write) -> i32 {
    for why in warned {
        let _ = writeln!(err, "[fab identity] WARNING: {why} -- identity NOT checked for that side of this commit.");
    }
    if found.is_empty() {
        return 0;
    }
    let _ = writeln!(err, "[fab identity] REFUSED: this commit's identity is not one of the allowed commit identities; name yours with git config user.name / user.email, or add it with fab settings set {setting}.");
    for (label, identity) in found {
        let _ = writeln!(err, "[fab identity]   {label}: {identity}");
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

/// `fleetd commit-guard identity --allow IDENTITIES [--setting KEY]` (gen3 `main`; the last spelling of a flag wins).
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
    let allowed = allowed_set(&option("--allow").unwrap_or_default());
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
    report(&found, &setting, &warned, err)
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
}
