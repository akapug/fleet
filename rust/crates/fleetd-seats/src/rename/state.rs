//! The per-name books, not history, locks, proxy homes or process custody.
use super::{record, Error, StepUndo};
use crate::{freezer, lifecycle, notes, wake};
use fleetd_infra::fs::{capture_no_follow, pin_no_follow};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::{fs::{MetadataExt, OpenOptionsExt, PermissionsExt}, io::AsRawFd};
use std::path::{Component, Path, PathBuf};

type Undos = Vec<(&'static str, StepUndo)>;

// hooks::settle::pk_slug and tasks::resident::lanefill::slug are private to
// their duties. Seat names are already ASCII and only '.' needs replacing.
fn slug(name: &str) -> String {
    let lower = name.replace('.', "-").to_ascii_lowercase();
    let key = lower.trim_matches('-');
    if key.is_empty() { "default".into() } else { key.chars().take(60).collect() }
}

fn paths(global: &Path, rest: &Path, freeze: &str, seat: &str) -> [(&'static str, PathBuf); 10] {
    let state = global.join(".state");
    let mood = state.join("seat-mood");
    let key = seat.to_ascii_lowercase();
    let slug = slug(seat);
    [
        ("seat-rest", lifecycle::rest_path_in(rest, seat)),
        ("seat-archive", record::archive_path(global, seat)),
        ("seat-mood", mood.join(format!("{key}.json"))),
        ("seat-mood", mood.join(format!("{key}.asked"))),
        ("seat-mood", mood.join(format!("{key}.measured"))),
        ("ownerask", state.join(format!("ownerask/{slug}.json"))),
        ("said-done", state.join(format!("said-done/{seat}.json"))),
        ("lanefill", state.join(format!("lanefill/{slug}.json"))),
        ("interrupt-notes", notes::path(global, seat)),
        ("freeze", lifecycle::freeze_path(global, freeze, seat)),
    ]
}

// Bind each operation to a directory opened component by component. A parent
// replaced with a link must not redirect publication, retirement or undo.
fn pinned(path: &Path) -> io::Result<(File, PathBuf)> {
    let mut dir = pin_no_follow(Path::new("/"))?;
    let fd = |f: &File| PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
    for part in std::path::absolute(path)?.parent().ok_or(io::ErrorKind::InvalidInput)?.components() {
        match part {
            Component::RootDir => continue,
            Component::Normal(name) => dir = pin_no_follow(&fd(&dir).join(name))?,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
        if !dir.metadata()?.is_dir() { return Err(io::ErrorKind::NotADirectory.into()); }
    }
    let child = fd(&dir).join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    Ok((dir, child))
}

#[derive(PartialEq)]
pub(super) struct Image {
    pub(super) bytes: Vec<u8>,
    pub(super) mode: u32,
    inode: (u64, u64),
}

pub(super) enum Publication {
    Installed(Image, Result<(), String>),
    Uncertain(String),
}

impl Publication {
    pub(super) fn verify(self, path: &Path) -> Result<(), String> {
        match self {
            Self::Installed(image, synced) => synced.and_then(|()| image.verify(path)),
            Self::Uncertain(why) => Err(why),
        }
    }
}

impl Image {
    fn read(path: &Path) -> io::Result<Self> {
        let (_dir, child) = pinned(path)?;
        let meta = fs::symlink_metadata(&child)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::other("not a single regular state file"));
        }
        let (bytes, m) = capture_no_follow(&child)?;
        if !super::same_file(&meta, &m) || m.nlink() != 1 { return Err(io::Error::other("changed during read")); }
        Ok(Self { bytes, mode: m.mode() & 0o777, inode: (m.dev(), m.ino()) })
    }

    pub(super) fn optional(path: &Path) -> Result<Option<Self>, String> {
        match Self::read(path) {
            Ok(image) => Ok(Some(image)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Exchange under the pinned parent and check the displaced file, not just the name
    /// before the rename. Return the staged identity even on a subsequent sync failure.
    pub(super) fn replace(&self, path: &Path, bytes: &[u8]) -> Result<Publication, String> {
        let err = |e: io::Error| format!("{}: {e}", path.display());
        let (pin, _) = pinned(path).map_err(err)?;
        // fail-open-allow: reopen only our O_PATH directory descriptor for fsync, propagating every error.
        let dir = File::open(format!("/proc/self/fd/{}", pin.as_raw_fd())).map_err(err)?;
        self.verify(path)?;
        let published = match fleetd_infra::fs::configwrite::replace_bytes_at(dir, path, self.inode, self.mode, &self.bytes, bytes) {
            Ok(receipt) => receipt,
            Err(e) if e.published => return Ok(Publication::Uncertain(format!("{}: {e}", path.display()))),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let installed = Self { bytes: bytes.to_vec(), mode: self.mode, inode: published.inode };
        let synced = published.synced.map(|_| ()).map_err(|e| format!("{}: {e}", path.display()));
        Ok(Publication::Installed(installed, synced))
    }

    pub(super) fn verify(&self, path: &Path) -> Result<(), String> {
        if Self::optional(path)?.as_ref() == Some(self) { Ok(()) }
        else { Err(format!("{} changed during rename", path.display())) }
    }
}

// Publish a complete file without replacing a racing writer. Only our own
// scratch name is ever removed on a failed publish.
// writes: fleet's own
pub(super) fn publish(path: &Path, bytes: &[u8], mode: u32) -> io::Result<Image> {
    let (_dir, child) = pinned(path)?;
    let temp = child.with_file_name(format!(".rename-{}", record::hex_token_pub(16)));
    // fail-open-allow: the open's error is carried out with ?, not collapsed; it is a write of our own fresh scratch name, not a state read
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    let result = (|| {
        f.write_all(bytes)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        let m = f.metadata()?;
        fs::hard_link(&temp, &child)?;
        Ok(Image { bytes: bytes.to_vec(), mode, inode: (m.dev(), m.ino()) })
    })();
    let _ = fs::remove_file(temp);
    result
}

// Claim the entry before deleting it. If a writer won the interval between
// verification and rename, put its entry back without replacing another one.
// writes: fleet's own
fn remove(path: &Path, expected: &Image) -> Result<(), String> {
    expected.verify(path)?;
    let err = |e| format!("{}: {e}", path.display());
    let (_dir, child) = pinned(path).map_err(err)?;
    let name = format!(".rename-{}", record::hex_token_pub(16));
    let temp = child.with_file_name(&name);
    fs::rename(&child, &temp).map_err(err)?;
    let result = match capture_no_follow(&temp) {
        Ok((bytes, m)) if (m.dev(), m.ino()) == expected.inode && bytes == expected.bytes
            && m.nlink() == 1 && m.mode() & 0o777 == expected.mode => fs::remove_file(&temp),
        _ => Err(io::Error::other("changed during removal")),
    };
    if let Err(e) = result {
        fs::hard_link(&temp, &child).and_then(|_| fs::remove_file(&temp))
            .map_err(|why| format!("{}: recover {name} by hand ({why})", path.display()))?;
        return Err(err(e));
    }
    Ok(())
}

#[derive(PartialEq)]
struct Book {
    place: &'static str,
    source: PathBuf,
    target: PathBuf,
    original: Image,
    output: Vec<u8>,
    rest: bool,
}

#[derive(PartialEq)]
pub(super) struct Books {
    files: Vec<Book>,
    absent: Vec<PathBuf>,
}

impl Books {
    pub(super) fn plan(global: &Path, old: &str, new: &str) -> Result<Self, String> {
        let rest = lifecycle::rest_dir(global);
        let freeze = freezer::Knobs::read(global).freeze_dir;
        if !rest.starts_with(global.join(".state")) || freeze.is_empty()
            || !Path::new(&freeze).components().all(|c| matches!(c, Component::Normal(_))) {
            return Err("rest or freeze outside .state requires separate migration".into());
        }
        let from = paths(global, &rest, &freeze, old);
        let to = paths(global, &rest, &freeze, new);
        let mut files = Vec::new();
        let mut absent = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for ((place, source), (_, target)) in from.into_iter().zip(to) {
            if Image::optional(&target)?.is_some() { return Err(format!("{} already exists", target.display())); }
            if !seen.insert(source.clone()) { return Err(format!("overlapping state paths at {}", source.display())); }
            let Some(original) = Image::optional(&source)? else {
                absent.extend([source, target]);
                continue;
            };
            let is_rest = source == lifecycle::rest_path_in(&rest, old);
            let mut output = original.bytes.clone();
            // Preserve opaque sidecars and nested history; only the top-level
            // seat binding belongs to this move. Rest is a start gate, so
            // require the very same shape its reader accepts before publishing.
            let parsed = serde_json::from_slice::<Value>(&output);
            if is_rest {
                let doc = parsed.as_ref().map_err(|e| format!("{}: {e}", source.display()))?;
                if let Some(why) = wake::rest::invalid(doc, old) { return Err(format!("{}: {why}", source.display())); }
            }
            if let Ok(mut doc) = parsed {
                if let Some(field) = doc.get_mut("seat") {
                    if !field.as_str().is_some_and(|s| s.eq_ignore_ascii_case(old)) {
                        return Err(format!("{} names a different seat", source.display()));
                    }
                    *field = Value::from(new);
                    output = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
                }
            }
            files.push(Book { place, source, target, original, output, rest: is_rest });
        }
        Ok(Self { files, absent })
    }

    /// Whether the old name's rest book, the bytes this plan read, holds a rest that stands at `now` (the one rest model's
    /// own test, [`wake::rest::over`]). No second read of the file: the rename's key steps judge what the plan moves.
    pub(super) fn rests(&self, now: f64) -> bool {
        self.files.iter().filter(|book| book.rest).any(|book| {
            serde_json::from_slice::<wake::rest::RestRecord>(&book.original.bytes).is_ok_and(|record| !wake::rest::over(&record, now))
        })
    }

    pub(super) fn summary(&self) -> String {
        format!("state: {} files ({} rest); proxy folder stays", self.files.len(), self.files.iter().filter(|b| b.rest).count())
    }

    pub(super) fn counts(&self) -> Vec<String> {
        let mut counts = Vec::new();
        for name in ["seat-rest", "seat-archive", "seat-mood", "ownerask", "said-done", "lanefill", "interrupt-notes", "freeze"] {
            let count = self.files.iter().filter(|book| book.place == name).count();
            counts.push(format!("  {name}: {count}"));
        }
        counts.push("  rebuilt (not moved): seat-places, seat-tools, whisper-fires, beacons".into());
        counts
    }

    /// `mood`: the mood files alone, once the lineage stands. Shown before it, the lead heard each standing blocker
    /// again from an agent it did not know.
    pub(super) fn install(&self, global: &Path, old: &str, new: &str, mood: bool, done: &mut Undos) -> Result<(), String> {
        if !mood && &Self::plan(global, old, new)? != self { return Err("state changed since preview".into()); }
        for book in self.files.iter().filter(|book| (book.place == "seat-mood") == mood) {
            let path = book.target.clone();
            let installed = publish(&path, &book.output, book.original.mode).map_err(|e| format!("{}: {e}", path.display()))?;
            done.push((if book.rest { "destination rest" } else { "state" },
                Box::new(move || remove(&path, &installed).map_err(Error::refused))));
        }
        self.verify(mood)
    }

    fn verify(&self, mood: bool) -> Result<(), String> {
        for path in &self.absent {
            if Image::optional(path)?.is_some() { return Err(format!("{} appeared during rename", path.display())); }
        }
        for book in &self.files {
            book.original.verify(&book.source)?;
            if (mood || book.place != "seat-mood") && Image::optional(&book.target)?.is_none_or(|i| i.bytes != book.output) {
                return Err(format!("{} changed during rename", book.target.display()));
            }
        }
        Ok(())
    }

    pub(super) fn retire(&self, done: &mut Undos) -> Result<(), String> {
        self.verify(true)?;
        // Rest was installed first, so its source is retired last.
        for book in self.files.iter().rev() {
            remove(&book.source, &book.original)?;
            let path = book.source.clone();
            let bytes = book.original.bytes.clone();
            let mode = book.original.mode;
            done.push(("source state", Box::new(move || publish(&path, &bytes, mode).map(|_| ())
                .map_err(|e| Error::refused(format!("{}: {e}", path.display()))))));
        }
        Ok(())
    }
}
