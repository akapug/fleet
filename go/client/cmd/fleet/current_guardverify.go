package main

// The leak guard's effective chain, read back: what git will run for each commit and push door of a repository, after
// core.hooksPath and the hook files resolve, and whether each is the fleet's sealed native guard bound to this fleet home's
// own guard release. One read-only verdict that the clone (fab work clone) and the installer (fab work install-guard) both
// take as the only meaning of "armed": an installer's exit code is never read as one.
//
// FAIL CLOSED. A read that fails (git, a stat, a file read, the fleet home) is unknown, and unknown is never armed.

import (
	"bufio"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

type guardState string

const (
	guardArmed    guardState = "armed"
	guardNotArmed guardState = "not_armed"
	guardUnknown  guardState = "unknown"
)

// guardHook is one door as git will run it: the file git execs, the clone's own hook it chains to ("" when it is the guard
// itself), and the guard release that hook names.
type guardHook struct {
	Door, Runs, Chained, Release string
}

// guardVerdict is the refusing chain's state; Reason names the first door that decided it (empty when armed).
// NoteState and NoteReason separately report the rail's advisory post-commit readback, when available.
type guardVerdict struct {
	State      guardState
	Reason     string
	Hooks      []guardHook
	NoteState  guardState
	NoteReason string
}

func (v guardVerdict) armed() bool { return v.State == guardArmed }

// guardDoors are the leak profile's refusing doors (post-commit only records a note, so it decides nothing).
var guardDoors = []string{"pre-commit", "pre-merge-commit", "commit-msg", "pre-push"}

// guardRailDoors are the rail profile's refusing native doors (fleetd-gates commitguard install.rs RAIL_RUNGS).
var guardRailDoors = []string{"pre-commit", "pre-merge-commit", "commit-msg", "pre-push"}

const (
	guardDigest  = "# native guard body-sha256: "
	guardManaged = "# fab work managed hook: "
	// guardMark is the native guard's marker line (fleetd-gates commitguard hooks.rs MARK).
	guardMark = "# native leak guard v2 (fleetd)"
	// guardRailMark is the native rail guard's marker line (fleetd-gates commitguard hooks.rs RAIL_MARK).
	guardRailMark = "# native rail guard v1 (fleetd)"
	// guardBin is the tail every armed native_fleetd ends on, under guardReleases/<sha>: the release that wrote the hook.
	guardBin       = "/bin/fleetd"
	guardReleases  = "releases"
	landDoorHeader = "# scripts/land-door-hook: the client half of fleet's land door."
)

// landDoorChains are the land door hook's lines that hand every door to the clone's own hook; without both it is a hook that
// chains to nothing this verifier can name.
var landDoorChains = []string{"[ \"$name\" = pre-push ] || { chain \"$@\"; exit $?; }", "printf '%s' \"$refs\" | chain \"$@\""}

// guardFleetHome is the fleet home whose guard releases a hook may name; a variable so a test plants its own.
var guardFleetHome = func() (string, error) { return envhome.FleetHome() }

func guardNot(why string, hooks []guardHook) guardVerdict {
	return guardVerdict{State: guardNotArmed, Reason: why, Hooks: hooks}
}

func guardUnread(why string, hooks []guardHook) guardVerdict {
	return guardVerdict{State: guardUnknown, Reason: why, Hooks: hooks}
}

// guardGitSelector mirrors the retained installer's _selection policy. Do not accept an armed verdict in an
// environment where Git could redirect a named repository or change the hook configuration for this invocation.
func guardGitSelector(env []string) string {
	for _, entry := range env {
		key, value, ok := strings.Cut(entry, "=")
		if !ok {
			continue
		}
		switch key {
		case "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM":
			if resolved, err := filepath.EvalSymlinks(value); err == nil && resolved == os.DevNull {
				continue
			}
		case "GIT_CONFIG_COUNT":
			if value == "0" {
				continue
			}
		case "GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
			"GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_NAMESPACE":
		default:
			continue
		}
		return key
	}
	return ""
}

// verifyGuardChain reads, and never writes, the effective guard chain of the repository at repo.
func verifyGuardChain(repo string) guardVerdict {
	env := os.Environ()
	if key := guardGitSelector(env); key != "" {
		return guardUnread("ambient Git selector "+key+" makes guard ownership UNKNOWN; remove it for this command", nil)
	}
	gitRead := func(args ...string) (string, error) {
		cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
		cmd.Env = env
		var stderr strings.Builder
		cmd.Stderr = &stderr
		out, err := cmd.Output()
		if err != nil {
			return "", fmt.Errorf("git %s: %v: %s", strings.Join(args, " "), err, strings.TrimSpace(stderr.String()))
		}
		return strings.TrimSpace(string(out)), nil
	}
	hooksDir, err := gitRead("rev-parse", "--path-format=absolute", "--git-path", "hooks")
	if err != nil {
		return guardUnread("the hooks directory git runs is UNKNOWN: "+err.Error(), nil)
	}
	common, err := gitRead("rev-parse", "--path-format=absolute", "--git-common-dir")
	if err != nil {
		return guardUnread("the repository's common dir is UNKNOWN: "+err.Error(), nil)
	}
	home, err := guardFleetHome()
	if err != nil || home == "" {
		return guardUnread(fmt.Sprintf("the fleet home whose guard release a hook must name is UNKNOWN (%v)", err), nil)
	}
	releases, err := filepath.EvalSymlinks(filepath.Join(home, "_global", "artifacts", "fleet"))
	if err != nil {
		return guardUnread("the fleet home's guard releases are UNKNOWN: "+err.Error(), nil)
	}
	profile, err := guardProfile(repo, env)
	if err != nil {
		return guardUnread("the repository's guard profile is UNKNOWN: "+err.Error(), nil)
	}
	doors, mark := guardDoors, guardMark
	if profile == "rail" {
		doors, mark = guardRailDoors, guardRailMark
	}
	own := filepath.Join(common, "hooks")
	verdict := verifyGuardDoors(doors, hooksDir, own, releases, mark)
	if profile == "rail" {
		note := verifyGuardDoors([]string{"post-commit"}, hooksDir, own, releases, mark)
		verdict.NoteState, verdict.NoteReason = note.State, note.Reason
	}
	return verdict
}

func verifyGuardDoors(doors []string, hooksDir, own, releases, mark string) guardVerdict {
	var hooks []guardHook
	for _, door := range doors {
		hook := guardHook{Door: door, Runs: filepath.Join(hooksDir, door)}
		text, state, why := readRunnableHook(hook.Runs)
		if state != guardArmed {
			return guardVerdict{State: state, Reason: door + ": " + why, Hooks: append(hooks, hook)}
		}
		if isLandDoorHook(text) {
			hook.Chained = filepath.Join(own, door)
			if same, err := guardSameFile(hook.Runs, hook.Chained); err != nil || same {
				if err != nil {
					return guardUnread(door+": "+err.Error(), append(hooks, hook))
				}
				return guardNot(door+": the land door hook at "+hook.Runs+" chains to itself, so no guard runs", append(hooks, hook))
			}
			if text, state, why = readRunnableHook(hook.Chained); state != guardArmed {
				return guardVerdict{State: state, Reason: door + " (chained from the land door hook): " + why, Hooks: append(hooks, hook)}
			}
		}
		release, why, unknown := sealedGuard(text, door, releases, mark)
		hook.Release = release
		hooks = append(hooks, hook)
		if why != "" {
			if unknown {
				return guardUnread(door+": "+why, hooks)
			}
			return guardNot(door+": "+why, hooks)
		}
	}
	return guardVerdict{State: guardArmed, Hooks: hooks}
}

func guardProfile(repo string, env []string) (string, error) {
	seen := ""
	for _, key := range []string{"fab.guard.profile", "fleet.guard.profile"} {
		cmd := exec.Command("git", "-C", repo, "config", "--get", key)
		cmd.Env = env
		out, err := cmd.Output()
		var exit *exec.ExitError
		if errors.As(err, &exit) && exit.ExitCode() == 1 && len(out) == 0 {
			continue
		}
		if err != nil {
			return "", fmt.Errorf("git config --get %s: %v", key, err)
		}
		value := strings.TrimSpace(string(out))
		if value != "leak" && value != "rail" {
			return "", fmt.Errorf("%s declares %q, which is neither leak nor rail", key, value)
		}
		if seen != "" && seen != value {
			return "", fmt.Errorf("fab.guard.profile and fleet.guard.profile disagree (%s, %s)", seen, value)
		}
		seen = value
	}
	return seen, nil
}

// readRunnableHook is the text git would run at path: armed (meaning: runnable and read), not_armed when git runs nothing
// there, unknown when the file cannot be read.
func readRunnableHook(path string) (string, guardState, string) {
	info, err := os.Stat(path)
	if errors.Is(err, fs.ErrNotExist) {
		return "", guardNotArmed, "no hook at " + path + ": git runs nothing for it"
	}
	if err != nil {
		return "", guardUnknown, "cannot stat " + path + ": " + err.Error()
	}
	if !info.Mode().IsRegular() {
		return "", guardNotArmed, path + " is not a regular file, so git runs no guard there"
	}
	if info.Mode().Perm()&0o111 == 0 {
		return "", guardNotArmed, path + " is not executable, so git skips it"
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return "", guardUnknown, "cannot read " + path + ": " + err.Error()
	}
	return string(raw), guardArmed, ""
}

func isLandDoorHook(text string) bool {
	head := guardHead(text, 3)
	found := false
	for _, line := range head {
		found = found || line == landDoorHeader
	}
	if !found {
		return false
	}
	for _, line := range landDoorChains {
		if !strings.Contains(text, "\n"+line+"\n") && !strings.HasSuffix(text, "\n"+line) {
			return false
		}
	}
	return true
}

func guardSameFile(a, b string) (bool, error) {
	ia, err := os.Stat(a)
	if err != nil {
		return false, err
	}
	ib, err := os.Stat(b)
	if errors.Is(err, fs.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return os.SameFile(ia, ib), nil
}

// guardHead is the text's first n lines, as Python's splitlines()[:n] reads them for a hook.
func guardHead(text string, n int) []string {
	var head []string
	sc := bufio.NewScanner(strings.NewReader(text))
	sc.Buffer(make([]byte, 64*1024), len(text)+1)
	for len(head) < n && sc.Scan() {
		head = append(head, strings.TrimSuffix(sc.Text(), "\r"))
	}
	return head
}

// sealedGuard is the release a sealed guard for door names, or why it is not one (unknown: a read failed); mark is the
// profile's marker line (guardMark, guardRailMark).
func sealedGuard(text, door, releases, mark string) (release, why string, unknown bool) {
	head := guardHead(text, 8)
	marked, managed := false, false
	for _, line := range head {
		marked = marked || line == mark
		managed = managed || strings.HasPrefix(line, guardManaged+door+" ")
	}
	if !marked || !managed {
		kind := "leak"
		if mark == guardRailMark {
			kind = "rail"
		}
		return "", "not the fleet's native " + kind + " guard for " + door + " (its marker or managed line is missing from its first eight lines)", false
	}
	var body strings.Builder
	var stamps []string
	for _, line := range strings.SplitAfter(text, "\n") {
		if strings.HasPrefix(line, guardDigest) {
			stamps = append(stamps, strings.TrimSpace(line[len(guardDigest):]))
			continue
		}
		body.WriteString(line)
	}
	if len(stamps) != 1 {
		return "", "the guard carries no unambiguous body digest", false
	}
	sum := sha256.Sum256([]byte(body.String()))
	if hex.EncodeToString(sum[:]) != stamps[0] {
		return "", "the guard's body changed or was weakened since it was sealed", false
	}
	var fleetd string
	for _, line := range strings.Split(body.String(), "\n") {
		if v, ok := strings.CutPrefix(line, "native_fleetd="); ok {
			fleetd = guardShellWord(v)
			break
		}
	}
	if fleetd == "" || !filepath.IsAbs(fleetd) {
		return fleetd, "the guard names no absolute native_fleetd", false
	}
	if release, ok := strings.CutSuffix(fleetd, guardBin); !ok || filepath.Base(filepath.Dir(release)) != guardReleases {
		return fleetd, "the guard's fleetd " + fleetd + " is no release's own " + guardReleases + "/<sha>" + guardBin + ", so another release's programs can come under this hook; write it again: fab work install-guard --apply", false
	}
	real, err := filepath.EvalSymlinks(fleetd)
	if errors.Is(err, fs.ErrNotExist) {
		return fleetd, "the guard's fleetd " + fleetd + " is gone, so every commit through it is refused", false
	}
	if err != nil {
		return fleetd, "its guard fleetd " + fleetd + " is UNKNOWN: " + err.Error(), true
	}
	if rel, err := filepath.Rel(releases, real); err != nil || rel == "." || rel == ".." || strings.HasPrefix(rel, "../") {
		return fleetd, "its guard fleetd " + fleetd + " (" + real + ") is not one of this fleet home's (" + releases + ")", false
	}
	if info, err := os.Stat(real); err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0o111 == 0 {
		if err != nil && !errors.Is(err, fs.ErrNotExist) {
			return fleetd, "its guard fleetd " + fleetd + " is UNKNOWN: " + err.Error(), true
		}
		return fleetd, "its guard fleetd " + fleetd + " is not an executable file", false
	}
	return fleetd, "", false
}

// guardShellWord is a hook's assignment value as sh reads a bare or single-quoted word (shlex.quote's two shapes).
func guardShellWord(v string) string {
	v = strings.TrimSpace(v)
	if strings.HasPrefix(v, "'") && strings.HasSuffix(v, "'") && len(v) >= 2 {
		return strings.ReplaceAll(v[1:len(v)-1], "'\"'\"'", "'")
	}
	return v
}
