//! computer.use, the part that works a screen or a browser for an agent, is somebody's program that fleet asks: the one
//! reading of its setting, its answer to "can" and the word the Switches page says. Interface version 1: one JSON object
//! a line, `{"v":1,"do":"can"}`; exit 69, 126 or 127 means "not here". fleet only asks here; it starts no session.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

/// `auto` (shipped), `none` (off), a NAME for the program `computer-use-NAME` on the PATH (`ours` also comes with the
/// release), or a word with a slash, the program's path.
pub const KEY: &str = "computer.use";
/// Reason surfaced when `computer.use` is `auto` and no `computer-use-*` program is installed.
pub const NONE_INSTALLED: &str = "no computer-use program installed (computer-use-ours, computer-use-skydrive, or computer-use-omarchy)";
/// What `computer.use = "auto"` looks for, in this order.
const AUTO_CANDIDATES: [&str; 3] = ["computer-use-ours", "computer-use-skydrive", "computer-use-omarchy"];
/// The interface version fleet speaks.
const VERSION: u64 = 1;
/// The most one line may hold.
const LINE_MAX: usize = 4 * 1024 * 1024;
/// The interface gives "can" one second; past it the program is broken.
pub const CAN_LIMIT: Duration = Duration::from_secs(1);
/// An unchanged program is asked again after this long.
const ASK_AGAIN_S: i64 = 300;

/// The program the word names; None when the part is off.
fn named(word: &str) -> Option<String> {
    match word.trim() {
        "" | "none" => None,
        path if path.contains('/') => Some(path.to_owned()),
        name => Some(format!("computer-use-{name}")),
    }
}

/// The one program that comes with a release (scripts/stage-fleetd). A public copy holds the folder back.
const OURS: &str = "computer-use-ours";

/// One located computer-use program and whether it came from the running release folder rather than PATH / named path.
struct Found {
    path: PathBuf,
    shipped: bool,
}

/// Where that program is now: one on `path_env` (PATH) is a person's own and wins (`shipped: false`); else ours in the
/// `release` that runs (`shipped: true`). A relative path would resolve against wherever fleetd stands, so it is not taken.
fn here_on(program: &str, release: Option<&Path>, path_env: Option<&OsStr>) -> Option<Found> {
    if !program.contains('/') {
        if let Some(path) = crate::cv::which_on(path_env, program) {
            return Some(Found { path, shipped: false });
        }
        let shipped = release.filter(|_| program == OURS)?.join("plugins/computer-use").join(OURS);
        return shipped.is_file().then_some(Found { path: shipped, shipped: true });
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = crate::fs::configwrite::expand_path(program, home.as_deref());
    (path.is_absolute() && path.is_file()).then_some(Found { path, shipped: false })
}

/// The programs `auto` considers, in order. Only the three fleet knows: another `computer-use-*` on the PATH may be anybody's
/// program that never heard of this interface, so it is started only when the setting names it.
fn discover_auto_on(release: Option<&Path>, path_env: Option<&OsStr>) -> Vec<Found> {
    AUTO_CANDIDATES.iter().filter_map(|program| here_on(program, release, path_env)).collect()
}

/// What tells one program from the one that stood there before.
fn print(path: Option<&Path>) -> String {
    let Some(path) = path else { return String::new() };
    let meta = std::fs::metadata(path).ok();
    let when = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    format!("{}|{}|{}", path.display(), meta.map_or(0, |m| m.len()), when.map_or(0, |d| d.as_nanos()))
}

/// A program's own word as a page may show it: one short line, and never a path or an address.
fn plain(word: Option<&Value>, most: usize) -> String {
    let text = word.and_then(Value::as_str).unwrap_or_default().trim();
    if text.contains('/') {
        return String::new();
    }
    text.chars().filter(|c| !c.is_control()).take(most).collect()
}

/// Ask the program "can", in its own process group, ended with its children.
fn ask(path: &Path, limit: Duration) -> Value {
    let absent = |why: &str| json!({"state": "absent", "why": why});
    let broken = |why: &str| json!({"state": "broken", "why": why});
    let question = format!("{{\"v\":{VERSION},\"do\":\"can\"}}\n");
    let answered = match crate::child::capped_and_ended(&mut Command::new(path), Some(question.as_bytes()), limit, LINE_MAX) {
        Ok(answered) => answered,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => return absent("it cannot be run"),
        Err(_) => return broken("it did not start"),
    };
    let Some(status) = answered.status else { return broken(&format!("it did not answer in {} s", limit.as_secs())) };
    let said: Value = answered.out_text().lines().next().and_then(|line| serde_json::from_str(line).ok()).unwrap_or(Value::Null);
    if matches!(status.code(), Some(69 | 126 | 127)) {
        let why = plain(said.get("why"), 120);
        return absent(if why.is_empty() { "it says it is not here" } else { &why });
    }
    if !said.is_object() {
        return broken("it gave no answer");
    }
    let spoken = said.get("versions").and_then(Value::as_array);
    if said["v"] != json!(VERSION) || said["why"] == json!("version") || spoken.is_some_and(|all| !all.contains(&json!(VERSION))) {
        return broken(&format!("it does not speak version {VERSION} of the interface"));
    }
    if said["here"] != json!(true) {
        let why = plain(said.get("why"), 120);
        return absent(if why.is_empty() { "it says it is not here" } else { &why });
    }
    let name = plain(said.get("name"), 40);
    if !status.success() || name.is_empty() {
        return broken("it gave no whole answer");
    }
    json!({"state": "on", "name": name, "version": plain(said.get("version"), 40), "asks": said["asks"] == json!(true)})
}

fn record_path(global: &Path) -> PathBuf {
    global.join(".state").join("computer-use.json")
}

/// The last answer the pass kept, if one was.
pub fn record(global: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(record_path(global)).ok()?).ok()
}

