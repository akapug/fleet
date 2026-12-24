package main

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

type guardFixture struct {
	t                           *testing.T
	repo, home, release, fleetd string
	guard                       string // the fleetd a hook names: the release's own path; fleetd is the installer's, through live
}

func newGuardFixture(t *testing.T) *guardFixture {
	t.Helper()
	base := t.TempDir()
	f := &guardFixture{t: t, repo: filepath.Join(base, "repo"), home: filepath.Join(base, "fleet")}
	estate := filepath.Join(f.home, "_global", "artifacts", "fleet", "runtime")
	f.release = filepath.Join(estate, "releases", "r1")
	f.put(filepath.Join(f.release, "bin", "fleetd"), "#!/bin/sh\n", 0o755)
	if err := os.Symlink("releases/r1", filepath.Join(estate, "live")); err != nil {
		t.Fatal(err)
	}
	f.fleetd, f.guard = filepath.Join(estate, "live", "bin", "fleetd"), filepath.Join(f.release, "bin", "fleetd")
	cmd := exec.Command("git", "init", "-q", f.repo)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git init: %v %s", err, out)
	}
	home := f.home
	old := guardFleetHome
	guardFleetHome = func() (string, error) { return home, nil }
	t.Cleanup(func() { guardFleetHome = old })
	t.Setenv("GIT_CONFIG_GLOBAL", "/dev/null")
	return f
}

func (f *guardFixture) put(path, text string, mode os.FileMode) {
	f.t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		f.t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(text), mode); err != nil {
		f.t.Fatal(err)
	}
	if err := os.Chmod(path, mode); err != nil {
		f.t.Fatal(err)
	}
}

// sealed is fleetd-gates commitguard hooks.rs seal over a guard body for door naming fleetd.
func sealed(door, fleetd, rest string) string {
	text := "#!/bin/sh\n" + guardManaged + door + " leak-profile native v1\n" + guardMark + "\nnative_fleetd=" + fleetd + "\n" + rest
	sum := sha256.Sum256([]byte(text))
	return strings.Replace(text, "\n", "\n"+guardDigest+hex.EncodeToString(sum[:])+"\n", 1)
}

func (f *guardFixture) arm(dir, fleetd string) {
	for _, door := range guardDoors {
		f.put(filepath.Join(dir, door), sealed(door, fleetd, "\"$native_fleetd\" commit-guard rungs\n"), 0o755)
	}
}

// sealedRail is hooks.rs seal over a rail guard body for door naming fleetd.
func sealedRail(door, fleetd, rest string) string {
	text := "#!/bin/sh\n" + guardManaged + door + " rail-profile native v1\n" + guardRailMark + "\nnative_fleetd=" + fleetd + "\n" + rest
	sum := sha256.Sum256([]byte(text))
	return strings.Replace(text, "\n", "\n"+guardDigest+hex.EncodeToString(sum[:])+"\n", 1)
}

// armRail is fleetd's rail conversion as the reader sees it: the rail declaration and the sealed rail doors.
func (f *guardFixture) armRail(dir, fleetd string) {
	f.t.Helper()
	cmd := exec.Command("git", "-C", f.repo, "config", "--local", "fab.guard.profile", "rail")
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		f.t.Fatalf("git config: %v %s", err, out)
	}
	// Keep the fixture independent of the list under test.
	for _, door := range []string{"pre-commit", "pre-merge-commit", "commit-msg", "pre-push", "post-commit"} {
		f.put(filepath.Join(dir, door), sealedRail(door, fleetd, "\"$native_fleetd\" commit-guard rungs\n"), 0o755)
	}
}

func (f *guardFixture) own() string { return filepath.Join(f.repo, ".git", "hooks") }

func wantGuard(t *testing.T, got guardVerdict, state guardState, reason string) {
	t.Helper()
	if got.State != state || !strings.Contains(got.Reason, reason) {
		t.Fatalf("verdict %s (%q), want %s containing %q", got.State, got.Reason, state, reason)
	}
}

func TestGuardChainArmedOnlyWhenEveryDoorIsTheSealedFleetGuard(t *testing.T) {
	f := newGuardFixture(t)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "pre-commit: no hook at")
	f.arm(f.own(), f.guard)
	got := verifyGuardChain(f.repo)
	wantGuard(t, got, guardArmed, "")
	if !got.armed() || len(got.Hooks) != len(guardDoors) || got.Hooks[3].Release != f.guard {
		t.Fatalf("hooks %+v", got.Hooks)
	}
	// One door short is not armed, whichever it is.
	if err := os.Remove(filepath.Join(f.own(), "commit-msg")); err != nil {
		t.Fatal(err)
	}
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "commit-msg: no hook at")
}

