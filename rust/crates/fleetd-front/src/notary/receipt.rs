
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, PyJson};
use std::path::{Path, PathBuf};

pub use fleetd_infra::notary_receipt::{is_sha, line, read, Read};

pub const USAGE: &str = "usage: fleet notary SHA [--repo CHECKOUT] [--json]";
pub const WRITE_LAND_RECEIPT_USAGE: &str = "usage: fleetd notary write-land-receipt SHA --base BASE [--repo CHECKOUT] [--ref REF] [--verdict VERDICT] [--module NAME]... [--ran NAME]... [--entry NAME] [--policy NAME]";

/// CLI handler for `fleetd notary write-land-receipt` with explicit `fleet_home` and `fab_home`.
/// Returns `(exit_code, stdout, stderr)`.
pub fn write_land_receipt_cli_in(
    args: &[String],
    fleet_home: &Path,
    fab_home: &Path,
) -> (i32, String, String) {
    let usage_err = |why: &str| {
        (2, String::new(), format!("notary write-land-receipt: {why}\n{WRITE_LAND_RECEIPT_USAGE}\n"))
    };
    let mut sha: Option<String> = None;
    let mut base: Option<String> = None;
    let mut repo: Option<PathBuf> = None;
    let mut trunk_ref = "refs/heads/main".to_owned();
    let mut verdict = "PASS".to_owned();
    let mut entry = "land".to_owned();
    let mut policy = "scripts-land".to_owned();
    let mut modules: Vec<String> = Vec::new();
    let mut ran: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--help" || arg == "-h" {
            return (0, format!("{WRITE_LAND_RECEIPT_USAGE}\n"), String::new());
        }
        if let Some(v) = arg.strip_prefix("--base=") {
            if v.is_empty() { return usage_err("--base needs a value"); }
            base = Some(v.to_owned());
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--repo=") {
            if v.is_empty() { return usage_err("--repo needs a value"); }
            repo = Some(PathBuf::from(v));
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--ref=") {
            if v.is_empty() { return usage_err("--ref needs a value"); }
            trunk_ref = v.to_owned();
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--verdict=") {
            if v.is_empty() { return usage_err("--verdict needs a value"); }
            verdict = v.to_owned();
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--entry=") {
            if v.is_empty() { return usage_err("--entry needs a value"); }
            entry = v.to_owned();
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--policy=") {
            if v.is_empty() { return usage_err("--policy needs a value"); }
            policy = v.to_owned();
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--module=") {
            if v.is_empty() { return usage_err("--module needs a value"); }
            modules.push(v.to_owned());
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--ran=") {
            if v.is_empty() { return usage_err("--ran needs a value"); }
            ran.push(v.to_owned());
            i += 1;
            continue;
        }
        let next = |idx: &mut usize, flag: &str| -> Result<String, (i32, String, String)> {
            match args.get(*idx + 1).filter(|v| !v.is_empty()) {
                Some(v) => { *idx += 2; Ok(v.clone()) }
                None => Err(usage_err(&format!("{flag} needs a value"))),
            }
        };
        match arg {
            "--base" => match next(&mut i, "--base") { Ok(v) => base = Some(v), Err(e) => return e },
            "--repo" => match next(&mut i, "--repo") { Ok(v) => repo = Some(PathBuf::from(v)), Err(e) => return e },
            "--ref" => match next(&mut i, "--ref") { Ok(v) => trunk_ref = v, Err(e) => return e },
            "--verdict" => match next(&mut i, "--verdict") { Ok(v) => verdict = v, Err(e) => return e },
            "--entry" => match next(&mut i, "--entry") { Ok(v) => entry = v, Err(e) => return e },
            "--policy" => match next(&mut i, "--policy") { Ok(v) => policy = v, Err(e) => return e },
            "--module" => match next(&mut i, "--module") { Ok(v) => modules.push(v), Err(e) => return e },
            "--ran" => match next(&mut i, "--ran") { Ok(v) => ran.push(v), Err(e) => return e },
            other if sha.is_none() && !other.starts_with('-') => {
                sha = Some(other.to_owned());
                i += 1;
            }
            other => return usage_err(&format!("unknown argument {other:?}")),
        }
    }
    let Some(sha) = sha else { return usage_err("SHA is required"); };
    let Some(base) = base else { return usage_err("--base is required"); };
    if !is_sha(&sha) || !is_sha(&base) {
        return usage_err("SHA and --base must be 40 or 64 lowercase hex characters");
    }
    let work_repo = match repo.or_else(|| std::env::current_dir().ok()) {
        Some(p) if p.is_dir() => p,
        _ => return (1, String::new(), "notary write-land-receipt: repository is not a directory\n".into()),
    };
    let at = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
    let spec = fleetd_gates::land::door::driver::LandReceipt {
        base: &base,
        head: &sha,
        expected_tree: None,
        trunk_ref: &trunk_ref,
        destination: "origin",
        entry: &entry,
        policy: &policy,
        verdict: &verdict,
        modules,
        ran,
        at,
    };
    match fleetd_gates::land::door::driver::write_land_receipt(&work_repo, fleet_home, fab_home, &spec) {
        Ok(path) => (0, format!("{}\n", path.display()), String::new()),
        Err(why) => (1, String::new(), format!("notary write-land-receipt: {why}\n")),
    }
}

