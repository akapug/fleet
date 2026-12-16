#![forbid(unsafe_code)]
//! Isolated snapshot-tree process runner for Duty 4 gate checks.
//!
//! Each check invocation materializes a fresh, RAII-cleaned working tree of the
//! requested snapshot `tip` without mutating the source repository. Behavioral
//! negative invocations apply the supplied `tooth_patch` strictly inside their
//! own isolated tree before executing the exact same trusted command.

use crate::judge::DEFAULT_MAX_OUTPUT_BYTES;
use crate::GitOid;
#[cfg(target_os = "linux")]
use fleetd_infra::managed_process::{ManagedProcess, Outcome as ManagedOutcome};
use fleetd_infra::time::Deadline;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The git every gate step runs, unless the caller names another (a setting, never a literal at a call site).
pub const DEFAULT_GIT_PROGRAM: &str = "/usr/bin/git";
/// The shell that execs a gate step in its tree with its output captured.
pub const DEFAULT_SHELL_PROGRAM: &str = "/bin/sh";

/// The directory isolated trees and capture files are made under, unless the caller names another. On the hub
/// /tmp is RAM, so production callers name a work partition.
pub fn default_scratch_root() -> PathBuf {
    std::env::temp_dir()
}

/// Process exit outcome aligned with `fleetd_infra::managed_process::Outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessOutcome {
    Exited(i32),
    Signaled(i32),
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionOutput {
    pub outcome: ProcessOutcome,
    pub combined_output: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    InvalidProgram,
    /// The command printed more than the capture cap: a prefix is not the whole output, so no marker is read from it.
    OutputTooLarge,
    InvalidRepoPath(String),
    SnapshotMaterializeFailed(String),
    ToothApplyFailed(String),
    /// This runner cannot lay a bound tree out on disk, so a filesystem check over it is unproved.
    TreeNotMaterializable,
    SpawnFailed(String),
    CleanupUnverified(String),
}

/// Execution seam aligned with `fleetd_infra::managed_process::ManagedProcess`:
/// receives absolute program, literal argv, the snapshot to materialize (the artifact tree the gate binds,
/// or a commit), monotonic run & cleanup deadlines, and optional tooth patch. Every step of a run, the
/// snapshot's materialization and the tooth's application included, ends by `run_until`.
pub trait GateRunner {
    fn run(
        &self,
        program: &Path,
        args: &[OsString],
        snapshot: GitOid,
        run_until: Deadline,
        clean_until: Deadline,
        tooth_patch: Option<&[u8]>,
    ) -> Result<ExecutionOutput, RunnerError>;

    /// The bound tree laid out on disk under a fresh scratch directory, with the tree's own file types (a git
    /// symlink entry becomes a real symlink, a regular file a regular file). gen3's static contract is a filesystem
    /// invariant (gen3 `scripts/run_judge.py:189-193` reads `root / "AGENTS.md"` and `os.readlink(root / "CLAUDE.md")`
    /// inside `worktree()`'s checked-out tree, `scripts/run_judge.py:289`), so a check that reads the tree needs the
    /// tree, never a command's stdout. The default refuses: a runner that cannot lay the tree out proves no filesystem
    /// fact, and a stub must not answer one. The returned tree is removed when the guard drops, by every path.
    fn materialize(
        &self,
        snapshot: GitOid,
        run_until: Deadline,
        clean_until: Deadline,
    ) -> Result<MaterializedTree, RunnerError> {
        let _ = (snapshot, run_until, clean_until);
        Err(RunnerError::TreeNotMaterializable)
    }
}

/// A bound tree laid out on disk for a filesystem check; dropping it removes the tree.
pub struct MaterializedTree {
    root: PathBuf,
    _guard: TempDirGuard,
}

impl MaterializedTree {
    pub(crate) fn new(root: PathBuf, guard: TempDirGuard) -> Self {
        Self {
            root,
            _guard: guard,
        }
    }

