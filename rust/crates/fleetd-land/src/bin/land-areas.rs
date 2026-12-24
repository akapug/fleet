//! `land-areas SETTINGS.json [AREA]`: the area that is owed a reading as a whole, or the named one, with its facts: how much
//! landed in it since it was last read, by how many hands, and what stands in it twice. It changes nothing.

use fleetd_infra::glob::glob_matches;
use fleetd_infra::twice::{twice, Source, Span};
use fleetd_land::areas::areas;
use fleetd_land::danger::Pattern;
use fleetd_land::kinds::{Fault, Project};
use fleetd_land::log;
use fleetd_land::seams::Time;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Deserialize)]
struct Settings {
    project: Project,
    /// A checkout of the head to read.
    dir: PathBuf,
    log: PathBuf,
    /// Paths that are nobody's to join: copies from elsewhere, generated files.
    #[serde(default)]
    skip: Vec<Pattern>,
    /// The shortest run of words and signs that counts as the same thing twice.
    words: usize,
    /// How many of them it prints.
    show: usize,
}

fn told(argv: &[String], dir: &Path) -> Result<String, Fault> {
    let Some((program, args)) = argv.split_first() else {
        return Err(Fault("the project names no command that lists its parts. Next: set parts in its settings".into()));
    };
    let out = Command::new(program).args(args).current_dir(dir).output().map_err(|e| Fault(format!("{program}: {e}")))?;
    if !out.status.success() {
        return Err(Fault(format!("{program} ended with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn go(settings: &Path, named: Option<&String>) -> Result<(), Fault> {
    let said = |e: String| Fault(format!("{}: {e}", settings.display()));
    let text = std::fs::read(settings).map_err(|e| said(e.to_string()))?; // fail-open-allow: the error goes out with its path
    let s: Settings = serde_json::from_slice(&text).map_err(|e| said(e.to_string()))?;
    let folders: Vec<String> = told(&s.project.parts.iter().map(|w| w.replace("{commit}", "HEAD")).collect::<Vec<_>>(), &s.dir)?.lines().filter_map(|l| l.split_whitespace().next()).map(str::to_owned).collect();
    let now = fleetd_land::behind_shop::Wall.now_ms();
    let all = areas(&folders, &log::read(&s.log)?, now);
    let area = match named {
        Some(n) => all.iter().find(|a| a.folder == *n).ok_or_else(|| Fault(format!("{n} is no area of {}. Next: name one of: {}", s.project.name, folders.join(" "))))?,
        None => all.first().filter(|a| !a.landed_ms.is_empty()).ok_or_else(|| Fault("nothing landed in any area since it was read".into()))?,
    };
    let days = |ms: u64| ms / 86_400_000;
    println!("area {}", area.folder);
    match &area.read {
        Some((commit, at)) => println!("last read whole at {commit}, {} days ago", days(now.saturating_sub(*at))),
        None => println!("never read whole"),
    }
    println!("since then: {} changes in {} files by {} authors", area.landed_ms.len(), area.paths.len(), area.authors.len());

    let skip: Vec<String> = s.skip.into_iter().map(String::from).collect();
    let files = told(&["git", "ls-files"].map(str::to_owned), &s.dir)?;
    let (mine, rest): (Vec<&str>, Vec<&str>) = files
        .lines()
        .filter(|p| !skip.iter().any(|s| glob_matches(p, s)))
        .partition(|p| p.strip_prefix(area.folder.as_str()).is_some_and(|r| r.starts_with('/')));
    let unread = std::cell::Cell::new(0);
    let text = |path: &str| -> Option<Source> {
        let text = std::fs::read_to_string(s.dir.join(path)).ok(); // fail-open-allow: counted, and the count is printed
        unread.set(unread.get() + usize::from(text.is_none()));
        Some((path.to_owned(), text?))
    };
    let mine: Vec<Source> = mine.into_iter().filter_map(text).collect();
    let found = twice(&mine, rest.into_iter().filter_map(text), s.words);
    println!("twice, {} words or more: {} ({} files did not read as text)", s.words, found.len(), unread.get());
    let at = |s: &Span| format!("{}:{}-{}", s.path, s.from, s.to);
    for t in found.iter().take(s.show) {
        println!("  {} lines  {}  {}", t.here.to - t.here.from + 1, at(&t.here), at(&t.there));
    }
    println!("Ask of it, whole: what is here twice; what has no caller or was left switched off; what did the last merge or cut lose.");
    Ok(())
}

fn main() {
    let args = fleetd_infra::argv::process_args();
    let Some(settings) = args.first() else {
        eprintln!("usage: land-areas SETTINGS.json [AREA]");
        std::process::exit(2);
    };
    if let Err(Fault(why)) = go(Path::new(settings), args.get(1)) {
        eprintln!("land-areas: {why}");
        std::process::exit(1);
    }
}
