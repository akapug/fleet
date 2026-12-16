//! Startup brief budget (gen3 `fleetd/brief_budget.py`, bbc03dc84192 + a74e0b8495db).

use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::val::to_serde;
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 12_000;
const BRIEF_READ_MAX: u64 = 1024 * 1024;
pub const PUBLIC_SLICE_KEY: &str = "brief_budget.public_slice_max_bytes";
const FILES: [&str; 3] = ["AGENTS.md", "culture/plain/rules.md", "culture/plain/agents.json"];

pub fn public_slice_max_bytes() -> Result<u64, String> {
    Catalog::shipped_fleet().default_of(PUBLIC_SLICE_KEY).map(to_serde).and_then(|v| v.as_u64()).ok_or_else(|| format!("shipped catalog missing {PUBLIC_SLICE_KEY}"))
}

pub fn default_brief() -> Result<String, String> {
    let cat = Catalog::shipped_fleet();
    let get = |k: &str| cat.default_of(k).map(to_serde).ok_or_else(|| format!("shipped catalog missing {k}"));
    if get("fleet.culture")?.as_str() != Some("plain") { return Err("the core startup budget requires plain as the shipped default".into()); }
    let sub = |s: &str| [("seat", "seat"), ("role", "lead"), ("room", "main"), ("room_flag", ""), ("arm", ""), ("expiry", ""), ("lanes", "")]
        .iter().fold(s.to_owned(), |acc, (k, v)| acc.replace(&format!("{{{k}}}"), v));
    let list = |k: &str| -> Result<Vec<String>, String> { get(k)?.as_array().ok_or_else(|| format!("{k} is not a list"))?.iter().map(|v| v.as_str().map(sub).ok_or_else(|| format!("{k} holds non-text"))).collect() };
    let mut lines = list("seats.brief_steps")?;
    let mut mid = vec![get("seats.brief_pm_line")?.as_str().ok_or("seats.brief_pm_line")?.to_owned(), sub(get("seats.brief_team_line")?.as_str().ok_or("seats.brief_team_line")?)];
    mid.extend(list("seats.brief_pm_lines")?);
    let at = lines.len().min(1);
    lines.splice(at..at, mid);
    Ok(lines.join("\n"))
}

pub fn check(root: &Path, brief: &str, extra: &str) -> Result<u64, String> {
    let mut total = (brief.len() as u64)
        .saturating_add(extra.len() as u64)
        .saturating_add((FILES.len() + 1) as u64);
    for rel in FILES {
        let (raw, _) = fleetd_infra::fs::read_no_follow(&root.join(rel), BRIEF_READ_MAX, false)
            .map_err(|e| format!("{rel}: {e}"))?;
        total = total.saturating_add(
            String::from_utf8(raw)
                .map_err(|e| format!("{rel}: not UTF-8: {e}"))?
                .len() as u64,
        );
    }
    if total > MAX_BYTES { return Err(format!("{total} bytes ({} budget tokens) exceeds {MAX_BYTES} bytes; shorten the startup brief or rules", total.div_ceil(4))); }
    Ok(total)
}

pub const USAGE: &str = "usage: fleetd brief-budget [--brief-file FILE]";

#[derive(Debug, PartialEq, Eq)]
enum CliAction<'a> {
    Help,
    Default,
    BriefFile(&'a str),
    Refuse(&'static str),
}

fn parse_cli_args(args: &[String]) -> CliAction<'_> {
    // A split filename is data, even when it is literally `-h` or `--help`.
    if let [f, p] = args {
        if f == "--brief-file" && !p.is_empty() {
            return CliAction::BriefFile(p.as_str());
        }
    }
    if fleetd_infra::argv::asks_help(args) {
        return CliAction::Help;
    }
    match args {
        [] => CliAction::Default,
        [single] => match single.strip_prefix("--brief-file=") {
            Some(p) if !p.is_empty() => CliAction::BriefFile(p),
            _ => CliAction::Refuse(USAGE),
        },
        _ => CliAction::Refuse(USAGE),
    }
}

pub fn cli(args: &[String]) -> i32 {
    let brief = match parse_cli_args(args) {
        CliAction::Help => {
            println!("{USAGE}");
            return 0;
        }
        CliAction::Refuse(usage) => {
            eprintln!("startup budget: {usage}");
            return 2;
        }
        CliAction::Default => default_brief(),
        CliAction::BriefFile(p) => fleetd_infra::fs::read_no_follow(Path::new(p), BRIEF_READ_MAX, false)
            .map_err(|e| format!("{p}: {e}"))
            .and_then(|(b, _)| String::from_utf8(b).map_err(|e| e.to_string())),
    };
    let root = std::env::current_exe().ok().and_then(|p| p.parent().and_then(|b| b.parent()).map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("."));
    let bar = public_slice_max_bytes();
    match (brief, bar) {
        (Ok(b), Ok(bar)) => match check(&root, &b, "") {
            Ok(bytes) => {
                let doc = serde_json::json!({"bytes": bytes, "budget_tokens": bytes.div_ceil(4), "limit_bytes": MAX_BYTES, "bar_key": PUBLIC_SLICE_KEY, "bar_bytes": bar});
                println!("{}", String::from_utf8_lossy(&fleetd_infra::json::encode(&doc).unwrap_or_default()));
                0
            }
            Err(e) => { println!("startup budget: {e}"); 1 }
        },
        (Err(e), _) | (_, Err(e)) => { println!("startup budget: {e}"); 1 }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn hardening_check_bounds_file_read_before_allocating_oversized_file() {
        let dir = std::env::temp_dir().join(format!(
            "hardening-brief-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("culture/plain")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), vec![b'a'; 1_500_000]).unwrap();
        for rel in &FILES[1..] {
            std::fs::write(dir.join(rel), "ok\n").unwrap();
        }
        let err = check(&dir, "", "").unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.contains("bound"),
            "oversized file must be rejected by bounded read before full allocation: {err}"
        );
    }

    #[test]
    fn cli_parses_help_inline_brief_file_and_exits_two_on_bad_args() {
        let w = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(parse_cli_args(&w(&[])), CliAction::Default);
        assert_eq!(parse_cli_args(&w(&["--help"])), CliAction::Help);
        assert_eq!(parse_cli_args(&w(&["-h"])), CliAction::Help);
        assert_eq!(parse_cli_args(&w(&["--brief-file", "-h"])), CliAction::BriefFile("-h"));
        assert_eq!(parse_cli_args(&w(&["--brief-file", "--help"])), CliAction::BriefFile("--help"));
        assert_eq!(parse_cli_args(&w(&["--brief-file", "/tmp/b.txt"])), CliAction::BriefFile("/tmp/b.txt"));
        assert_eq!(parse_cli_args(&w(&["--brief-file=/tmp/b.txt"])), CliAction::BriefFile("/tmp/b.txt"));
        assert_eq!(parse_cli_args(&w(&["--brief-file="])), CliAction::Refuse(USAGE));
        assert_eq!(parse_cli_args(&w(&["--brief-file", ""])), CliAction::Refuse(USAGE));
        assert_eq!(parse_cli_args(&w(&["--brief-file"])), CliAction::Refuse(USAGE));
        assert_eq!(parse_cli_args(&w(&["--bogus"])), CliAction::Refuse(USAGE));
        assert_eq!(cli(&w(&["--help"])), 0);
        assert_eq!(cli(&w(&["-h"])), 0);
        assert_eq!(cli(&w(&["--bogus"])), 2);
        assert_eq!(cli(&w(&["--brief-file="])), 2);
    }
}
