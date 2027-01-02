package main

import (
	"bytes"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

// installGuardFixture is a guard fixture whose fleet home's live fleetd is the installer, with its run stood in for.
func installGuardFixture(t *testing.T, install func(argv []string, out io.Writer) int) (*guardFixture, *[][]string) {
	f := newGuardFixture(t)
	calls := &[][]string{}
	oldRun := guardInstallRun
	guardInstallRun = func(argv []string, out, errw io.Writer) int { *calls = append(*calls, argv); return install(argv, out) }
	t.Cleanup(func() { guardInstallRun = oldRun })
	return f, calls
}

func runInstallGuard(argv ...string) (int, string, string) {
	var out, errw bytes.Buffer
	rc := installGuard(argv, &out, &errw)
	return rc, out.String(), errw.String()
}

func TestInstallGuardDryRunAsksTheLiveFleetdAndReadsTheChainBack(t *testing.T) {
	f, calls := installGuardFixture(t, func([]string, io.Writer) int { return 0 })
	rc, out, errw := runInstallGuard("--repo", f.repo)
	want := []string{f.fleetd, "commit-guard", "install", "--repo", f.repo}
	if rc != 0 || !strings.Contains(out, "NOT ARMED: pre-commit: no hook at") || len(*calls) != 1 || !reflect.DeepEqual((*calls)[0], want) {
		t.Fatalf("rc %d out %s err %s calls %v", rc, out, errw, *calls)
	}
	f.arm(f.own(), f.guard)
	if rc, out, _ = runInstallGuard("--repo", f.repo); rc != 0 || !strings.Contains(out, ": armed (") {
		t.Fatalf("armed dry run: rc %d %s", rc, out)
	}
}

// The installer is the fleet home's live fleetd, and armed is the chain read back, never its exit code.
func TestInstallGuardApplyRunsTheLiveFleetdAndReadsArmedBack(t *testing.T) {
	var f *guardFixture
	writes := true
	f, calls := installGuardFixture(t, func([]string, io.Writer) int {
		if writes {
			f.arm(f.own(), f.guard)
		}
		return 3
	})
	rc, out, errw := runInstallGuard("--apply", "--repo", f.repo)
	want := []string{f.fleetd, "commit-guard", "install", "--repo", f.repo, "--apply"}
	if len(*calls) != 1 || !reflect.DeepEqual((*calls)[0], want) {
		t.Fatalf("installer argv %v, want %v", *calls, want)
	}
	if rc != 0 || !strings.Contains(out, "armed") || !strings.Contains(errw, "installer exited 3") {
		t.Fatalf("an installer exit is not the verdict: rc %d out %s err %s", rc, out, errw)
	}
	// A profile the caller named that the installer refused is a failed call, named, even over an armed chain.
	rc, out, errw = runInstallGuard("--apply", "--repo", f.repo, "--profile", "leak")
	want = []string{f.fleetd, "commit-guard", "install", "--repo", f.repo, "--apply", "--profile", "leak"}
	if len(*calls) != 2 || !reflect.DeepEqual((*calls)[1], want) {
		t.Fatalf("installer argv %v, want %v", *calls, want)
	}
	if rc != 1 || !strings.Contains(out, ": still armed as before this call (") || !strings.Contains(errw, "the leak profile was REFUSED by the guard installer (exit 3)") {
		t.Fatalf("a refused profile: rc %d out %s err %s", rc, out, errw)
	}
	other := filepath.Join(filepath.Dir(f.repo), "other")
	writes = false
	os.MkdirAll(other, 0o755)
	gitInitAt(t, other)
	rc, _, errw = runInstallGuard("--apply", "--repo", other)
	if rc != 1 || !strings.Contains(errw, "NOT_ARMED after the install: pre-commit: no hook at") {
		t.Fatalf("an unarmed chain after the install: rc %d %s", rc, errw)
	}
}

// The sweep asks fleetd once for its repositories (--list) and once to plan or write them all, then reads each back.
func TestInstallGuardSweepIsOneFleetdPassReadBackPerRepository(t *testing.T) {
	var f *guardFixture
	f, calls := installGuardFixture(t, func(argv []string, out io.Writer) int {
		if argv[3] == "--list" {
			io.WriteString(out, f.repo+"\n")
		}
		return 0
	})
	rc, out, errw := runInstallGuard("--registered", "--repos-from", "/list")
	want := [][]string{
		{f.fleetd, "commit-guard", "install", "--list", "--registered", "--repos-from", "/list"},
		{f.fleetd, "commit-guard", "install", "--registered", "--repos-from", "/list"},
	}
	if rc != 0 || !reflect.DeepEqual(*calls, want) || !strings.Contains(out, f.repo+": NOT ARMED") {
		t.Fatalf("rc %d calls %v out %s err %s", rc, *calls, out, errw)
	}
}

func gitInitAt(t *testing.T, dir string) {
	t.Helper()
	if out, err := exec.Command("git", "init", "-q", dir).CombinedOutput(); err != nil {
		t.Fatalf("git init: %v %s", err, out)
	}
}

func TestInstallGuardRefusesByNameAndFailsClosed(t *testing.T) {
	f, calls := installGuardFixture(t, func([]string, io.Writer) int { return 0 })
	for _, argv := range [][]string{{"--restore", "--repo", f.repo}, {"--bogus"}, {"--profile", "leak"}, {"--profile", "rail"}, {"--apply", "--profile", "loose"}} {
		if rc, _, errw := runInstallGuard(argv...); rc != 2 || errw == "" {
			t.Errorf("%v: rc %d %s", argv, rc, errw)
		}
	}
	os.Remove(filepath.Join(f.release, "bin", "fleetd"))
	rc, _, errw := runInstallGuard("--apply", "--repo", f.repo)
	if rc != 1 || !strings.Contains(errw, "UNKNOWN, nothing written") || len(*calls) != 0 {
		t.Fatalf("no live fleetd: rc %d %s calls %v", rc, errw, *calls)
	}
}

// A rail passes through to fleetd's rail conversion, and the rail it writes (fab.guard.profile=rail, the sealed rail doors) is
// read back armed by its own doors; the leak guard's doors in a rail repository are not.
func TestInstallGuardRailPassesThroughAndReadsTheRailBackArmed(t *testing.T) {
	var f *guardFixture
	refused := false
	f, calls := installGuardFixture(t, func([]string, io.Writer) int {
		if refused {
			return 1
		}
		f.armRail(f.own(), f.guard)
		return 0
	})
	rc, out, errw := runInstallGuard("--apply", "--repo", f.repo, "--profile", "rail")
	want := []string{f.fleetd, "commit-guard", "install", "--repo", f.repo, "--apply", "--profile", "rail"}
	if len(*calls) != 1 || !reflect.DeepEqual((*calls)[0], want) {
		t.Fatalf("installer argv %v, want %v", *calls, want)
	}
	if rc != 0 || !strings.Contains(out, ": armed (pre-commit, pre-merge-commit, commit-msg, pre-push, guard ") ||
		!strings.Contains(out, "advisory post-commit hook verified") || errw != "" {
		t.Fatalf("a converted rail reads armed with a verified note hook: rc %d out %s err %s", rc, out, errw)
	}
	// fleetd refusing the rail conversion fails the call and names the profile, though the rail armed before still reads armed.
	refused = true
	rc, out, errw = runInstallGuard("--apply", "--repo", f.repo, "--profile", "rail")
	if rc != 1 || !strings.Contains(out, ": still armed as before this call (") || !strings.Contains(errw, "the rail profile was REFUSED by the guard installer (exit 1)") {
		t.Fatalf("a refused rail: rc %d out %s err %s", rc, out, errw)
	}
	f.arm(f.own(), f.guard)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "not the fleet's native rail guard for pre-commit")
}