func TestGuardChainRefusesAnEditedOrForeignHook(t *testing.T) {
	f := newGuardFixture(t)
	f.arm(f.own(), f.guard)
	pre := filepath.Join(f.own(), "pre-commit")
	raw, _ := os.ReadFile(pre)
	f.put(pre, strings.Replace(string(raw), "commit-guard rungs", "--version", 1), 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "pre-commit: the guard's body changed")
	f.put(pre, "#!/bin/sh\nexit 0\n", 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "not the fleet's native leak guard for pre-commit")
	// A sealed guard of another door in this door's place is not this door's guard.
	f.put(pre, sealed("pre-push", f.guard, ""), 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "not the fleet's native leak guard for pre-commit")
	prior := "#!/bin/sh\n" + guardManaged + "pre-commit leak-profile v15\n# native leak guard v1\nnative_release=" + f.release + "\n"
	f.put(pre, prior, 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "not the fleet's native leak guard for pre-commit")
	f.put(pre, sealed("pre-commit", f.guard, ""), 0o644)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "is not executable")
}

func TestGuardChainTrustsOnlyAReleaseOfThisFleetHome(t *testing.T) {
	f := newGuardFixture(t)
	elsewhere := filepath.Join(filepath.Dir(f.home), "other", "releases", "r1", "bin", "fleetd")
	f.put(elsewhere, "#!/bin/sh\n", 0o755)
	f.arm(f.own(), elsewhere)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "is not one of this fleet home's")
	f.arm(f.own(), f.fleetd)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "is no release's own releases/<sha>/bin/fleetd")
	f.arm(f.own(), filepath.Join(f.home, "_global", "artifacts", "fleet", "runtime", "releases", "gone", "bin", "fleetd"))
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "is gone")
	f.arm(f.own(), f.guard)
	if err := os.Chmod(filepath.Join(f.release, "bin", "fleetd"), 0o644); err != nil {
		t.Fatal(err)
	}
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "is not an executable file")
}

func TestGuardChainFollowsCoreHooksPathAndTheLandDoorChain(t *testing.T) {
	f := newGuardFixture(t)
	door := filepath.Join(filepath.Dir(f.repo), "door-hooks")
	cmd := exec.Command("git", "-C", f.repo, "config", "core.hooksPath", door)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v %s", err, out)
	}
	f.arm(f.own(), f.guard)
	// The guard in the repository's own hooks is not what git runs while core.hooksPath names an empty directory.
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "pre-commit: no hook at "+door)
	landDoor := "#!/bin/sh\n" + landDoorHeader + "\nchain() { :; }\n" + landDoorChains[0] + "\nrefs=x\n" + landDoorChains[1] + "\n"
	for _, name := range guardDoors {
		f.put(filepath.Join(door, name), landDoor, 0o755)
	}
	got := verifyGuardChain(f.repo)
	wantGuard(t, got, guardArmed, "")
	if got.Hooks[0].Runs != filepath.Join(door, "pre-commit") || got.Hooks[0].Chained != filepath.Join(f.own(), "pre-commit") {
		t.Fatalf("chain %+v", got.Hooks[0])
	}
	if err := os.Remove(filepath.Join(f.own(), "pre-push")); err != nil {
		t.Fatal(err)
	}
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "pre-push (chained from the land door hook): no hook at")
	// A hook in core.hooksPath that is neither the guard nor the land door's chain is what git runs, and it is not armed.
	f.put(filepath.Join(door, "pre-commit"), "#!/bin/sh\nexit 0\n", 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "not the fleet's native leak guard for pre-commit")
}

func TestGuardChainFollowsTheTrackedHooksChain(t *testing.T) {
	f := newGuardFixture(t)
	tracked := filepath.Join(f.repo, ".githooks")
	venue := filepath.Join(f.repo, ".git", guardChainedVenue)
	chain := func(door string) string {
		return "#!/bin/sh\ncommon=\"$(git rev-parse --path-format=absolute --git-common-dir)\"\nfab_chain=\"$common/" + guardChainedVenue + "/" + door + "\"\nif [ -x \"$fab_chain\" ]; then \"$fab_chain\" \"$@\" || exit $?; fi\nexit 0\n"
	}
	for _, door := range guardDoors {
		f.put(filepath.Join(tracked, door), chain(door), 0o755)
	}
	cmd := exec.Command("git", "-C", f.repo, "config", "core.hooksPath", tracked)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v %s", err, out)
	}
	// Every door's chain names the venue, and the venue holds nothing: no guard runs.
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "its chain reaches no runnable guard file")
	f.arm(venue, f.guard)
	got := verifyGuardChain(f.repo)
	wantGuard(t, got, guardArmed, "")
	if got.Hooks[0].Chained != filepath.Join(venue, "pre-commit") || got.Hooks[0].Release != f.guard {
		t.Fatalf("chain %+v", got.Hooks[0])
	}
	// A chained file that is not the sealed guard is not armed, and the reason names the file the chain reached.
	f.put(filepath.Join(venue, "pre-commit"), "#!/bin/sh\nexit 0\n", 0o755)
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "pre-commit (chained to "+guardChainedVenue+"/pre-commit): not the fleet's native leak guard")
	// A chain whose first venue file cannot run falls back to the next one the hook names, as `[ -x ] ||` does.
	legacy := "#!/bin/sh\ncommon=\"$(git rev-parse --path-format=absolute --git-common-dir)\"\nhook=\"$common/hooks/pre-commit\"\n[ -x \"$hook\" ] || hook=\"$common/" + guardChainedVenue + "/pre-commit\"\nif [ -x \"$hook\" ]; then \"$hook\" \"$@\" || exit $?; fi\nexit 0\n"
	f.put(filepath.Join(tracked, "pre-commit"), legacy, 0o755)
	f.arm(f.own(), f.guard)
	got = verifyGuardChain(f.repo)
	wantGuard(t, got, guardArmed, "")
	// The legacy venue first: the mirrored guard there is the one the chain runs.
	if got.Hooks[0].Chained != filepath.Join(f.own(), "pre-commit") {
		t.Fatalf("chain %+v", got.Hooks[0])
	}
	// A chain that names only a missing venue reaches no guard.
	f.put(filepath.Join(tracked, "pre-commit"), chain("pre-commit"), 0o755)
	if err := os.Remove(filepath.Join(venue, "pre-commit")); err != nil {
		t.Fatal(err)
	}
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "pre-commit: its chain reaches no runnable guard file")
}

