//! cv, the session search, is a part a box may not have: the one reading of `sessions.cv_exe`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const CV_CLAUSE: &str = "cv is not installed — it installs from https://github.com/emberian/cv";

/// What a surface says where there is no cv: a part a box does not have is off, not broken.
pub const NO_CV_HERE: &str = "no cv here";

/// Why there is no cv here: `sessions.cv_exe` says `none`, or names no program and none is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CvOff {
    Chosen,
    Absent,
}

/// The one reading of `sessions.cv_exe`. `run` starts the program it is given and answers [`CV_CLAUSE`] when that program
/// is not there. With no path set (empty or the bare shipped `cv`) an absent cv is off; a set path that does not run is
/// a fault, named.
pub fn with_cv<T>(exe: &str, run: impl FnOnce(&str) -> Result<T, String>) -> Result<Result<T, String>, CvOff> {
    let exe = exe.trim();
    if exe == "none" {
        return Err(CvOff::Chosen);
    }
    let unset = exe.is_empty() || exe == "cv";
    match run(if unset { "cv" } else { exe }) {
        Err(why) if why == CV_CLAUSE => {
            if unset { Err(CvOff::Absent) } else { Ok(Err(format!("sessions.cv_exe {exe}: {why}"))) }
        }
        read => Ok(read),
    }
}

/// Is there a cv here, asked before anything is done for a cv call: the program it would start.
pub fn cv_here(exe: &str) -> Result<Result<String, String>, CvOff> {
    with_cv(exe, |program| match which(program) {
        Some(_) => Ok(program.to_owned()),
        None => Err(CV_CLAUSE.to_owned()),
    })
}

/// `which(1)`: the absolute path of `exe` on `PATH`, or `None`.
pub fn which(exe: &str) -> Option<PathBuf> {
    which_on(std::env::var_os("PATH").as_deref(), exe)
}

/// The impure half of [`which`], split so a test can pass a PATH without touching the process's own.
pub fn which_on(path: Option<&OsStr>, exe: &str) -> Option<PathBuf> {
    let exe_path = Path::new(exe);
    if exe_path.is_absolute() {
        return (exe_path.is_file()).then(|| exe_path.to_path_buf());
    }
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(exe))
        .find(|candidate| candidate.is_file())
}