func TestInstallGuardRailReportsRefusingAndAdvisoryDoorsSeparately(t *testing.T) {
	f, _ := installGuardFixture(t, func([]string, io.Writer) int { return 0 })
	f.armRail(f.own(), f.guard)
	msg := filepath.Join(f.own(), "commit-msg")
	if err := os.Remove(msg); err != nil {
		t.Fatal(err)
	}
	rc, out, errw := runInstallGuard("--apply", "--repo", f.repo, "--profile", "rail")
	if rc != 1 || strings.Contains(out, ": armed (") || !strings.Contains(errw, "NOT_ARMED after the install: commit-msg: no hook at") {
		t.Fatalf("missing refusing door: rc %d out %s err %s", rc, out, errw)
	}

	f.put(msg, sealedRail("commit-msg", f.guard, "exit 0\n")+"# changed since sealing\n", 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "commit-msg: the guard's body changed")
	f.armRail(f.own(), f.guard)
	if err := os.Remove(filepath.Join(f.own(), "post-commit")); err != nil {
		t.Fatal(err)
	}
	rc, out, errw = runInstallGuard("--apply", "--repo", f.repo, "--profile", "rail")
	if rc != 0 || !strings.Contains(out, ": armed (pre-commit, pre-merge-commit, commit-msg, pre-push, guard ") ||
		strings.Contains(out, "advisory post-commit hook verified") || !strings.Contains(errw, "advisory post-commit hook not verified: post-commit: no hook at") {
		t.Fatalf("missing advisory door must warn, not refuse: rc %d out %s err %s", rc, out, errw)
	}
}