// The chain script a tracked hooks directory links its doors to (scripts/githooks/chain) names the venue with the
// hook's own name — `name=$(basename "$0")`, `hook="$common/fab-hooks/$name"` — so the read-back resolves the door the
// same way: the file git runs is the chain, and the guard is the venue file named for it.
func TestGuardChainFollowsANameResolvingChainScript(t *testing.T) {
	f := newGuardFixture(t)
	tracked := filepath.Join(f.repo, ".githooks")
	venue := filepath.Join(f.repo, ".git", guardChainedVenue)
	dispatcher := "#!/bin/sh\nname=$(basename \"$0\")\ncommon=$(git rev-parse --path-format=absolute --git-common-dir) || exit 1\nhook=\"$common/" + guardChainedVenue + "/$name\"\n[ -x \"$hook\" ] || hook=\"$common/hooks/$name\"\nif [ ! -x \"$hook\" ]; then exit 0; fi\nexec \"$hook\" \"$@\"\n"
	f.put(filepath.Join(tracked, "chain"), dispatcher, 0o755)
	for _, door := range guardDoors {
		if err := os.Symlink("chain", filepath.Join(tracked, door)); err != nil {
			t.Fatal(err)
		}
	}
	cmd := exec.Command("git", "-C", f.repo, "config", "core.hooksPath", tracked)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%v %s", err, out)
	}
	wantGuard(t, verifyGuardChain(f.repo), guardNotArmed, "its chain reaches no runnable guard file")
	f.arm(venue, f.guard)
	wantGuard(t, verifyGuardChain(f.repo), guardArmed, "")
}

func TestGuardChainUnknownIsNeverArmed(t *testing.T) {
	f := newGuardFixture(t)
	f.arm(f.own(), f.guard)
	guardFleetHome = func() (string, error) { return "", errors.New("no fleet home") }
	got := verifyGuardChain(f.repo)
	wantGuard(t, got, guardUnknown, "fleet home")
	if got.armed() {
		t.Fatal("unknown read as armed")
	}
	wantGuard(t, verifyGuardChain(filepath.Join(f.repo, "absent")), guardUnknown, "hooks directory git runs is UNKNOWN")
	if os.Geteuid() != 0 {
		guardFleetHome = func() (string, error) { return f.home, nil }
		pre := filepath.Join(f.own(), "pre-commit")
		if err := os.Chmod(pre, 0o311); err != nil {
			t.Fatal(err)
		}
		wantGuard(t, verifyGuardChain(f.repo), guardUnknown, "cannot read")
	}
}

// No other checkout or runnable hook is needed: repository selection must fail before any Git read.
func TestVerifyGuardRefusesAmbientGitSelection(t *testing.T) {
	t.Setenv("GIT_DIR", "")
	got := verifyGuardChain(t.TempDir())
	if got.State != guardUnknown || len(got.Hooks) != 0 || !strings.Contains(got.Reason, "ambient Git selector") {
		t.Fatalf("ambient selection did not refuse guard readback: %+v", got)
	}
}

func TestGuardGitSelectorKeepsSafeIsolation(t *testing.T) {
	env := []string{"GIT_CONFIG_COUNT=0", "GIT_CONFIG_GLOBAL=" + os.DevNull, "GIT_CONFIG_SYSTEM=" + os.DevNull}
	if got := guardGitSelector(env); got != "" {
		t.Fatalf("safe isolation refused: %s", got)
	}
	if got := guardGitSelector(append(env, "GIT_CONFIG_COUNT=1")); got != "GIT_CONFIG_COUNT" {
		t.Fatalf("config override not refused: %q", got)
	}
}
