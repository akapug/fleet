
use crate::error::{ChatError, Result};
use crate::positionkeep::DURABLE_DIR;
use crate::shared_rooms::SHARED_DIR;
use crate::store::ChatStore;
use fleetd_infra::fs::{sync_dir, LockGuard};
use std::fs;
use std::io::{BufRead, ErrorKind};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Nothing where the rooms are on disk already, and nothing for rooms that are not this estate's own: a scratch bus beside a
/// live state root links nothing into what that estate keeps.
pub(crate) fn keep_on_disk(store: &ChatStore) -> Result<()> {
    let own = store.global_dir.join(crate::store::chat_dir_setting(store.settings_root()));
    if !crate::rotate_flush::is_live_bus(&store.chat_dir) || fs::canonicalize(own).ok() != fs::canonicalize(&store.chat_dir).ok() {
        return Ok(());
    }
    let kept = store.global_dir.join(DURABLE_DIR);
    fs::create_dir_all(kept.join(SHARED_DIR))?;
    let (ram, disk) = (store.chat_dir.join(SHARED_DIR), fs::canonicalize(kept.join(SHARED_DIR))?);
    // One mover: an old and a new front stand side by side at a handover.
    let _one = LockGuard::exclusive_until(&kept.join(".shared.lock"), Instant::now() + Duration::from_secs(30), crate::settings::LOCK_POLL)?;
    // What a mover that was stopped left: a copy that is whole takes its place, half of one goes.
    for (project, copy) in named(&kept, WHOLE)? { put(&copy, &disk.join(project), &disk)?; }
    for (_, half) in named(&kept, HALF)? { fs::remove_dir_all(half)?; }
    for (_, taken) in named(&store.chat_dir, TAKEN)? { drain(store, &taken, &disk, &kept)?; }
    for turn in 0..3 {
        match fs::symlink_metadata(&ram) {
            Ok(found) if found.is_symlink() => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => match symlink(&disk, &ram) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                made => return Ok(made?),
            },
            Err(e) => return Err(e.into()),
        }
        // Whoever writes a project waits at its lock until the link stands.
        let mut held = Vec::new();
        for project in projects(&ram)? {
            held.push(store.named_lock(&format!("shared-project-{project}.lock"))?);
            take(&ram, &disk, &kept, &project)?;
        }
        let taken = store.chat_dir.join(format!("{TAKEN}{}-{turn}", std::process::id()));
        fs::rename(&ram, &taken)?;
        let made = symlink(&disk, &ram);
        drain(store, &taken, &disk, &kept)?;
        match made {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            made => return Ok(made?),
        }
    }
    Err(ChatError::Conflict(format!("{} is made anew as fast as it is moved", ram.display())))
}

/// A copy under way, one that is whole and waits to take its place, and the folder taken out of RAM: each with a name behind it.
const HALF: &str = ".moving-";
const WHOLE: &str = ".whole-";
const TAKEN: &str = "shared-taken-";

fn named(root: &Path, head: &str) -> Result<Vec<(String, PathBuf)>> {
    Ok(projects(root)?.into_iter().filter_map(|name| Some((name.strip_prefix(head)?.to_owned(), root.join(&name)))).collect())
}

/// A whole copy in the place of an older one, which goes whole: words deleted later must stand in no second copy. Stopped at any
/// step, the next start does it again.
fn put(whole: &Path, to: &Path, disk: &Path) -> Result<()> {
    match fs::remove_dir_all(to) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => fs::rename(whole, to)?,
    }
    Ok(sync_dir(disk)?)
}

/// The projects made between the listing and the rename: each one's writer may still be appending, so it waits at its lock.
fn drain(store: &ChatStore, taken: &Path, disk: &Path, kept: &Path) -> Result<()> {
    for project in projects(taken)? {
        if disk.join(&project).exists() { continue; }
        let _held = store.named_lock(&format!("shared-project-{project}.lock"))?;
        take(taken, disk, kept, &project)?;
    }
    Ok(fs::remove_dir_all(taken)?)
}

fn projects(root: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() { names.push(entry.file_name().to_string_lossy().into_owned()); }
    }
    Ok(names)
}

/// One project from RAM to disk; it appears there whole or not at all. Where disk holds one already: the same history (its
/// first row is the same) means a move that was cut short, and RAM is the newer of the two. Another history was begun in RAM
/// after a restart, before this ran: what was kept counts, and the new one is set aside under `shared-aside`.
fn take(from: &Path, disk: &Path, kept: &Path, project: &str) -> Result<()> {
    let (from, mut to) = (from.join(project), disk.join(project));
    let mut again = false;
    if to.exists() {
        let began = first_row(&to)?;
        if began.is_some() && began == first_row(&from)? {
            again = true;
        } else {
            let at = fleetd_infra::time::now_epoch() as u64;
            to = kept.join("shared-aside").join(format!("{project}.{at}"));
            eprintln!("shared room {project}: a new history was begun in memory before the kept one was back; it is set aside in {}", to.display());
        }
    }
    let part = kept.join(format!("{HALF}{project}"));
    let _ = fs::remove_dir_all(&part);
    fs::create_dir_all(&part)?;
    for entry in fs::read_dir(&from)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() { continue; }
        let copy = part.join(entry.file_name());
        fs::copy(entry.path(), &copy)?;
        // fail-open-allow: opened to sync it; the error returns through ?
        fs::File::open(&copy)?.sync_all()?;
    }
    sync_dir(&part)?;
    if again {
        let whole = kept.join(format!("{WHOLE}{project}"));
        fs::rename(&part, &whole)?;
        sync_dir(kept)?;
        return put(&whole, &to, disk);
    }
    let above = to.parent().unwrap_or(kept);
    fs::create_dir_all(above)?;
    fs::rename(&part, &to)?;
    Ok(sync_dir(above)?)
}

/// The row a project began with.
fn first_row(project: &Path) -> Result<Option<Vec<u8>>> {
    // fail-open-allow: an absent file is no history; every other error returns
    let file = match fs::File::open(project.join("ops.jsonl")) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut row = Vec::new();
    std::io::BufReader::new(file).read_until(b'\n', &mut row)?;
    Ok((!row.is_empty()).then_some(row))
}
