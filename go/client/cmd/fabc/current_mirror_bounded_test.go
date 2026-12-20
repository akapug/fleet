package main

import (
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabsettings"
)

func mirrorTestCatalog(full bool) string {
	extra := ""
	if full {
		extra = `,
  "fab.store.refresh_timeout_s": {"type": "int", "default": 120, "min": 1, "max": 7200},
  "fab.store.low_speed_limit_bytes": {"type": "int", "default": 1000, "min": 0, "max": 1000000000},
  "fab.store.low_speed_time_s": {"type": "int", "default": 60, "min": 0, "max": 3600}`
	}
	return `{"keys": {
  "fab.store.root": {"type": "text", "default": "{state}/store"},
  "fab.store.lane_prefix": {"type": "text", "default": "refs/heads/lane/"},
  "fab.store.git_timeout_s": {"type": "int", "default": 900, "min": 10, "max": 7200},
  "fab.store.ref_max_age_days": {"type": "int", "default": 7, "min": 0, "max": 3650},
  "fab.store.ship_grace_min": {"type": "int", "default": 60, "min": 0, "max": 10080}` + extra + `
}}`
}

func setupMirrorTestEnv(t *testing.T, fullCatalog bool, settingsJSON string) (tree, fabHome, store string) {
	t.Helper()
	base := t.TempDir()
	tree = filepath.Join(base, "release")
	fabHome = filepath.Join(base, "fab")
	store = filepath.Join(base, "store")
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), []byte(mirrorTestCatalog(fullCatalog)), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(fabHome, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	if settingsJSON == "" {
		settingsJSON = fmt.Sprintf(`{"fab.store.root": %q}`, store)
	}
	if err := os.WriteFile(filepath.Join(fabHome, "_global", "settings.json"), []byte(settingsJSON), 0o644); err != nil {
		t.Fatal(err)
	}
	return tree, fabHome, store
}