/// CLI handler for `fleetd notary write-land-receipt` resolving `FLEET_HOME` / `FAB_HOME` from process env.
pub fn write_land_receipt_cli(args: &[String]) -> (i32, String, String) {
    let fleet_home = std::env::var("FLEET_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("MELD_HOME").ok().filter(|v| !v.trim().is_empty()))
        .map(PathBuf::from)
        .or_else(|| std::env::var("HOME").ok().filter(|v| !v.trim().is_empty()).map(|h| PathBuf::from(h).join(".fleet")))
        .unwrap_or_default();
    let Some(fab_home) = fleetd_infra::fabhome::fab_home() else {
        return (1, String::new(), "notary write-land-receipt: cannot resolve fab home\n".into());
    };
    write_land_receipt_cli_in(args, &fleet_home, &fab_home)
}

pub fn serve(args: &[String], cwd: Option<&str>, fab_home: &Path) -> CliAnswer {
    let refuse = |why: String| CliAnswer::refuse(2, format!("notary: {why}\n{USAGE}"));
    let (mut sha, mut repo, mut as_json, mut extra) = (None, None, false, Vec::new());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--repo" => match args.get(i + 1).filter(|v| !v.starts_with('-')) {
                Some(v) => {
                    repo = Some(v.clone());
                    i += 1;
                }
                None => return refuse("argument --repo: expected one argument".into()),
            },
            w if w.starts_with("--repo=") => repo = Some(w["--repo=".len()..].to_owned()),
            w if sha.is_none() && !w.starts_with('-') => sha = Some(w.to_owned()),
            w => extra.push(w.to_owned()),
        }
        i += 1;
    }
    if !extra.is_empty() {
        return refuse(format!("unrecognized arguments: {}", extra.join(" ")));
    }
    let Some(sha) = sha else { return refuse("the following arguments are required: sha".into()) };
    if !is_sha(&sha) {
        return refuse("SHA must be forty or sixty four hexadecimal characters".into());
    }
    let base = repo
        .or_else(|| cwd.filter(|c| !c.is_empty()).map(str::to_owned))
        .or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string()));
    let repository = base.map(PathBuf::from).map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let Some(repository) = repository.filter(|p| p.is_dir()) else {
        return CliAnswer::refuse(2, "notary: repository is not a directory".into());
    };
    let got = read(&repository, &sha, fab_home);
    let rc = if matches!(got.state, "unaltered" | "absent") { 0 } else { 1 };
    if as_json {
        let mut body = vec![("receipt".to_owned(), PyJson::Str(got.state.into()))];
        match (&got.raw, &got.record) {
            (Some(raw), _) => body.push(("values".into(), pyjson::loads(raw).unwrap_or(PyJson::Null))),
            (None, Some(record)) => body.push(("values".into(), record.clone())),
            (None, None) => body.push(("why".into(), PyJson::Str(got.reason.clone()))),
        }
        return CliAnswer::out(rc, vec![pyjson::dumps_spaced_utf8(&PyJson::Object(body))]);
    }
    CliAnswer::out(rc, vec![line(&got)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_matches_expected_hex_pattern() {
        assert!(is_sha(&"a".repeat(40)) && is_sha(&"0".repeat(64)));
        for bad in ["", &"A".repeat(40), &"a".repeat(41), &"g".repeat(40)] {
            assert!(!is_sha(bad), "{bad}");
        }
    }
}