    /// The tree's root, the directory gen3's `root` names in `execute(root, check)`.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Production `GateRunner` backed by `fleetd_infra::managed_process::ManagedProcess`
/// and per-invocation isolated snapshot trees materialized from `repo_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedProcessRunner {
    pub repo_path: PathBuf,
    pub git_program: PathBuf,
    pub shell_program: PathBuf,
    pub scratch_root: PathBuf,
    /// Output past this many bytes refuses the run (`RunnerError::OutputTooLarge`); with
    /// `GateConfig::max_output_bytes` the smaller of the two is the limit.
    pub max_capture_bytes: usize,
}

impl ManagedProcessRunner {
    pub fn new(repo_path: PathBuf) -> Self {
        Self {
            repo_path,
            git_program: PathBuf::from(DEFAULT_GIT_PROGRAM),
            shell_program: PathBuf::from(DEFAULT_SHELL_PROGRAM),
            scratch_root: default_scratch_root(),
            max_capture_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }

    fn git_step(
        &self,
        scratch: &Path,
        cwd: &Path,
        env: &[(&str, &Path)],
        args: &[OsString],
        until: (Deadline, Deadline),
    ) -> Result<(), String> {
        let out = git_bounded(&self.shell_program, &self.git_program, scratch, cwd, env, args, until)?;
        match out.exit {
            Some(0) => Ok(()),
            Some(code) => Err(format!("exit {code}: {}", String::from_utf8_lossy(&out.stderr).trim())),
            None => Err("timed out or signaled before run_until".to_owned()),
        }
    }

    fn materialize_snapshot_tree(
        &self,
        snapshot: GitOid,
        until: (Deadline, Deadline),
    ) -> Result<(TempDirGuard, PathBuf), RunnerError> {
        let temp_root = create_temp_dir(&self.scratch_root, "fleetd-gate-tree")?;
        let work_tree = temp_root.0.join("tree");
        self.checkout_tree_into(&temp_root.0, &work_tree, snapshot, until)?;
        Ok((temp_root, work_tree))
    }

    /// Lay `snapshot` out under `work_tree` (created here) with git's own file types: a `120000` entry becomes a
    /// symlink, a `100644` entry a regular file. Reads the tree through a private index under `temp_root`, so the
    /// source repository's index and refs are never touched.
    fn checkout_tree_into(
        &self,
        temp_root: &Path,
        work_tree: &Path,
        snapshot: GitOid,
        until: (Deadline, Deadline),
    ) -> Result<(), RunnerError> {
        if !self.git_program.is_absolute() {
            return Err(RunnerError::SnapshotMaterializeFailed(
                "git_program must be absolute".to_owned(),
            ));
        }
        if !self.repo_path.is_dir() {
            return Err(RunnerError::InvalidRepoPath(format!(
                "repo_path is not a directory: {}",
                self.repo_path.display()
            )));
        }

        std::fs::create_dir(work_tree).map_err(|e| {
            RunnerError::SnapshotMaterializeFailed(format!("create work tree dir: {e}"))
        })?;
        let index_path = temp_root.join("index");
        let env = [("GIT_INDEX_FILE", index_path.as_path())];

        let read_tree = [
            OsString::from("-C"),
            self.repo_path.clone().into_os_string(),
            OsString::from("read-tree"),
            OsString::from(snapshot.to_hex()),
        ];
        self.git_step(temp_root, temp_root, &env, &read_tree, until)
            .map_err(|e| RunnerError::SnapshotMaterializeFailed(format!("git read-tree: {e}")))?;

        let mut prefix_arg = OsString::from("--prefix=");
        prefix_arg.push(work_tree.as_os_str());
        prefix_arg.push("/");
        let checkout = [
            OsString::from("-C"),
            self.repo_path.clone().into_os_string(),
            OsString::from("--work-tree"),
            work_tree.to_path_buf().into_os_string(),
            OsString::from("checkout-index"),
            OsString::from("-a"),
            OsString::from("-f"),
            prefix_arg,
        ];
        let checked_out = self.git_step(temp_root, temp_root, &env, &checkout, until);
        let _ = std::fs::remove_file(&index_path);
        checked_out
            .map_err(|e| RunnerError::SnapshotMaterializeFailed(format!("git checkout-index: {e}")))
    }

    fn apply_tooth_patch(
        &self,
        temp_root: &Path,
        work_tree: &Path,
        patch: &[u8],
        until: (Deadline, Deadline),
    ) -> Result<(), RunnerError> {
        if patch.is_empty() {
            return Err(RunnerError::ToothApplyFailed(
                "empty tooth patch".to_owned(),
            ));
        }
        // The patch is a file beside (never inside) the tree; git apply reads it from there.
        let patch_path = temp_root.join("tooth.patch");
        std::fs::write(&patch_path, patch)
            .map_err(|e| RunnerError::ToothApplyFailed(format!("write tooth patch: {e}")))?;
        let env = [("GIT_CEILING_DIRECTORIES", temp_root)];
        let apply = [OsString::from("apply"), patch_path.into_os_string()];
        self.git_step(temp_root, work_tree, &env, &apply, until)
            .map_err(|e| RunnerError::ToothApplyFailed(format!("git apply: {e}")))
    }
}

/// What one bounded git step printed and how it ended (`None`: it was stopped at its deadline or signaled).
pub(crate) struct GitOutput {
    pub exit: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run one git step as an owned process group that ends by `until.0` (cleanup verified by `until.1`), in `cwd`,
/// with the global and system git config off and `env` exported, stdin closed and stdout/stderr captured to files
/// under `scratch`. Every git the gate runs goes through here, so none of them outlives its deadline.
#[cfg(target_os = "linux")]
pub(crate) fn git_bounded(
    shell: &Path,
    git: &Path,
    scratch: &Path,
    cwd: &Path,
    env: &[(&str, &Path)],
    args: &[OsString],
    until: (Deadline, Deadline),
) -> Result<GitOutput, String> {
    if !git.is_absolute() || !shell.is_absolute() {
        return Err("git and shell programs must be absolute".to_owned());
    }
    let out_path = unique_temp_path(scratch, "fleetd-gate-git-out");
    let err_path = unique_temp_path(scratch, "fleetd-gate-git-err");
    let _out_guard = TempCaptureGuard(out_path.clone());
    let _err_guard = TempCaptureGuard(err_path.clone());
    let mut wrapped = vec![
        OsString::from("-c"),
        OsString::from(
            "dir=\"$1\"; out=\"$2\"; err=\"$3\"; shift 3; \
             while [ \"$1\" != -- ]; do export \"$1\"; shift; done; shift; \
             exec >\"$out\" 2>\"$err\" </dev/null; cd -- \"$dir\" || exit 126; exec \"$@\"",
        ),
        OsString::from("fleet-gate-git"),
        cwd.as_os_str().to_os_string(),
        out_path.as_os_str().to_os_string(),
        err_path.as_os_str().to_os_string(),
        OsString::from("GIT_CONFIG_GLOBAL=/dev/null"),
        OsString::from("GIT_CONFIG_NOSYSTEM=1"),
    ];
    for (name, value) in env {
        let mut assignment = OsString::from(*name);
        assignment.push("=");
        assignment.push(value.as_os_str());
        wrapped.push(assignment);
    }
    wrapped.push(OsString::from("--"));
    wrapped.push(git.as_os_str().to_os_string());
    wrapped.extend(args.iter().cloned());

    let mut child = ManagedProcess::spawn(shell, &wrapped).map_err(|e| format!("spawn: {e}"))?;
    let outcome = child
        .wait(until.0, until.1)
        .map_err(|e| format!("cleanup unverified: {e}"))?;
    let exit = match outcome {
        ManagedOutcome::TimedOut(_) => None,
        ManagedOutcome::Exited(status) => status.code(),
    };
    let stdout = fleetd_infra::fs::read_regular(&out_path).map_err(|e| format!("read stdout: {e}"))?;
    let stderr = match fleetd_infra::fs::read_regular(&err_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("read stderr: {e}")),
    };
    Ok(GitOutput { exit, stdout, stderr })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn git_bounded(
    _shell: &Path,
    _git: &Path,
    _scratch: &Path,
    _cwd: &Path,
    _env: &[(&str, &Path)],
    _args: &[OsString],
    _until: (Deadline, Deadline),
) -> Result<GitOutput, String> {
    Err("bounded git requires Linux".to_owned())
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempCaptureGuard(PathBuf);
impl Drop for TempCaptureGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) struct TempDirGuard(pub(crate) PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unique_temp_path(root: &Path, prefix: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    root.join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()))
}

fn create_capture_file(root: &Path) -> Result<(TempCaptureGuard, PathBuf), RunnerError> {
    let path = unique_temp_path(root, "fleetd-gate-out");
    fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().create_new(true).read(true).write(true), false)
        .map_err(|e| RunnerError::SpawnFailed(format!("capture file: {e}")))?;
    Ok((TempCaptureGuard(path.clone()), path))
}

