//! Who may read a dispatch row's code: the per-project audience at the send writer.
//!
//! The send writer grants `world` only after matching the repository's common Git directory to
//! its registered project's. An unrelated private checkout nested inside it does not inherit `world`.

/// The catalog key naming the routes whose terms read public-code-only.
pub const ROUTES_KEY: &str = "dispatches.public_code_only_routes";
/// The project-scoped catalog key naming who may read a project's code through a dispatch row.
pub const AUDIENCE_KEY: &str = "dispatches.audience";
/// A world project's code is any route's to read.
pub const WORLD: &str = "world";
/// The shipped default: a private project's code reaches no public-code-only route.
pub const PRIVATE: &str = "private";

/// A shell pattern matched casefolded, `*` a wildcard.
pub fn pattern_hits(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.trim().to_lowercase().chars().collect();
    let txt: Vec<char> = name.trim().to_lowercase().chars().collect();
    if pat.is_empty() || txt.is_empty() {
        return false;
    }
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut guess) = (usize::MAX, 0usize);
    while ti < txt.len() {
        if pi < pat.len() && pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = pi;
            pi += 1;
            guess = ti;
        } else if star != usize::MAX {
            pi = star + 1;
            guess += 1;
            ti = guess;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// The recipient's route as the seat register holds it.
#[derive(Clone, Copy, Debug)]
pub struct SeatRoute<'a> {
    pub family: Option<&'a str>,
    pub model: Option<&'a str>,
    pub upstream_model: Option<&'a str>,
}

/// What the seat register answered about the recipient.
#[derive(Clone, Copy)]
pub enum SeatRegister<'a> {
    /// The register read the recipient: judge by its family, model and upstream_model.
    Read(SeatRoute<'a>),
    Blank,
    /// The register read failed (`what` names the failure): no answer, so the recipient is judged
    /// public-code-only. A leak cannot be recalled; a refusal costs a re-route.
    Unread(&'static str),
}

fn public_only<'a>(patterns: &'a [String], names: &[&str]) -> Option<&'a str> {
    // The catalog's `words` law makes the value a list; a blank pattern names no route.
    for p in patterns {
        if p.trim().is_empty() {
            continue;
        }
        if names.iter().any(|n| !n.trim().is_empty() && pattern_hits(p, n)) {
            return Some(p.as_str());
        }
    }
    None
}

/// `(public_only, said)`: whether the recipient's route reads public-code-only, and the words that say why.
fn recipient_route(
    recipient: &str,
    routes: &[String],
    register: SeatRegister<'_>,
) -> (bool, Option<String>) {
    match register {
        SeatRegister::Unread(what) => (
            true,
            Some(format!(
                "its seat record did not read ({what}), so its route is judged public-code-only"
            )),
        ),
        SeatRegister::Read(route) => {
            let mut names: Vec<&str> = Vec::new();
            names.extend(route.family);
            names.extend(route.model);
            names.extend(route.upstream_model);
            match public_only(routes, &names) {
                Some(hit) => (
                    true,
                    Some(format!("its route {hit} is public-code-only ({ROUTES_KEY})")),
                ),
                None => (false, None),
            }
        }
        SeatRegister::Blank => match public_only(routes, &[recipient]) {
            Some(hit) => (
                true,
                Some(format!(
                    "it has no seat record and its name {recipient} is a public-code-only route ({hit})"
                )),
            ),
            None => (false, None),
        },
    }
}

fn project_audience(audience: Option<&str>) -> &'static str {
    match audience.map(str::trim) {
        Some(WORLD) => WORLD,
        _ => PRIVATE,
    }
}

