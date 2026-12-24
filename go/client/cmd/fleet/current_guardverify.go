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
	"sort"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

type guardState string

const (
	guardArmed    guardState = "armed"
	guardNotArmed guardState = "not_armed"
	guardUnknown  guardState = "unknown"
)

// guardHook is one door as git will run it: the file git execs, the first file its chain delegates to ("" when it is the
// guard itself), and the guard release that hook names.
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
	// guardChainedVenue is the directory under the common dir a repository that owns its hooks chains the guard at
	// (fleetd-gates commitguard install.rs CHAINED_VENUE, hookchain.py VENUE): <common>/fab-hooks.
	guardChainedVenue = "fab-hooks"
	// guardChainHops bounds the files one door's chain may pass through: real chains are one hop (the tracked hook to
	// the venue guard), and a circle or a longer delegation is not a guard this verifier can name.
	guardChainHops = 8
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
	verdict := verifyGuardDoors(doors, hooksDir, common, releases, mark)
	if profile == "rail" {
		note := verifyGuardDoors([]string{"post-commit"}, hooksDir, common, releases, mark)
		verdict.NoteState, verdict.NoteReason = note.State, note.Reason
	}
	return verdict
}

func verifyGuardDoors(doors []string, hooksDir, common, releases, mark string) guardVerdict {
	own := filepath.Join(common, "hooks")
	chained := filepath.Join(common, guardChainedVenue)
	var hooks []guardHook
	for _, door := range doors {
		hook := guardHook{Door: door, Runs: filepath.Join(hooksDir, door)}
		text, state, why := readRunnableHook(hook.Runs)
		if state != guardArmed {
			return guardVerdict{State: state, Reason: door + ": " + why, Hooks: append(hooks, hook)}
		}
		// THE CHAIN is followed to the file git ends on. The land door hook hands the door to the clone's own
		// <common>/hooks/<door>; a hook that owns its doors chains the guard where the install wrote it —
		// <common>/fab-hooks/<door>, or the legacy <common>/hooks/<door> a chain still reads first. Each hop must reach
		// a different runnable file, and the file the chain first reaches that runs is the one sealedGuard judges.
		via, current := "", hook.Runs
		for hops := 0; ; hops++ {
			if hops == guardChainHops {
				return guardNot(door+via+": its chain does not end within "+strconv.Itoa(guardChainHops)+" hops", append(hooks, hook))
			}
			var next, hopVia, self string
			if isLandDoorHook(text) {
				next = filepath.Join(own, door)
				hopVia = " (chained from the land door hook)"
				self = ": the land door hook at " + current + " chains to itself, so no guard runs"
			} else {
				release, sealedWhy, sealedUnknown := sealedGuard(text, door, releases, mark)
				if sealedWhy == "" {
					hook.Release = release
					break
				}
				target, dead, err := guardChainTarget(text, door, own, chained, current)
				if err != nil {
					return guardUnread(door+via+": "+err.Error(), append(hooks, hook))
				}
				if target != "" {
					next = target
					hopVia = " (chained to " + filepath.Base(filepath.Dir(next)) + "/" + door + ")"
					self = ": the hook at " + current + " chains to itself, so no guard runs"
				} else if dead != "" {
					return guardNot(door+via+": "+dead, append(hooks, hook))
				} else {
					hook.Release = release
					hooks = append(hooks, hook)
					if sealedUnknown {
						return guardUnread(door+via+": "+sealedWhy, hooks)
					}
					return guardNot(door+via+": "+sealedWhy, hooks)
				}
			}
			same, err := guardSameFile(current, next)
			if err != nil {
				return guardUnread(door+via+": "+err.Error(), append(hooks, hook))
			}
			if same {
				return guardNot(door+via+self, append(hooks, hook))
			}
			if hook.Chained == "" {
				hook.Chained = next
			}
			text, state, why = readRunnableHook(next)
			if state != guardArmed {
				return guardVerdict{State: state, Reason: door + via + hopVia + ": " + why, Hooks: append(hooks, hook)}
			}
			via += hopVia
			current = next
		}
		hooks = append(hooks, hook)
	}
	return guardVerdict{State: guardArmed, Hooks: hooks}
}