pub(crate) fn create_temp_dir(root: &Path, prefix: &str) -> Result<TempDirGuard, RunnerError> {
    let path = unique_temp_path(root, prefix);
    std::fs::create_dir(&path)
        .map_err(|e| RunnerError::SnapshotMaterializeFailed(format!("create temp dir: {e}")))?;
    Ok(TempDirGuard(path))
}

impl GateRunner for ManagedProcessRunner {
    /// Lay out the bound tree for a filesystem check: gen3's `worktree()` checkout, without a command.
    fn materialize(
        &self,
        snapshot: GitOid,
        run_until: Deadline,
        clean_until: Deadline,
    ) -> Result<MaterializedTree, RunnerError> {
        let until = (run_until, clean_until);
        let (guard, work_tree) = self.materialize_snapshot_tree(snapshot, until)?;
        Ok(MaterializedTree::new(work_tree, guard))
    }

    fn run(
        &self,
        program: &Path,
        args: &[OsString],
        snapshot: GitOid,
        run_until: Deadline,
        clean_until: Deadline,
        tooth_patch: Option<&[u8]>,
    ) -> Result<ExecutionOutput, RunnerError> {
        if !program.is_absolute() {
            return Err(RunnerError::InvalidProgram);
        }
        let meta = std::fs::metadata(program)
            .map_err(|e| RunnerError::SpawnFailed(format!("program metadata: {e}")))?;
        #[cfg(unix)]
        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
            return Err(RunnerError::SpawnFailed(
                "program is not executable".to_owned(),
            ));
        }
        let until = (run_until, clean_until);
        let (tree_guard, work_tree) = self.materialize_snapshot_tree(snapshot, until)?;
        if let Some(patch) = tooth_patch {
            self.apply_tooth_patch(&tree_guard.0, &work_tree, patch, until)?;
        }