func TestInstallGuardApplyReadsAChainedGuardBackArmed(t *testing.T) {
	var f *guardFixture
	f, _ = installGuardFixture(t, func([]string, io.Writer) int {
		f.arm(filepath.Join(f.repo, ".git", guardChainedVenue), f.guard)
		return 0
	})
	tracked := filepath.Join(f.repo, ".githooks")
	for _, door := range guardDoors {
		f.put(filepath.Join(tracked, door), "#!/bin/sh\ncommon=\"$(git rev-parse --path-format=absolute --git-common-dir)\"\nfab_chain=\"$common/"+guardChainedVenue+"/"+door+"\"\nif [ -x \"$fab_chain\" ]; then \"$fab_chain\" \"$@\" || exit $?; fi\nexit 0\n", 0o755)
	}
	cmd := exec.Command("git", "-C", f.repo, "config", "core.hooksPath", tracked)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v %s", err, out)
	}
	rc, out, errw := runInstallGuard("--apply", "--repo", f.repo)
	if rc != 0 || !strings.Contains(out, ": armed (") || strings.Contains(errw, "NOT_ARMED after the install") || errw != "" {
		t.Fatalf("a chained armed guard: rc %d out %s err %s", rc, out, errw)
	}
}

// --downgrade-push-tests is fleetd's own named drop (install.rs): the word passes through verbatim on a dry run and an
// apply, so a leak chain whose kept pre-push still runs push-tests can be armed by name; the dropped hook's preimage and
// the downgrade log are fleetd's, never this client's.
func TestInstallGuardDowngradePushTestsPassesThrough(t *testing.T) {
	f, calls := installGuardFixture(t, func([]string, io.Writer) int { return 0 })
	rc, _, errw := runInstallGuard("--repo", f.repo, "--downgrade-push-tests")
	want := []string{f.fleetd, "commit-guard", "install", "--repo", f.repo, "--downgrade-push-tests"}
	if rc != 0 || len(*calls) != 1 || !reflect.DeepEqual((*calls)[0], want) {
		t.Fatalf("dry run argv %v, want %v (rc %d %s)", *calls, want, rc, errw)
	}
	rc, _, errw = runInstallGuard("--apply", "--repo", f.repo, "--profile", "leak", "--downgrade-push-tests")
	want = []string{f.fleetd, "commit-guard", "install", "--repo", f.repo, "--apply", "--profile", "leak", "--downgrade-push-tests"}
	if rc != 1 || len(*calls) != 2 || !reflect.DeepEqual((*calls)[1], want) {
		t.Fatalf("apply argv %v, want %v (rc %d %s)", *calls, want, rc, errw)
	}
}
