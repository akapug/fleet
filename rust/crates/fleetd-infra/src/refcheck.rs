
/// Validate a full git ref (`refs/...`) per `git-check-ref-format(1)` without rejecting legal nested branch
/// components (e.g. `refs/remotes/origin/release/-v1`, `refs/remotes/origin/foo./bar`).
pub fn valid_full_ref(reference: &str) -> bool {
    if !reference.starts_with("refs/")
        || reference.ends_with('/')
        || reference.ends_with('.')
        || reference.contains("..")
        || reference.contains("@{")
        || reference.bytes().any(|b| b <= 0x20 || b == 0x7f || b"~^:?*[\\".contains(&b))
    {
        return false;
    }
    let parts: Vec<&str> = reference.split('/').collect();
    if parts.len() < 3 || parts[1].starts_with('-') || parts.iter().any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock")) {
        return false;
    }
    match parts[1] {
        "remotes" => parts.len() >= 4 && !parts[2].starts_with('-') && !parts[3].starts_with('-'),
        "heads" => !parts[2].starts_with('-'),
        _ => true,
    }
}