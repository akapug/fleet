package main

// The verbs whose owner is a Python file shipped in this same sealed release (fabd/mirror.py's status, timer and src,
// workverb.py, releaseverb.py, storage_matrix.py, scratch*.py) all reach it the same way: resolve this binary's real
// path, take the release root two directories up, and exec `python3 -I -S <release>/fabd/<script> <argv>`. One spelling, so a change to
// the interpreter flags or the release layout cannot land in five files and miss the sixth.

import (
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
)

// releaseScript is the release's Python owner of script (a name under fabd/), from a binary's real path:
// <release>/bin/fabc-client -> <release>/fabd/<script>. Pure, so a test pins the layout without exec.
func releaseScript(binary, script string) string {
	return filepath.Join(filepath.Dir(filepath.Dir(binary)), "fabd", script)
}

// releaseBinary is this binary's real path, symlinks resolved (<release>/bin/fabc-client).
func releaseBinary() (string, error) {
	binary, err := os.Executable()
	if err != nil {
		return "", err
	}
	return filepath.EvalSymlinks(binary)
}

// releaseTree is this binary's release root, two directories up from its real path: where the Python owners sit under
// fabd/ and the settings catalog under fleetd/ (fab mirror ensure reads fleetd/fab-defaults.json there).
func releaseTree() (string, error) {
	binary, err := releaseBinary()
	if err != nil {
		return "", err
	}
	return filepath.Dir(filepath.Dir(binary)), nil
}

// pythonOwner is the interpreter and the release's script path for script, from this binary's own real path.
func pythonOwner(script string) (python, path string, err error) {
	binary, err := releaseBinary()
	if err != nil {
		return "", "", err
	}
	python, err = exec.LookPath("python3")
	if err != nil {
		return "", "", err
	}
	return python, releaseScript(binary, script), nil
}

// execPython replaces this process with the release's Python owner of script (a name under fabd/), passing argv after it.
// It returns only on failure, as the exit code die gives.
func execPython(script string, argv []string) int {
	python, path, err := pythonOwner(script)
	if err != nil {
		return die(err.Error())
	}
	args := append([]string{python, "-I", "-S", path}, argv...)
	if err := syscall.Exec(python, args, os.Environ()); err != nil {
		return die(err.Error())
	}
	return 2
}
