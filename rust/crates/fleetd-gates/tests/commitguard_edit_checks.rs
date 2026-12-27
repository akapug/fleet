//! Offline push-guard smoke for a checkout without the development hook checker.

// danger: secret: reading a local branch is not proof that its commits are public.
#[test]
fn an_approved_file_url_does_not_prove_publication() {
    use crate::commitguard::{git::Repo, upstream};
    let home = crate::testhome::Home::new("upstream");
    let repo = Repo::at(home.path());
    let url = format!("file://{}", home.path().display());
    home.settings(&serde_json::json!({"judge.attribution_upstreams": [&url]}).to_string());
    assert!(repo.git(&["init", "-q", "-b", "main"]).ok());
    assert!(repo.git(&["-c", "user.name=Example", "-c", "user.email=dev@example.invalid", "commit", "-q", "--allow-empty", "-m", "base"]).ok());
    assert!(repo.git(&["remote", "add", "upstream", &url]).ok());
    let refs = repo.git(&["ls-remote", "--heads", "--", &url]);
    assert!(refs.ok() && refs.text().contains("refs/heads/main"));
    let mut answer = Vec::new();
    assert_eq!(upstream::main(&["origin".into()], &repo, home.path(), &mut answer), 0);
    assert!(answer.is_empty());
}
