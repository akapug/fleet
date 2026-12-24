//! `fleetd land-door`: the few verbs that hooks and the kept client run locally, without the front.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use fleetd_infra::fs::{open_no_follow, read_regular};
use serde_json::{json, Value};

use super::merge::{merge_keyed_jsonl, MergeOutcome, MergePolicy, MergeRule, Sides};

/// Execute a `land-door` subcommand using standard I/O.
pub fn run(args: &[String]) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut in_lock = stdin.lock();
    let mut out_lock = stdout.lock();
    let mut err_lock = stderr.lock();
    run_with_io(args, &mut in_lock, &mut out_lock, &mut err_lock)
}

const LAND_DOOR_USAGE: &str = "\
usage: fleetd land-door <merge-file|push-hook|report-fab-home> [args...]";

/// Execute a `land-door` subcommand with explicit I/O streams.
pub fn run_with_io(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let Some((sub, rest)) = args.split_first() else {
        let _ = writeln!(stderr, "{LAND_DOOR_USAGE}");
        return 2;
    };
    let result = match sub.as_str() {
        "--help" | "-h" => writeln!(stdout, "{LAND_DOOR_USAGE}")
            .map(|()| 0)
            .map_err(|e| CliErr::runtime(format!("stdout write failed: {e}"))),
        "merge-file" => cmd_merge_file(rest, stdout, stderr),
        "report-fab-home" => cmd_report_fab_home(rest, stdout),
        "push-hook" => crate::pushhook::cli_dispatch(rest, stdin, stdout).map_err(CliErr::runtime),
        other => Err(CliErr::usage(format!("unknown subcommand {other:?}"))),
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(stderr, "land-door: {}", err.msg);
            err.code
        }
    }
}

struct CliErr {
    code: i32,
    msg: String,
}

impl CliErr {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: 2,
            msg: msg.into(),
        }
    }

    fn runtime(msg: impl Into<String>) -> Self {
        Self {
            code: 1,
            msg: msg.into(),
        }
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, CliErr> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| CliErr::usage(format!("missing value for {flag}")))
}

fn write_json(out: &mut dyn Write, val: &Value) -> Result<(), CliErr> {
    let encoded = serde_json::to_string(val)
        .map_err(|e| CliErr::runtime(format!("json encode failed: {e}")))?;
    writeln!(out, "{encoded}").map_err(|e| CliErr::runtime(format!("stdout write failed: {e}")))
}

fn cmd_report_fab_home(args: &[String], out: &mut dyn Write) -> Result<i32, CliErr> {
    if !args.is_empty() {
        return Err(CliErr::usage("report-fab-home takes no arguments"));
    }
    let home = fleetd_infra::fabhome::fab_home()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| CliErr::runtime("cannot resolve an absolute Fab home"))?;
    let text = home.to_str().ok_or_else(|| CliErr::runtime("Fab home is not UTF-8"))?;
    write_json(out, &json!(text))?;
    Ok(0)
}

fn read_required_utf8(path: &Path) -> Result<String, CliErr> {
    let bytes = read_regular(path)
        .map_err(|e| CliErr::runtime(format!("failed reading {}: {e}", path.display())))?;
    String::from_utf8(bytes)
        .map_err(|e| CliErr::runtime(format!("{} is not valid UTF-8: {e}", path.display())))
}