pub fn check(
    recipient: &str,
    routes: &[String],
    register: SeatRegister<'_>,
    audience: Option<&str>,
    repo: Option<&str>,
    public_tip: Option<bool>,
) -> Result<(), String> {
    let (public_only, said) = recipient_route(recipient, routes, register);
    let said = said.unwrap_or_else(|| "its route is not public-code-only".to_string());
    if !public_only {
        return Ok(());
    }
    let Some(repo) = repo.filter(|r| !r.trim().is_empty()) else {
        return Err(format!(
            "@{recipient} may read only public code ({said}), and the send names no repository to judge it \
             by: name it with --repo"
        ));
    };
    if project_audience(audience) == WORLD {
        return Ok(());
    }
    if public_tip == Some(true) {
        return Ok(());
    }
    let unpublic = match public_tip {
        Some(false) => "no public remote advertises a branch or tag that reaches it",
        _ => "the tip's public advertisement did not read, so it is judged private",
    };
    Err(format!(
        "@{recipient} may read only public code ({said}); {repo} is a private project and tip {tip} is \
         private: {unpublic}. Send it to a seat on another route, push it to a public branch first, or set \
         the project world (`fab settings set {AUDIENCE_KEY} world --project P`)",
        tip = repo_tip_label(repo)
    ))
}

fn repo_tip_label(repo: &str) -> String {
    repo.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes() -> Vec<String> {
        vec![
            "openrouter".into(),
            "ocgo-*-beam".into(),
            "ocgo-*-ds41free".into(),
        ]
    }

    #[test]
    fn a_family_on_a_public_code_only_route_is_named() {
        let rs = routes();
        let register = SeatRegister::Read(SeatRoute {
            family: Some("ocgo-gate-host-b-ds41free"),
            model: Some("deepseek-v4.1-flash-free"),
            upstream_model: None,
        });
        let (public_only, said) = recipient_route("ocgo-gate-host-b-ds41free", &rs, register);
        assert!(public_only, "the family is on a named route: {said:?}");
        assert!(said.unwrap().contains(ROUTES_KEY));
    }

    #[test]
    fn a_route_no_pattern_names_is_admitted_with_no_git_read() {
        let rs = routes();
        let register = SeatRegister::Read(SeatRoute {
            family: Some("fleet-worker-qwen"),
            model: Some("qwen4"),
            upstream_model: None,
        });
        let (public_only, said) = recipient_route("fleet-worker-qwen", &rs, register);
        assert!(!public_only, "no pattern names this family: {said:?}");
        assert!(said.is_none());
    }

    #[test]
    fn an_unread_register_judges_the_recipient_public_code_only() {
        let rs = routes();
        let (public_only, said) = recipient_route("anyone", &rs, SeatRegister::Unread("OSError"));
        assert!(public_only, "a register that did not read is no answer: {said:?}");
    }

    #[test]
    fn private_code_to_a_free_route_is_refused_and_world_is_not() {
        let rs = routes();
        let register = SeatRegister::Read(SeatRoute {
            family: Some("ocgo-gate-host-b-ds41free"),
            model: None,
            upstream_model: None,
        });
        let refusal = check(
            "ocgo-gate-host-b-ds41free",
            &rs,
            register,
            Some(PRIVATE),
            Some("/srv/private-project"),
            Some(false),
        )
        .expect_err("a private project's tip must not reach a free route");
        assert!(refusal.contains(ROUTES_KEY), "{refusal}");
        assert!(refusal.contains("--project"), "{refusal}");
        assert!(
            check(
                "ocgo-gate-host-b-ds41free",
                &rs,
                register,
                Some(WORLD),
                Some("/srv/private-project"),
                Some(false),
            )
            .is_ok(),
            "a world project's code is any route's to read"
        );
        assert!(
            check(
                "ocgo-gate-host-b-ds41free",
                &rs,
                register,
                Some(PRIVATE),
                Some("/srv/public-project"),
                Some(true),
            )
            .is_ok(),
            "a public tip is any route's to read"
        );
        assert!(
            check(
                "ocgo-gate-host-b-ds41free",
                &rs,
                register,
                Some(PRIVATE),
                None,
                Some(false),
            )
            .is_err(),
            "no repository named is no answer: refuse"
        );
        assert!(
            check(
                "fleet-worker-qwen",
                &rs,
                SeatRegister::Read(SeatRoute {
                    family: Some("fleet-worker-qwen"),
                    model: None,
                    upstream_model: None,
                }),
                Some(PRIVATE),
                None,
                Some(false),
            )
            .is_ok(),
            "a recipient on no public-code-only route is admitted with no git read"
        );
    }
}