// guardChainTarget is the venue file a hook's chain lines run for door: the first, in the order the hook names them,
// that exists and carries an execute bit — the `[ -x "$hook" ] ||` fallback's winner (hookchain.py, install.rs
// chains). dead names why when the hook names venues for door but none of them can run; both "" when the hook chains
// nothing this verifier can name, so the caller reports the file's own sealedGuard reason.
func guardChainTarget(text, door, own, chained, current string) (target, dead string, err error) {
	cands := guardChainCandidates(text, door, own, chained)
	others := false
	for _, cand := range cands {
		same, serr := guardSameFile(current, cand)
		if serr != nil {
			return "", "", serr
		}
		if same {
			continue
		}
		others = true
		info, statErr := os.Stat(cand)
		if statErr != nil || info.Mode().Perm()&0o111 == 0 {
			continue
		}
		return cand, "", nil
	}
	if !others {
		return "", "", nil
	}
	return "", "its chain reaches no runnable guard file", nil
}

// guardChainCandidates are the venue files a hook's code lines name for door, in the order the hook names them:
// <own>/<door> (the legacy <common>/hooks venue) and <chained>/<door> (<common>/fab-hooks). A comment names nothing
// (hookchain.chains); a venue tail that is a shell word ($name, $(basename "$0")) is this door's own file when the
// hook derives its name from $0 (scripts/githooks/chain).
func guardChainCandidates(text, door, own, chained string) []string {
	dynamic := strings.Contains(text, "$0") && strings.Contains(text, "basename")
	type mention struct {
		line int
		pos  int
		path string
	}
	var ms []mention
	for ln, line := range strings.Split(text, "\n") {
		t := strings.TrimLeft(line, " \t\r")
		if t == "" || strings.HasPrefix(t, "#") {
			continue
		}
		for i := 0; ; {
			j := strings.Index(line[i:], "/"+guardChainedVenue+"/")
			if j < 0 {
				break
			}
			pos := i + j
			if p, ok := guardChainTail(line[pos+len("/"+guardChainedVenue+"/"):], door, chained, dynamic); ok {
				ms = append(ms, mention{ln, pos, p})
			}
			i = pos + 1
		}
		for i := 0; ; {
			j := strings.Index(line[i:], "hooks/")
			if j < 0 {
				break
			}
			pos := i + j
			// "hooks/" is a venue only as a path segment: the byte before it is no word byte and no "-", so
			// "fab-hooks/" and "myhooks/" do not count (install.rs legacy_venue_at).
			if pos == 0 || !guardWordByte(line[pos-1]) && line[pos-1] != '-' {
				if p, ok := guardChainTail(line[pos+len("hooks/"):], door, own, dynamic); ok {
					ms = append(ms, mention{ln, pos, p})
				}
			}
			i = pos + 1
		}
	}
	sort.SliceStable(ms, func(i, j int) bool {
		return ms[i].line < ms[j].line || ms[i].line == ms[j].line && ms[i].pos < ms[j].pos
	})
	var cands []string
	seen := map[string]bool{}
	for _, m := range ms {
		if !seen[m.path] {
			seen[m.path] = true
			cands = append(cands, m.path)
		}
	}
	return cands
}

// guardChainTail is the venue file a chain line's tail names for door: the literal door with a word boundary after it
// (hookchain.chains' \b — "-" ends a word too), or, when the hook derives its name from $0, the shell word standing
// for it.
func guardChainTail(tail, door, dir string, dynamic bool) (string, bool) {
	if strings.HasPrefix(tail, door) && (len(tail) == len(door) || !guardWordByte(tail[len(door)])) {
		return filepath.Join(dir, door), true
	}
	if dynamic && strings.HasPrefix(strings.TrimLeft(tail, "\"'"), "$") {
		return filepath.Join(dir, door), true
	}
	return "", false
}

// guardWordByte is a byte a shell word continues on, the set hookchain.chains' \b and install.rs's venue search exclude.
func guardWordByte(c byte) bool {
	return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '_'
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