fn write_output_file(path: &Path, content: &str) -> Result<(), CliErr> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                CliErr::runtime(format!("failed creating {}: {e}", parent.display()))
            })?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    let mut file = open_no_follow(path, &mut opts, true)
        .map_err(|e| CliErr::runtime(format!("failed opening {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| CliErr::runtime(format!("failed stating {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(CliErr::runtime(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    file.write_all(content.as_bytes())
        .map_err(|e| CliErr::runtime(format!("failed writing {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| CliErr::runtime(format!("failed syncing {}: {e}", path.display())))
}

/// The key field .gitattributes names for a path (`jsonl-key=FIELD`), read in the tree Git runs the merge driver in.
fn attribute_key(tree: &Path, path: &str) -> Result<Option<String>, CliErr> {
    let out = Command::new("git").arg("-C").arg(tree).args(["check-attr", "-z", "jsonl-key", "--", path]).output()
        .map_err(|e| CliErr::runtime(format!("git check-attr did not start: {e}")))?;
    if !out.status.success() {
        return Err(CliErr::runtime(format!("git check-attr {path}: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let value = text.split('\0').nth(2).unwrap_or_default();
    Ok((!matches!(value, "" | "unspecified" | "unset" | "set")).then(|| value.to_owned()))
}

/// Merge one file by its rule. As Git's merge driver it is told only the path, so a path with no rule of its own takes
/// the key its .gitattributes row names.
fn cmd_merge_file(
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32, CliErr> {
    let mut path: Option<String> = None;
    let mut base_path: Option<PathBuf> = None;
    let mut ours_path: Option<PathBuf> = None;
    let mut theirs_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut policy_path: Option<PathBuf> = None;
    let mut key_field: Option<String> = None;
    let mut admissions = [None, None, None];

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--path" => path = Some(next_val(args, &mut i, "--path")?.to_owned()),
            "--base" => base_path = Some(PathBuf::from(next_val(args, &mut i, "--base")?)),
            "--ours" => ours_path = Some(PathBuf::from(next_val(args, &mut i, "--ours")?)),
            "--theirs" => theirs_path = Some(PathBuf::from(next_val(args, &mut i, "--theirs")?)),
            "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
            "--policy" => policy_path = Some(PathBuf::from(next_val(args, &mut i, "--policy")?)),
            "--key-field" => key_field = Some(next_val(args, &mut i, "--key-field")?.to_owned()),
            flag @ ("--admissions-base" | "--admissions-ours" | "--admissions-theirs") => {
                let index = match flag {
                    "--admissions-base" => 0,
                    "--admissions-ours" => 1,
                    _ => 2,
                };
                let file = PathBuf::from(next_val(args, &mut i, flag)?);
                if file.as_os_str().is_empty() || admissions[index].replace(file).is_some() {
                    return Err(CliErr::usage(format!("merge-file: {flag} needs one explicit side file")));
                }
            }
            other => return Err(CliErr::usage(format!("merge-file: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let path = path.ok_or_else(|| CliErr::usage("merge-file: --path is required"))?;
    let base_path = base_path.ok_or_else(|| CliErr::usage("merge-file: --base is required"))?;
    let ours_path = ours_path.ok_or_else(|| CliErr::usage("merge-file: --ours is required"))?;
    let theirs_path =
        theirs_path.ok_or_else(|| CliErr::usage("merge-file: --theirs is required"))?;

    let base = if base_path.as_os_str().is_empty() {
        String::new()
    } else {
        read_required_utf8(&base_path)?
    };
    let ours = read_required_utf8(&ours_path)?;
    let theirs = read_required_utf8(&theirs_path)?;

    let policy = match policy_path {
        Some(p) => {
            let raw = read_required_utf8(&p)?;
            MergePolicy::from_json(&raw).map_err(CliErr::runtime)?
        }
        None => MergePolicy::default_policy(),
    };

    let rule = policy.rule_for(&path);
    if rule.is_none() && key_field.is_none() {
        key_field = attribute_key(Path::new("."), &path)?;
    }
    let outcome = match (rule, admissions) {
        (Some(MergeRule::DutyBudgets { admissions_path }), [Some(b), Some(o), Some(t)]) => {
            let (b, o, t) = (read_required_utf8(&b)?, read_required_utf8(&o)?, read_required_utf8(&t)?);
            policy.merge_in_tree(&path, |p| {
                if p == path {
                    Some(Sides { base: &base, ours: &ours, theirs: &theirs })
                } else if p == admissions_path {
                    Some(Sides { base: &b, ours: &o, theirs: &t })
                } else {
                    None
                }
            })
        }
        (None, [None, None, None]) if key_field.is_some() => {
            merge_keyed_jsonl(key_field.as_deref().unwrap_or_default(), &base, &ours, &theirs)
        }
        (_, [None, None, None]) => policy.merge(&path, &base, &ours, &theirs),
        _ => return Err(CliErr::usage("merge-file: --admissions-base, --admissions-ours, and --admissions-theirs must be supplied together for a duty budget rule")),
    };

    match outcome {
        MergeOutcome::Merged(content) => {
            if let Some(out_file) = out_path.as_deref() {
                write_output_file(out_file, &content)?;
                write_json(
                    stdout,
                    &json!({
                        "status": "merged",
                        "path": path,
                        "bytes": content.len(),
                    }),
                )?;
            } else {
                write_json(
                    stdout,
                    &json!({
                        "status": "merged",
                        "path": path,
                        "bytes": content.len(),
                        "content": content,
                    }),
                )?;
            }
            Ok(0)
        }
        MergeOutcome::Pinned(sha) => {
            write_json(
                stdout,
                &json!({
                    "status": "pinned",
                    "path": path,
                    "prior_commit": sha,
                }),
            )?;
            Ok(0)
        }
        MergeOutcome::Refused(reason) => {
            let _ = writeln!(stderr, "land-door merge-file refused ({path}): {reason}");
            write_json(
                stdout,
                &json!({
                    "status": "refused",
                    "path": path,
                    "reason": reason,
                }),
            )?;
            Ok(1)
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn a_path_with_no_rule_merges_by_the_key_its_attribute_names() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-cli-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        assert!(Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]).status().expect("git init").success());
        std::fs::write(dir.join(".gitattributes"), "a/*-allowed-*.jsonl merge=jsonl-keyed jsonl-key=key\n").expect("attributes");
        let named = attribute_key(&dir, "a/x-allowed-y.jsonl").map_err(|e| e.msg);
        let none = attribute_key(&dir, "b.jsonl").map_err(|e| e.msg);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(named, Ok(Some("key".to_owned())));
        assert_eq!(none, Ok(None));
    }

    #[test]
    fn write_output_file_refuses_fifo_without_writing_or_hanging() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-cli-fifo-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let fifo = dir.join("out.fifo");
        let status = Command::new("mkfifo").arg(&fifo).status().expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");

        let mut reader = open_no_follow(&fifo, OpenOptions::new().read(true), true)
            .expect("open fifo reader nonblocking");
        let res = write_output_file(&fifo, "sentinel-payload");
        let mut buf = [0u8; 64];
        let read_bytes = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            Err(e) => panic!("unexpected fifo read error: {e}"),
        };
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "write_output_file must refuse non-regular FIFO");
        assert_eq!(
            read_bytes, 0,
            "write_output_file wrote {read_bytes} bytes into a FIFO before rejecting it"
        );
    }
}