/// One look of the regular pass: asks when the word or the program changed, or the answer is old, and keeps the answer.
/// The release's own `computer-use-ours` is never started to be asked: it keeps `{"state":"shipped"}`.
/// Returns a sentence to say once, when a chosen part has newly stopped being usable; `ours` and `auto` (when absent)
/// are said only when broken. `release` is the folder of the release that runs, where one does.
pub fn look(global: &Path, word: &str, release: Option<&Path>, now_s: i64, limit: Duration) -> Option<String> {
    look_on(global, word, release, std::env::var_os("PATH").as_deref(), now_s, limit)
}

// writes: fleet's own
fn look_on(global: &Path, word: &str, release: Option<&Path>, path_env: Option<&OsStr>, now_s: i64, limit: Duration) -> Option<String> {
    let trimmed = word.trim();
    if matches!(trimmed, "" | "none") {
        return None;
    }
    let before = record(global).filter(|r| r["word"] == json!(word));
    let (found_print, mut found) = if trimmed == "auto" {
        let candidates = discover_auto_on(release, path_env);
        let fp = candidates.iter().map(|c| print(Some(&c.path))).collect::<Vec<_>>().join(";");
        if before.as_ref().is_some_and(|r| r["print"] == json!(fp) && now_s - r["at"].as_i64().unwrap_or(0) < ASK_AGAIN_S) {
            return None;
        }
        let result = if candidates.is_empty() {
            json!({"state": "absent", "why": NONE_INSTALLED})
        } else {
            let mut chosen: Option<Value> = None;
            let mut first_broken: Option<Value> = None;
            let mut first_absent: Option<Value> = None;
            for cand in &candidates {
                if cand.shipped {
                    chosen = Some(json!({"state": "shipped"}));
                    break;
                }
                let ans = ask(&cand.path, limit);
                match ans["state"].as_str() {
                    Some("on") => {
                        chosen = Some(ans);
                        break;
                    }
                    Some("broken") if first_broken.is_none() => first_broken = Some(ans),
                    Some("absent") if first_absent.is_none() => first_absent = Some(ans),
                    _ => {}
                }
            }
            chosen
                .or(first_broken)
                .or(first_absent)
                .unwrap_or_else(|| json!({"state": "absent", "why": NONE_INSTALLED}))
        };
        (fp, result)
    } else {
        let program = named(word)?;
        let cand = here_on(&program, release, path_env);
        let fp = print(cand.as_ref().map(|c| c.path.as_path()));
        if before.as_ref().is_some_and(|r| r["print"] == json!(fp) && now_s - r["at"].as_i64().unwrap_or(0) < ASK_AGAIN_S) {
            return None;
        }
        let result = match cand {
            None => json!({"state": "absent", "why": "no such program is here"}),
            Some(c) if c.shipped => json!({"state": "shipped"}),
            Some(c) => ask(&c.path, limit),
        };
        (fp, result)
    };
    found["word"] = json!(word);
    found["print"] = json!(found_print);
    found["at"] = json!(now_s);
    let dir = record_path(global);
    if let Err(e) = dir.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
        crate::fs::replace_atomic(&dir, found.to_string().as_bytes(), crate::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| std::io::Error::other(e.to_string()))
    }) {
        return Some(format!("{KEY}: the answer could not be kept: {e}"));
    }
    let new = before.is_none_or(|r| r["state"] != found["state"] || r["why"] != found["why"]);
    let state = match found["state"].as_str() {
        Some("absent") if !matches!(trimmed, "ours" | "auto") => "chosen, but not here",
        Some("broken") => "broken",
        _ => return None,
    };
    new.then(|| format!("{KEY} is {state}: {}. It starts by itself once the program answers; `{KEY} none` turns it off.", found["why"].as_str().unwrap_or_default()))
}