        #[cfg(target_os = "linux")]
        {
            let (_capture_guard, out_path) = create_capture_file(&self.scratch_root)?;
            let mut wrapped = Vec::with_capacity(args.len() + 6);
            wrapped.extend([
                OsString::from("-c"),
                OsString::from(
                    "dir=\"$1\"; out=\"$2\"; shift 2; exec >\"$out\" 2>&1; cd -- \"$dir\" || exit 126; exec \"$@\"",
                ),
                OsString::from("fleet-gate-exec"),
                work_tree.as_os_str().to_os_string(),
                out_path.as_os_str().to_os_string(),
                program.as_os_str().to_os_string(),
            ]);
            wrapped.extend(args.iter().cloned());

            let mut child = ManagedProcess::spawn(&self.shell_program, &wrapped)
                .map_err(|e| RunnerError::SpawnFailed(e.to_string()))?;
            let outcome = match child
                .wait(run_until, clean_until)
                .map_err(|e| RunnerError::CleanupUnverified(e.to_string()))?
            {
                ManagedOutcome::TimedOut(_) => ProcessOutcome::TimedOut,
                ManagedOutcome::Exited(s) => s
                    .code()
                    .map(ProcessOutcome::Exited)
                    .or_else(|| s.signal().map(ProcessOutcome::Signaled))
                    .unwrap_or(ProcessOutcome::Exited(-1)),
            };
            let (buf, _) = fleetd_infra::fs::read_no_follow(&out_path, self.max_capture_bytes as u64, false)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::InvalidData {
                        RunnerError::OutputTooLarge
                    } else {
                        RunnerError::CleanupUnverified(format!("read capture: {e}"))
                    }
                })?;
            Ok(ExecutionOutput {
                outcome,
                combined_output: String::from_utf8_lossy(&buf).into_owned(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (args, run_until, clean_until, tree_guard, work_tree);
            Err(RunnerError::SpawnFailed(
                "ManagedProcessRunner requires Linux".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::crypto::{hex_encode, random_bytes};
    use std::process::Command;
    use std::time::{Duration, Instant};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let suffix = hex_encode(&random_bytes::<8>().expect("random bytes"));
            let p = std::env::temp_dir().join(format!("fleetd-gates-{tag}-{suffix}"));
            std::fs::create_dir_all(&p).expect("create test dir");
            Self(p)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git_ok(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fail_open_cure_runner_refuses_symlinked_capture_and_stderr() {
        let scratch = TestDir::new("runner-sym");
        let repo = scratch.0.join("repo");
        let run_scratch = scratch.0.join("run-scratch");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::create_dir_all(&run_scratch).expect("mkdir run_scratch");
        git_ok(&repo, &["init"]);
        std::fs::write(repo.join("README.md"), "hello\n").expect("write readme");
        git_ok(&repo, &["add", "README.md"]);
        git_ok(&repo, &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-m", "init"]);
        let head = GitOid::from_hex(&git_ok(&repo, &["rev-parse", "HEAD"])).expect("head oid");

        let secret = scratch.0.join("secret.txt");
        std::fs::write(&secret, "SECRET_MUST_NOT_BE_FOLLOWED\n").expect("write secret");

        let script = scratch.0.join("swap-capture.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -e\nfor f in \"{dir}\"/fleetd-gate-out-*; do\n  rm -f \"$f\"\n  ln -s \"{secret}\" \"$f\"\ndone\n",
                dir = run_scratch.display(),
                secret = secret.display(),
            ),
        )
        .expect("write script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");

        let mut runner = ManagedProcessRunner::new(repo);
        runner.scratch_root = run_scratch.clone();
        let now = Instant::now();
        let run_until = Deadline::from_start(now, Duration::from_secs(15)).expect("run deadline");
        let clean_until = Deadline::from_start(run_until.instant(), Duration::from_secs(5)).expect("clean deadline");
        let res = runner.run(&script, &[], head, run_until, clean_until, None);
        assert!(
            matches!(&res, Err(RunnerError::CleanupUnverified(msg)) if msg.contains("read capture")),
            "expected symlinked capture file to fail closed, got: {res:?}"
        );

        // git_bounded: replacing stderr capture file with a symlink must fail closed, never swallow error or follow link.
        let git_scratch = scratch.0.join("git-scratch");
        std::fs::create_dir_all(&git_scratch).expect("mkdir git_scratch");
        let fake_git = scratch.0.join("fake-git.sh");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\nset -e\nfor f in \"{dir}\"/fleetd-gate-git-err-*; do\n  rm -f \"$f\"\n  ln -s \"{secret}\" \"$f\"\ndone\n",
                dir = git_scratch.display(),
                secret = secret.display(),
            ),
        )
        .expect("write fake_git");
        let mut gp = std::fs::metadata(&fake_git).expect("meta").permissions();
        gp.set_mode(0o755);
        std::fs::set_permissions(&fake_git, gp).expect("chmod fake_git");

        let err = match git_bounded(
            Path::new(DEFAULT_SHELL_PROGRAM),
            &fake_git,
            &git_scratch,
            &scratch.0,
            &[],
            &[],
            (run_until, clean_until),
        ) {
            Err(e) => e,
            Ok(out) => panic!(
                "symlinked stderr capture must fail closed, got Ok(exit={:?}, stderr={:?})",
                out.exit,
                String::from_utf8_lossy(&out.stderr)
            ),
        };
        assert!(err.contains("read stderr"), "expected read stderr refusal, got: {err}");
    }
}
