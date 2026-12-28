package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestCliExecIsolatedCwdSubprocess(t *testing.T) {
	raw := os.Getenv("FLEET_TEST_CLI_EXEC_ANSWER")
	if raw == "" {
		return
	}
	var answer cliAnswer
	if err := json.Unmarshal([]byte(raw), &answer); err != nil {
		t.Fatalf("decode cliAnswer: %v", err)
	}
	cliExec(answer)
}

func runCliExecSubprocess(t *testing.T, argv []string, cwd string) (string, error) {
	t.Helper()
	raw, err := json.Marshal(map[string]any{
		"exec": map[string]any{"argv": argv, "env": map[string]string{}, "cwd": cwd, "unset": []string{}},
	})
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(os.Args[0], "-test.run=^TestCliExecIsolatedCwdSubprocess$")
	cmd.Env = append(os.Environ(), "FLEET_TEST_CLI_EXEC_ANSWER="+string(raw))
	out, err := cmd.CombinedOutput()
	return string(out), err
}

// danger: refusal: `fleet seat launch` for an isolated OS-user seat must not fail in os.Chdir before
// sudo when the caller UID cannot traverse the principal's 0700 home; it must enter neutral outer
// cwd "/" while the isolated wrapper runs inner `cd` after switching UID, and non-isolated launches
// must still fail closed on an untraversable cwd.
func TestCliExecIsolatedUsesNeutralOuterCwdAndNonIsolatedFailsClosed(t *testing.T) {
	const chdirSh = `cd "$1" && shift && exec "$@"`
	dir := t.TempDir()
	privHome := filepath.Join(dir, "stage_a")
	privWt := filepath.Join(privHome, "wt")
	if err := os.MkdirAll(privWt, 0o700); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(privHome, 0o700) })
	mkIsolatedArgv := func(launcher string, cmd ...string) []string {
		return append([]string{
			launcher, "-n", "-u", "stage_a", "--", "env", "-i",
			"HOME=" + privHome, "USER=stage_a", "LOGNAME=stage_a", "PATH=/usr/bin:/bin",
			"/bin/sh", "-c", chdirSh, "sh", privWt,
		}, cmd...)
	}

	// Part 1: fake sudo logs outer PWD and args; privHome is chmod 0000 (untraversable by caller).
	sudoLog := filepath.Join(dir, "sudo.log")
	fakeSudo := filepath.Join(dir, "fake-sudo")
	if err := os.WriteFile(fakeSudo, []byte("#!/bin/sh\nprintf 'OUTER_PWD=%s\\nARGS=%s\\n' \"$PWD\" \"$*\" > '"+sudoLog+"'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(privHome, 0o000); err != nil {
		t.Fatal(err)
	}
	if out, err := runCliExecSubprocess(t, mkIsolatedArgv(fakeSudo, "/bin/true"), privWt); err != nil {
		t.Fatalf("isolated cliExec (legacy) must not fail before sudo on untraversable 0000 home: err=%v out=%q", err, out)
	}
	gotLog, err := os.ReadFile(sudoLog)
	if err != nil {
		t.Fatalf("fake sudo did not run: %v", err)
	}
	if !strings.Contains(string(gotLog), "OUTER_PWD=/\n") || !strings.Contains(string(gotLog), privWt) {
		t.Fatalf("isolated cliExec must use neutral outer cwd / and preserve inner cd %s, got:\n%s", privWt, string(gotLog))
	}
	// Part 1b: narrow single-binary `fleetd seat-exec --uid ... --chdir <privWt> -- ...` wrapper.
	seatExecArgv := []string{
		fakeSudo, "-n", "-u", "stage_a", "--", "/usr/local/bin/fleetd", "seat-exec",
		"--uid", "2001", "--chdir", privWt, "--env", "PATH=/usr/bin:/bin", "--", "/bin/true",
	}
	if out, err := runCliExecSubprocess(t, seatExecArgv, privWt); err != nil {
		t.Fatalf("isolated cliExec (seat-exec) must not fail before sudo on untraversable 0000 home: err=%v out=%q", err, out)
	}
	gotExecLog, err := os.ReadFile(sudoLog)
	if err != nil || !strings.Contains(string(gotExecLog), "OUTER_PWD=/\n") || !strings.Contains(string(gotExecLog), "seat-exec") {
		t.Fatalf("seat-exec cliExec must use neutral outer cwd /, got %q (err=%v)", string(gotExecLog), err)
	}

	// Part 2: non-isolated cliExec on the same untraversable 0000 home MUST fail closed
	// (even if its argv text contains the chdir snippet).
	trapLog, trapBin := filepath.Join(dir, "trap.log"), filepath.Join(dir, "trap")
	if err := os.WriteFile(trapBin, []byte("#!/bin/sh\necho RAN > '"+trapLog+"'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if out, err := runCliExecSubprocess(t, []string{trapBin, chdirSh}, privWt); err == nil {
		t.Fatalf("non-isolated cliExec must fail closed on untraversable cwd; out=%q", out)
	}
	if _, statErr := os.Stat(trapLog); statErr == nil {
		t.Fatalf("non-isolated program must not execute when cwd chdir fails")
	}

	// Part 3: real inner chdir execution enters privWt inside wrapper.
	if err := os.Chmod(privHome, 0o700); err != nil {
		t.Fatal(err)
	}
	execOutFile, fakeSudoExec := filepath.Join(dir, "inner.log"), filepath.Join(dir, "fake-sudo-exec")
	if err := os.WriteFile(fakeSudoExec, []byte("#!/bin/sh\nshift 4\nexec \"$@\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	innerArgv := mkIsolatedArgv(fakeSudoExec, "/bin/sh", "-c", "printf 'INNER_PWD=%s' \"$PWD\" > '"+execOutFile+"'")
	if out, err := runCliExecSubprocess(t, innerArgv, privWt); err != nil {
		t.Fatalf("isolated cliExec inner cd failed: err=%v out=%q", err, out)
	}
	innerGot, err := os.ReadFile(execOutFile)
	if err != nil || string(innerGot) != "INNER_PWD="+privWt {
		t.Fatalf("want INNER_PWD=%s, got %q (err=%v)", privWt, string(innerGot), err)
	}
}