/// What the Switches page says for the word and the kept answer: the state, and for a part that cannot be used, why and,
/// unless the word is `ours` or `auto`, how to get it. None for the state means not asked yet. Starts nothing, and never names a path.
pub fn said(word: &str, record: Option<&Value>) -> (Option<String>, Option<String>) {
    let trimmed = word.trim();
    if matches!(trimmed, "" | "none") {
        return (Some("off".into()), None);
    }
    let Some(found) = record.filter(|r| r["word"] == json!(word)) else { return (None, None) };
    let text = |key: &str| found[key].as_str().unwrap_or_default();
    match text("state") {
        "on" => {
            let own = format!("{} {}", text("name"), text("version"));
            let own = own.trim();
            (Some(if found["asks"] == json!(true) { format!("on: {own}") } else { format!("acts without asking: {own}") }), None)
        }
        "shipped" => (Some("comes with this release".into()), Some("it starts when an agent first uses it".into())),
        "absent" if trimmed == "auto" => {
            let why = text("why");
            (Some("not installed".into()), Some(if why.is_empty() { NONE_INSTALLED.to_owned() } else { why.to_owned() }))
        }
        "absent" if trimmed == "ours" => (Some("chosen, but not here".into()), Some(text("why").to_owned())),
        "absent" => {
            let program = named(word).unwrap_or_default();
            let get = match trimmed {
                "skydrive" | "omarchy" => format!("install {program} where fleetd finds programs (its PATH)"),
                _ if program.contains('/') => format!("put a program that runs at the path {KEY} names"),
                _ => format!("install computer-use-NAME, for the NAME {KEY} holds, where fleetd finds programs (its PATH)"),
            };
            (Some("chosen, but not here".into()), Some(format!("{}. To get it: {get}", text("why"))))
        }
        "broken" => (Some("broken".into()), Some(format!("{}. Repair the program, or set {KEY} to none", text("why")))),
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // danger: false-green: a program that acts without asking, hangs, is too old or is gone is shown as plain on
    #[test]
    fn only_a_program_that_answers_and_asks_is_shown_as_on() {
        let dir = std::env::temp_dir().join(format!("computer-use-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("tool");
        let word = tool.to_string_lossy().into_owned();
        let mut now = 0;
        let mut shown = |body: &str| {
            // A new file each time: the print of the program tells the pass to ask again.
            let _ = std::fs::remove_file(&tool);
            std::fs::write(&tool, format!("#!/bin/sh\nread -r line\n{body}\n")).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            now += 1000;
            look(&dir, &word, None, now, Duration::from_secs(2));
            said(&word, record(&dir).as_ref()).0.unwrap()
        };
        let can = r#"{"v":1,"name":"mine","version":"2","here":true,"asks":true}"#;
        assert_eq!(shown(&format!("echo '{can}'")), "on: mine 2");
        assert_eq!(shown(&format!("echo '{}'", can.replace(r#","asks":true"#, ""))), "acts without asking: mine 2");
        assert_eq!(shown(&format!("echo '{can}'; exit 69")), "chosen, but not here");
        assert_eq!(shown(&format!("echo '{can}'; exit 1")), "broken");
        assert_eq!(shown(&format!("echo '{}'", can.replace(r#""v":1"#, r#""v":2"#))), "broken");
        assert_eq!(shown("sleep 30"), "broken");
        std::fs::remove_file(&tool).unwrap();
        assert!(look(&dir, &word, None, now + 1, CAN_LIMIT).is_some_and(|s| s.contains("not here")));
        assert_eq!(said("none", record(&dir).as_ref()).0.unwrap(), "off");
        // `ours` in the release folder is never started to be asked: it records `shipped` and stays quiet.
        let part = dir.join("plugins/computer-use");
        std::fs::create_dir_all(&part).unwrap();
        let ours = part.join("computer-use-ours");
        let mark = dir.join("ours-ran");
        let answer = can.replace("mine", "ours");
        std::fs::write(&ours, format!("#!/bin/sh\ntouch '{}'\nread -r line\necho '{answer}'\n", mark.display())).unwrap();
        std::fs::set_permissions(&ours, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(look_on(&dir, "ours", Some(&dir), Some(OsStr::new("")), now + 1000, Duration::from_secs(2)), None);
        assert!(!mark.exists(), "release computer-use-ours must not be started by look(ours)");
        assert_eq!(record(&dir).as_ref().and_then(|r| r["state"].as_str()), Some("shipped"));
        assert_eq!(
            said("ours", record(&dir).as_ref()),
            (Some("comes with this release".into()), Some("it starts when an agent first uses it".into()))
        );
        // The same program on PATH IS asked, wins over the release's own, and surfaces absent/on/broken as before.
        let own_bin = dir.join("own-bin");
        std::fs::create_dir_all(&own_bin).unwrap();
        let path_ours = own_bin.join("computer-use-ours");
        let path_mark = dir.join("ours-path-ran");
        let absent_answer = can.replace("mine", "ours").replace("true,\"asks", "false,\"why\":\"no browser\",\"asks");
        std::fs::write(&path_ours, format!("#!/bin/sh\ntouch '{}'\nread -r line\necho '{absent_answer}'; exit 69\n", path_mark.display())).unwrap();
        std::fs::set_permissions(&path_ours, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(look_on(&dir, "ours", Some(&dir), Some(own_bin.as_os_str()), now + 1500, Duration::from_secs(2)), None);
        assert!(path_mark.exists(), "PATH computer-use-ours must be asked by look(ours)");
        assert!(!mark.exists(), "release computer-use-ours must remain untouched when PATH wins");
        assert_eq!(said("ours", record(&dir).as_ref()), (Some("chosen, but not here".into()), Some("no browser".into())));
        std::fs::write(&path_ours, format!("#!/bin/sh\nread -r line\necho '{answer}'\n")).unwrap();
        look_on(&dir, "ours", Some(&dir), Some(own_bin.as_os_str()), now + 2000, Duration::from_secs(2));
        assert_eq!(said("ours", record(&dir).as_ref()).0.unwrap(), "on: ours 2");
        std::fs::write(&path_ours, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(look_on(&dir, "ours", Some(&dir), Some(own_bin.as_os_str()), now + 3000, Duration::from_secs(2)).is_some_and(|s| s.contains("broken")));
        std::fs::remove_file(&path_ours).unwrap();
        std::fs::remove_file(&ours).unwrap();
        assert_eq!(look_on(&dir, "ours", Some(&dir), Some(own_bin.as_os_str()), now + 4000, CAN_LIMIT), None);
        assert_eq!(said("ours", record(&dir).as_ref()).1.unwrap(), "no such program is here");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_detects_installed_program_and_names_missing_when_absent() {
        let dir = std::env::temp_dir().join(format!("computer-use-auto-16565-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let can = r#"{"v":1,"name":"ours","version":"2","here":true,"asks":true}"#;

        // With computer-use-ours in the release folder, "auto" records shipped without starting it.
        let part = dir.join("plugins/computer-use");
        std::fs::create_dir_all(&part).unwrap();
        let ours = part.join("computer-use-ours");
        let mark = dir.join("auto-ours-ran");
        std::fs::write(&ours, format!("#!/bin/sh\ntouch '{}'\nread -r line\necho '{can}'\n", mark.display())).unwrap();
        std::fs::set_permissions(&ours, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(look_on(&dir, "auto", Some(&dir), Some(OsStr::new("")), 1000, Duration::from_secs(2)), None);
        assert!(!mark.exists(), "release computer-use-ours must not be started by look(auto)");
        assert_eq!(record(&dir).as_ref().and_then(|r| r["state"].as_str()), Some("shipped"));
        assert_eq!(
            said("auto", record(&dir).as_ref()),
            (Some("comes with this release".into()), Some("it starts when an agent first uses it".into()))
        );

        // When the same program is on PATH, "auto" asks the PATH one (which wins over the release's) and surfaces on / not ready.
        let own_bin = dir.join("own-bin");
        std::fs::create_dir_all(&own_bin).unwrap();
        let path_ours = own_bin.join("computer-use-ours");
        let path_mark = dir.join("auto-path-ran");
        std::fs::write(&path_ours, format!("#!/bin/sh\ntouch '{}'\nread -r line\necho '{can}'\n", path_mark.display())).unwrap();
        std::fs::set_permissions(&path_ours, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(look_on(&dir, "auto", Some(&dir), Some(own_bin.as_os_str()), 1500, Duration::from_secs(2)), None);
        assert!(path_mark.exists(), "PATH computer-use-ours must be asked by look(auto)");
        assert!(!mark.exists(), "release computer-use-ours must stay unstarted when PATH wins");
        assert_eq!(said("auto", record(&dir).as_ref()), (Some("on: ours 2".into()), None));

        // When the PATH program answers here:false with a reason, "auto" surfaces the exact reason quietly.
        let not_ready = r#"{"v":1,"name":"ours","version":"2","here":false,"why":"no browser","asks":true}"#;
        std::fs::write(&path_ours, format!("#!/bin/sh\nread -r line\necho '{not_ready}'; exit 69\n")).unwrap();
        assert_eq!(look_on(&dir, "auto", Some(&dir), Some(own_bin.as_os_str()), 2000, Duration::from_secs(2)), None);
        assert_eq!(said("auto", record(&dir).as_ref()), (Some("not installed".into()), Some("no browser".into())));
        std::fs::remove_file(&path_ours).unwrap();

        // "none" explicitly opts out even when installed.
        assert_eq!(said("none", record(&dir).as_ref()), (Some("off".into()), None));

        // With release ours present and skydrive on PATH, order ours -> skydrive keeps shipped without starting either.
        let sky = own_bin.join("computer-use-skydrive");
        let sky_mark = dir.join("auto-sky-ran");
        let sky_can = r#"{"v":1,"name":"skydrive","version":"1","here":true,"asks":true}"#;
        std::fs::write(&sky, format!("#!/bin/sh\ntouch '{}'\nread -r line\necho '{sky_can}'\n", sky_mark.display())).unwrap();
        std::fs::set_permissions(&sky, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(look_on(&dir, "auto", Some(&dir), Some(own_bin.as_os_str()), 2500, Duration::from_secs(2)), None);
        assert!(!mark.exists() && !sky_mark.exists(), "release ours wins before skydrive without starting either");
        assert_eq!(record(&dir).as_ref().and_then(|r| r["state"].as_str()), Some("shipped"));

        // With no release folder known, auto asks skydrive on PATH.
        assert_eq!(look_on(&dir, "auto", None, Some(own_bin.as_os_str()), 3000, Duration::from_secs(2)), None);
        assert!(sky_mark.exists(), "skydrive on PATH must be asked when no release ours is present");
        assert_eq!(said("auto", record(&dir).as_ref()), (Some("on: skydrive 1".into()), None));
        std::fs::remove_file(&sky).unwrap();

        // When no computer-use-* program is installed anywhere, auto records absent cleanly.
        std::fs::remove_file(&ours).unwrap();
        assert_eq!(look_on(&dir, "auto", Some(&dir), Some(own_bin.as_os_str()), 3500, CAN_LIMIT), None);
        assert_eq!(said("auto", record(&dir).as_ref()), (Some("not installed".into()), Some(NONE_INSTALLED.into())));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