func makeBareOrigin(t *testing.T, name string) (bare, work string) {
	t.Helper()
	base := t.TempDir()
	work = filepath.Join(base, name+"-work")
	bare = filepath.Join(base, name+".git")
	runGit := func(dir string, args ...string) {
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test", "GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test", "GIT_COMMITTER_EMAIL=test@example.com",
			"GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	if err := os.MkdirAll(work, 0o755); err != nil {
		t.Fatal(err)
	}
	runGit(work, "init", "-q", "-b", "main")
	if err := os.WriteFile(filepath.Join(work, "f.txt"), []byte("v1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit(work, "add", "f.txt")
	runGit(work, "commit", "-q", "-m", "v1")
	runGit(base, "clone", "-q", "--bare", work, bare)
	runGit(work, "remote", "add", "origin", bare)
	return bare, work
}

func captureStdoutStderr(t *testing.T, fn func() int) (int, string, string) {
	t.Helper()
	oldOut, oldErr := os.Stdout, os.Stderr
	outR, outW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	errR, errW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout, os.Stderr = outW, errW
	defer func() { os.Stdout, os.Stderr = oldOut, oldErr }()
	rc := fn()
	outW.Close()
	errW.Close()
	outBytes, _ := io.ReadAll(outR)
	errBytes, _ := io.ReadAll(errR)
	outR.Close()
	errR.Close()
	return rc, string(outBytes), string(errBytes)
}

func TestMirrorUnchangedRefreshSkipsFetchConfigAndHead(t *testing.T) {
	realGit, err := exec.LookPath("git")
	if err != nil {
		t.Fatalf("git not found: %v", err)
	}
	bare, work := makeBareOrigin(t, "repo-noop")
	tree, fabHome, _ := setupMirrorTestEnv(t, true, "")

	logFile := filepath.Join(t.TempDir(), "git.log")
	binDir := t.TempDir()
	wrapper := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$*\" >> %q\nexec %q \"$@\"\n", logFile, realGit)
	if err := os.WriteFile(filepath.Join(binDir, "git"), []byte(wrapper), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", binDir+string(os.PathListSeparator)+os.Getenv("PATH"))

	m := &mirrorPass{fabHome: fabHome, settings: fabsettings.New(tree, fabHome)}
	target := "file://" + bare
	rc, lines, where, unreachable := m.ensure(&target)
	if rc != 0 || unreachable || where == nil {
		t.Fatalf("initial ensure failed: rc=%d unreachable=%v lines=%v", rc, unreachable, lines)
	}
	firstLog, _ := os.ReadFile(logFile)
	if !strings.Contains(string(firstLog), "fetch --quiet") {
		t.Fatalf("initial create should fetch; log:\n%s", firstLog)
	}
	if !strings.Contains(string(firstLog), "http.lowSpeedLimit=1000") || !strings.Contains(string(firstLog), "http.lowSpeedTime=60") {
		t.Fatalf("network call missing http.lowSpeed* -c options; log:\n%s", firstLog)
	}

	// Second ensure with unchanged origin: must not fetch, must not write config keys, must not rewrite HEAD.
	if err := os.WriteFile(logFile, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	rc, lines, _, unreachable = m.ensure(&target)
	if rc != 0 || unreachable {
		t.Fatalf("unchanged refresh failed: rc=%d unreachable=%v lines=%v", rc, unreachable, lines)
	}
	noopLog := string(mustReadFile(t, logFile))
	if !strings.Contains(noopLog, "config --local --list") {
		t.Fatalf("unchanged refresh should read local config once; log:\n%s", noopLog)
	}
	if !strings.Contains(noopLog, "ls-remote --symref") {
		t.Fatalf("unchanged refresh should run ls-remote; log:\n%s", noopLog)
	}
	for _, forbidden := range []string{"fetch --quiet", "symbolic-ref HEAD", "config gc.pruneExpire", "config remote.origin.url"} {
		if strings.Contains(noopLog, forbidden) {
			t.Fatalf("unchanged refresh ran %q unexpectedly; log:\n%s", forbidden, noopLog)
		}
	}

	// Advance origin by one commit and verify the next refresh DOES fetch.
	if err := os.WriteFile(filepath.Join(work, "f.txt"), []byte("v2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"add", "f.txt"}, {"commit", "-q", "-m", "v2"}, {"push", "-q", "origin", "main"}} {
		cmd := exec.Command(realGit, args...)
		cmd.Dir = work
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test", "GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test", "GIT_COMMITTER_EMAIL=test@example.com",
			"GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	if err := os.WriteFile(logFile, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	rc, lines, _, unreachable = m.ensure(&target)
	if rc != 0 || unreachable {
		t.Fatalf("changed refresh failed: rc=%d unreachable=%v lines=%v", rc, unreachable, lines)
	}
	changedLog := string(mustReadFile(t, logFile))
	if !strings.Contains(changedLog, "fetch --quiet") {
		t.Fatalf("changed refresh did not fetch new origin commit; log:\n%s", changedLog)
	}
	if strings.Contains(changedLog, "symbolic-ref HEAD") {
		t.Fatalf("HEAD did not change and should not be rewritten; log:\n%s", changedLog)
	}
}

func TestMirrorRefreshStalledOriginBoundedAndDegradedInAll(t *testing.T) {
	realGit, err := exec.LookPath("git")
	if err != nil {
		t.Fatalf("git not found: %v", err)
	}
	goodBare, _ := makeBareOrigin(t, "good")
	stallBare, _ := makeBareOrigin(t, "stall")
	base := t.TempDir()
	store := filepath.Join(base, "store")
	settings := fmt.Sprintf(`{
		"fab.store.root": %q,
		"fab.store.refresh_timeout_s": 1,
		"fab.store.low_speed_limit_bytes": 500,
		"fab.store.low_speed_time_s": 15
	}`, store)
	tree, fabHome, _ := setupMirrorTestEnv(t, true, settings)

	// Create both mirrors cleanly first.
	m := &mirrorPass{fabHome: fabHome, settings: fabsettings.New(tree, fabHome)}
	goodURL := "file://" + goodBare
	stallURL := "file://" + stallBare
	if rc, lines, _, _ := m.ensure(&goodURL); rc != 0 {
		t.Fatalf("seed good mirror: rc=%d lines=%v", rc, lines)
	}
	rc, lines, stallWhere, _ := m.ensure(&stallURL)
	if rc != 0 || stallWhere == nil {
		t.Fatalf("seed stall mirror: rc=%d lines=%v", rc, lines)
	}

	// Wrap git so ls-remote on the stalled mirror spawns a child sleep and stalls past refresh_timeout_s (1s).
	childPIDFile := filepath.Join(base, "child.pid")
	binDir := t.TempDir()
	wrapper := fmt.Sprintf(`#!/bin/sh
case "$*" in
  *"--git-dir=%s"*"ls-remote"*)
    sleep 30 &
    printf '%%s\n' "$!" > %q
    wait
    exit 0
    ;;
esac
exec %q "$@"
`, stallWhere.path, childPIDFile, realGit)
	if err := os.WriteFile(filepath.Join(binDir, "git"), []byte(wrapper), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", binDir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("GIT_HTTP_LOW_SPEED_LIMIT", "999999")
	t.Setenv("GIT_HTTP_LOW_SPEED_TIME", "999")

	// Verify mirrorGitEnv strips inherited low-speed overrides.
	for _, kv := range mirrorGitEnv() {
		if strings.HasPrefix(kv, "GIT_HTTP_LOW_SPEED_LIMIT=") || strings.HasPrefix(kv, "GIT_HTTP_LOW_SPEED_TIME=") {
			t.Fatalf("mirrorGitEnv leaked inherited %s", kv)
		}
	}

	savedNew := newMirrorPassFn
	newMirrorPassFn = func() (*mirrorPass, error) {
		return &mirrorPass{fabHome: fabHome, settings: fabsettings.New(tree, fabHome)}, nil
	}
	t.Cleanup(func() { newMirrorPassFn = savedNew })

	// --all with one stalled mirror and one healthy mirror: exits 0, reports DEGRADED with refresh_timeout_s.
	rc, stdout, stderr := captureStdoutStderr(t, func() int {
		return mirrorEnsureVerb([]string{"--all"})
	})
	if rc != 0 {
		t.Fatalf("ensure --all with 1/2 stalled exited %d, want 0; stdout=%q stderr=%q", rc, stdout, stderr)
	}
	if !strings.Contains(stdout, "fab mirror: DEGRADED "+stallWhere.name+": ") {
		t.Fatalf("stdout missing DEGRADED line for %s:\n%s", stallWhere.name, stdout)
	}
	if !strings.Contains(stdout, "timed out after 1s (fab.store.refresh_timeout_s)") {
		t.Fatalf("stdout missing bounded refresh_timeout_s timeout:\n%s", stdout)
	}
	if !strings.Contains(stdout, "fab mirror: refreshed ") {
		t.Fatalf("stdout missing healthy mirror refresh:\n%s", stdout)
	}

	// Verify the child sleep in the timed-out git process group was killed.
	if rawPID, err := os.ReadFile(childPIDFile); err == nil {
		if pid, perr := strconv.Atoi(strings.TrimSpace(string(rawPID))); perr == nil && pid > 0 {
			time.Sleep(100 * time.Millisecond)
			if killErr := syscall.Kill(pid, 0); killErr == nil {
				_ = syscall.Kill(pid, syscall.SIGKILL)
				t.Fatalf("timed-out mirror git child pid %d survived process-group kill", pid)
			}
		}
	}

	// Remove the healthy mirror so ALL mirrors stall: --all must exit 1.
	goodName := mirrorName(goodURL)
	if err := os.RemoveAll(filepath.Join(store, goodName+mirrorSuffix)); err != nil {
		t.Fatal(err)
	}
	rc, stdout, stderr = captureStdoutStderr(t, func() int {
		return mirrorEnsureVerb([]string{"--all"})
	})
	if rc != 1 {
		t.Fatalf("ensure --all when every mirror stalled exited %d, want 1; stdout=%q stderr=%q", rc, stdout, stderr)
	}
	if !strings.Contains(stderr, "fab mirror: DEGRADED "+stallWhere.name+": ") {
		t.Fatalf("stderr missing DEGRADED line when all mirrors stalled:\n%s", stderr)
	}
}

func TestMirrorBudgetFallbackWhenCatalogOmitsNewKeys(t *testing.T) {
	base := t.TempDir()
	store := filepath.Join(base, "store")
	tree, fabHome, _ := setupMirrorTestEnv(t, false, fmt.Sprintf(`{"fab.store.root": %q, "fab.store.refresh_timeout_s": 45}`, store))
	m := &mirrorPass{fabHome: fabHome, settings: fabsettings.New(tree, fabHome)}
	b, err := m.budget(false)
	if err != nil {
		t.Fatalf("budget(false) on minimal catalog failed: %v", err)
	}
	if b.key != "fab.store.refresh_timeout_s" || b.seconds != 45 {
		t.Fatalf("budget = %+v, want key=fab.store.refresh_timeout_s seconds=45", b)
	}
	if strings.Join(b.config, " ") != "-c http.lowSpeedLimit=1000 -c http.lowSpeedTime=60" {
		t.Fatalf("budget.config = %q", strings.Join(b.config, " "))
	}
}

func mustReadFile(t *testing.T, path string) []byte {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return b
}
