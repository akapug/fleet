package main

// fleet land's reads, served here: the help ask, answered with no Python, and the two ledger reads that write nothing, `report` (the land run record, land_runs.jsonl) and `trains` (the
// land train station's ledger, trains.jsonl, and its open window). Ported from land/lander.py (_main, _usage, report,
// _print_report, show_trains, _show_open_train, trunk_of, _push_target_url, project_root, _announce_exit),
// land/pushhook/landmerge.py (trunk_destination, trunk_remote, declared_trunk, and fleetd/workread_landed.py's declaration),
// land/pushhook/git.py base_branch, land/reads.py (rows_of, state_dir, train_root), fleetd/gitident.py (project_identity,
// repo_state_dir), land/stationlock.py (folder) and land/pushtrain.py Station.trains, so a read of either ledger runs no
// Python (the Rust-sole switch's live replay counted 34 such calls in 8 shapes as Python on the hub, 12-02). The output is
// the Python reader's, byte for byte: tests/land/test_land_read_native.py holds every shape against land/lander.py on one
// fixture estate.
//
// Every other argv is land/lander.py's, exec'd with it whole (landNativeRead): the land and every spelling that writes,
// `fab land`'s fabd forms, gen 1's folded spellings, a subverb the lander does not know and every usage refusal. This file
// takes only the argv it serves and refuses nothing; no native failure falls back to Python.

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unicode"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/pyval"
)

// land/lander.py's exit codes (RC_OK, RC_REFUSED, RC_USAGE).
const (
	landOK      = 0
	landRefused = 1
	landUsageRC = 2
)

// landUsageText is land/lander.py USAGE, every %s the spelling.
const landUsageText = "usage: %s [--apply] [--fix] [--via-fabd] [--past-jam ROW]... [--json] [--repo DIR]\n" +
	"       %s report [--json] [--repo DIR]\n" +
	"       %s revert SHA --because TEXT [--apply] [--json] [--repo DIR]\n" +
	"       %s batch TIP|PATCH TIP|PATCH... [--apply] [--json] [--repo DIR]\n" +
	"       %s check [--all] [--json] [--repo DIR]\n" +
	"       %s on-main TIP --commit SHA --files A,B [--because TEXT] [--withdraw] [--json] [--repo DIR]\n" +
	"       %s trains [--last N] [--json] [--repo DIR]\n" +
	"       %s withdraw TIP --because TEXT [--json] [--repo DIR]\n" +
	"Merges main into the lane, pushes through the hook's push-tests rung, which holds a land redder than main, and fast-forwards the shared checkout. No read gates it; the lane's read comes after the land. Past the red-minutes cap (land.red_minutes_cap_per_day), it halts ordinary lands only for an owned open keeper episode without its witnessed main-cure exception; --fix is the cure path. Without --apply it stops before the push. `revert SHA` undoes one landed commit (SHA must be on the trunk), pushes the plain revert and records it; never a force push. --via-fabd delegates to the configured fabd LAND job, testing and advancing its composed candidate. `batch` lands several READY tips (lane, branch or sha) or patch files as ONE change: composed on main's tip as one land train, one push-tests rung on the union, a member the rung's failure names dropped and named, each member's commits kept; no worktree is needed. `check` names every land guard this lane's tip would trip, in each guard's own words with its cure, and the guards it did not run with why; it writes nothing and never refuses. `on-main TIP` states, with evidence, that a delivered conflict's lane content is already on main by another path (the commit that carries it and the files); it lands nothing, and `--withdraw` reopens the duty when a later finding shows the evidence was wrong. `trains` shows the newest land train records of this trunk's station (who drove, each train's lanes, head, outcome and rung jobs, each member's outcome: landed, refused with its failing tests, dropped or requeued with why); it writes nothing. `withdraw TIP` takes a queued ticket (a land still waiting, or one whose process was stopped) out of the land train's queue so no train carries it, with a ledger record of who and why; a ticket already riding a train is refused, and `revert` is the cure if it lands."

// landFabUsage is land/lander.py FAB_USAGE, `fab land`'s own page.
const landFabUsage = "usage: fab land [--apply] [--fix] [--via-fabd] [--past-jam ROW]... [--json] [--repo DIR]   (this checkout's lane, as `fleet land`)\n" +
	"       fab land report [--json] [--repo DIR]\n" +
	"       fab land revert SHA --because TEXT [--apply] [--json] [--repo DIR]\n" +
	"       fab land on-main TIP --commit SHA --files A,B [--because TEXT] [--withdraw] [--json] [--repo DIR]\n" +
	"       fab land --tip SHA | --ref REF [...] | fab land status|resume OP | fab land log [--limit N]   (fabd's land)\n" +
	"A project whose fabd.route says land is landed by fabd: `fab land` hands its tip there."

// The words land/lander.py reads off the front of the argv for `fab land`'s fabd forms (FABD_SUBS, FABD_FLAGS, FABD_BOUND):
// a fabd form is the lander's, read or not.
var (
	landFabdSubs  = []string{"status", "resume", "log"}
	landFabdFlags = []string{"--tip", "--ref"}
	landFabdBound = []string{"FABD_CLIENT_ROOT", "FABD_SOCKET"}
)

const landTrainsLast = 10

// serveLand answers the spellings this file reads, and execs the release's lander, with the argv whole, for every other one.
func serveLand(args []string, call routeCall) routeOutcome {
	read := landNativeRead(call.verb, args, os.Getenv)
	if read == nil {
		return serveScript(args, call)
	}
	rc := read()
	landAnnounceExit(rc, call.verb)
	return routeOutcome{served: true, exit: rc}
}

func landIn(list []string, word string) bool {
	for _, w := range list {
		if w == word {
			return true
		}
	}
	return false
}

func landHelpWord(args []string) bool {
	return len(args) > 0 && (args[0] == "-h" || args[0] == "--help" || args[0] == "help")
}

// landUsage is land/lander.py _usage for the spellings routed here.
func landUsage(spelling string) string {
	if spelling == "fab land" {
		return landFabUsage
	}
	return strings.ReplaceAll(landUsageText, "%s", spelling)
}

// landAnnounceExit is land/lander.py _announce_exit: a run that did not succeed says its own exit status as its last line.
func landAnnounceExit(rc int, spelling string) {
	if rc == 0 {
		return
	}
	why := "this run did not succeed"
	switch rc {
	case landUsageRC:
		why = "USAGE, nothing ran"
	case landRefused:
		why = "REFUSED, this run did not land"
	}
	fmt.Fprintf(os.Stderr, "%s: exit status %d (%s). A piped reader (`fleet land ... | tail`, or a background task's log tailed "+
		"after it) sees the pipeline's own status 0, not this one: read THIS line, never a pipe's exit code\n", spelling, rc, why)
}

// landFabd is land/lander.py's test for `fab land`'s fabd forms: a fabd subverb or flag, or a bound fabd without --via-fabd.
func landFabd(argv []string, getenv func(string) string) bool {
	if len(argv) > 0 && landIn(landFabdSubs, argv[0]) {
		return true
	}
	for _, a := range argv {
		if name, _, _ := strings.Cut(a, "="); landIn(landFabdFlags, name) {
			return true
		}
	}
	if landIn(argv, "--via-fabd") {
		return false
	}
	for _, name := range landFabdBound {
		if getenv(name) != "" {
			return true
		}
	}
	return false
}

// landNativeRead is the answer land/lander.py _main gives this argv when it is one this file serves: a help ask of
// `fleet land` or `fab land`, or a well-formed `report` or `trains`. Every other argv is nil, and the front execs the lander
// with it whole: the land and every spelling that writes, `fab land`'s fabd forms, gen 1's folded spellings (fleet
// plainland, fab landmerge), a subverb the lander does not know, and every usage refusal, which the lander words itself.
// Nothing is refused here.
func landNativeRead(spelling string, argv []string, getenv func(string) string) func() int {
	if spelling != "fleet land" && spelling != "fab land" {
		return nil
	}
	if landHelpWord(argv) {
		return func() int {
			fmt.Println(landUsage(spelling))
			return landOK
		}
	}
	if spelling == "fab land" && landFabd(argv, getenv) {
		return nil
	}
	if len(argv) == 0 || (argv[0] != "report" && argv[0] != "trains") {
		return nil
	}
	sub, args := argv[0], argv[1:]
	asJSON, repo, last := false, "", strconv.Itoa(landTrainsLast)
	for i := 0; i < len(args); i++ {
		switch a := args[i]; {
		case a == "--json":
			asJSON = true
		case a == "--repo" && i+1 < len(args):
			repo, i = args[i+1], i+1
		case a == "--last" && sub == "trains" && i+1 < len(args):
			last, i = args[i+1], i+1
		default:
			return nil
		}
	}
	if sub == "report" {
		return func() int { return landReport(landWhere(repo), asJSON, spelling) }
	}
	if !landDigits(last) {
		return nil
	}
	n, err := strconv.Atoi(last)
	if err != nil {
		n = math.MaxInt
	}
	return func() int { return landTrains(landWhere(repo), n, asJSON, spelling) }
}

// landDigits is str.isdigit over the --last value, for the ASCII digits a count is written in.
func landDigits(s string) bool {
	if s == "" {
		return false
	}
	for _, r := range s {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// landWhere is os.path.abspath(--repo or os.getcwd()): the kernel's working directory, never $PWD.
func landWhere(repo string) string {
	if repo == "" {
		wd, err := syscall.Getwd()
		if err != nil {
			return "."
		}
		return wd
	}
	if filepath.IsAbs(repo) {
		return landNormpath(repo)
	}
	wd, err := syscall.Getwd()
	if err != nil {
		return landNormpath(repo)
	}
	return landNormpath(filepath.Join(wd, repo))
}

// landNormpath is posixpath.normpath: filepath.Clean, keeping the two leading slashes POSIX leaves alone.
func landNormpath(p string) string {
	clean := filepath.Clean(p)
	if strings.HasPrefix(p, "//") && !strings.HasPrefix(p, "///") {
		return "/" + clean
	}
	return clean
}

// ------------------------------------------------------------------------------------------- git, as the lander asks it

// landSelectionEnv is land/reads.py SELECTION_ENV: the repository selection a git read of the lane must not inherit.
var landSelectionEnv = []string{"GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
	"GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"}

// landGit runs one `git -C where ARGS`: rc (-1 when git did not run), stdout and stderr. scrub drops the selection
// variables (land/reads.py run); without it the caller's whole environment is git's (land/pushhook/git.py text).
func landGit(where string, scrub bool, args ...string) (int, string, string) {
	cmd := exec.Command("git", append([]string{"-C", where}, args...)...)
	if scrub {
		for _, kv := range os.Environ() {
			name, _, _ := strings.Cut(kv, "=")
			if !landIn(landSelectionEnv, name) {
				cmd.Env = append(cmd.Env, kv)
			}
		}
		if cmd.Env == nil {
			cmd.Env = []string{}
		}
	}
	var out, errb strings.Builder
	cmd.Stdout, cmd.Stderr = &out, &errb
	err := cmd.Run()
	var exit *exec.ExitError
	if errors.As(err, &exit) {
		return exit.ExitCode(), out.String(), errb.String()
	}
	if err != nil {
		return -1, "", err.Error()
	}
	return 0, out.String(), errb.String()
}

// landText is land/pushhook/git.py text: stripped, in the caller's environment.
func landText(where string, args ...string) (int, string, string) {
	rc, out, err := landGit(where, false, args...)
	return rc, landStrip(out), landStrip(err)
}

// landRead is land/reads.py git: stdout less one trailing newline, the selection variables dropped.
func landRead(where string, args ...string) (int, string) {
	rc, out, _ := landGit(where, true, args...)
	return rc, strings.TrimSuffix(out, "\n")
}

// landStrip is str.strip().
func landStrip(s string) string { return strings.TrimFunc(s, pyval.Space) }

// landProjectRoot is land/lander.py project_root.
func landProjectRoot(where string) string {
	if rc, common := landRead(where, "rev-parse", "--path-format=absolute", "--git-common-dir"); rc == 0 && filepath.Base(common) == ".git" {
		return filepath.Dir(common)
	}
	if rc, top := landRead(where, "rev-parse", "--show-toplevel"); rc == 0 && top != "" {
		return top
	}
	return landNormpath(where)
}

// landBaseBranch is land/pushhook/git.py base_branch.
func landBaseBranch(root string) string {
	if rc, _, _ := landText(root, "rev-parse", "--verify", "-q", "refs/heads/main"); rc == 0 {
		return "main"
	}
	const prefix = "refs/remotes/origin/"
	if rc, out, _ := landText(root, "symbolic-ref", "-q", "refs/remotes/origin/HEAD"); rc == 0 && strings.HasPrefix(out, prefix) &&
		out[len(prefix):] != "" && len(pyval.Splitlines(out)) == 1 {
		return out[len(prefix):]
	}
	for _, ref := range []string{"refs/heads/master", "refs/remotes/origin/master"} {
		if rc, _, _ := landText(root, "rev-parse", "--verify", "-q", ref); rc == 0 {
			return "master"
		}
	}
	return "main"
}

// landDeclaration is fleetd/workread_landed.py NativeLanded.declaration as land/pushhook/landmerge.py asks it (each key
// its own --get-all read): remote and branch, nil for none; an error for a declaration that does not read.
func landDeclaration(root string) (remote, branch *string, err error) {
	keys := []string{"fab.trunkref", "fab.trunkremote", "fab.trunkurl"}
	type answer struct {
		rc       int
		out, err string
	}
	read := func(names []string) []answer {
		got := make([]answer, len(names))
		for i, key := range names {
			rc, out, e := landText(root, "config", "--local", "--get-all", key)
			if rc == 0 && !strings.HasSuffix(out, "\n") {
				out += "\n"
			}
			got[i] = answer{rc, out, e}
		}
		return got
	}
	current := read(keys)
	declared := false
	for _, a := range current {
		declared = declared || a.rc != 1 || a.out != "" || a.err != ""
	}
	if !declared {
		current = read([]string{"helm.trunkref", "helm.trunkremote", "helm.trunkurl"})
	}
	values := make([]*string, len(keys))
	for i, a := range current {
		if (a.rc != 0 && a.rc != 1) || a.err != "" || (a.rc == 1 && a.out != "") {
			return nil, nil, fmt.Errorf("declared trunk config unreadable (%s)", keys[i])
		}
		if a.rc == 0 {
			lines := strings.Split(a.out, "\n")
			lines = lines[:len(lines)-1]
			if len(lines) != 1 {
				return nil, nil, fmt.Errorf("%s is ambiguous: it holds %d values", keys[i], len(lines))
			}
			v := landStrip(lines[0])
			values[i] = &v
		}
	}
	ref, declaredRemote := values[0], values[1]
	if (ref == nil || *ref == "") && declaredRemote == nil {
		return nil, nil, nil
	}
	named := ""
	if ref != nil && *ref != "" {
		b := ""
		switch {
		case strings.HasPrefix(*ref, "refs/heads/"):
			b = strings.TrimPrefix(*ref, "refs/heads/")
		case strings.HasPrefix(*ref, "refs/remotes/"):
			named, b, _ = strings.Cut(strings.TrimPrefix(*ref, "refs/remotes/"), "/")
		case !strings.Contains(*ref, "/") && !strings.HasPrefix(*ref, "refs"):
			b = *ref
		}
		if b == "" {
			return nil, nil, fmt.Errorf("fab.trunkRef %q names no branch", *ref)
		}
		if rc, _, _ := landText(root, "check-ref-format", "refs/heads/"+b); rc != 0 {
			return nil, nil, fmt.Errorf("fab.trunkRef %q names no branch", *ref)
		}
		branch = &b
	}
	r := ""
	if declaredRemote != nil {
		r = *declaredRemote
		if r == "" || r == "." {
			r = "."
		}
	}
	if r == "" {
		r = named
	}
	if r == "" {
		r = "origin"
	}
	return &r, branch, nil
}

// landTrunkOf is land/lander.py trunk_of (with landmerge.trunk_destination and trunk_remote): the remote and branch a land
// pushes to, or why it can never push.
func landTrunkOf(where string) (remote, branch, stop string) {
	declRemote, declBranch, err := landDeclaration(where)
	destination := ""
	switch {
	case err == nil && declRemote == nil:
		if rc, _, _ := landText(where, "rev-parse", "--verify", "-q", "refs/remotes/origin/main"); rc == 0 {
			destination = "refs/heads/main"
		}
	case err == nil && declBranch != nil:
		destination = "refs/heads/" + *declBranch
	case err == nil:
		destination = "refs/heads/" + landBaseBranch(where)
	}
	if destination == "" {
		destination = "refs/heads/" + landBaseBranch(where)
	}
	branch = strings.TrimPrefix(destination, "refs/heads/")
	switch {
	case err != nil:
		remote = ""
	case declRemote == nil:
		remote = "origin"
	default:
		remote = *declRemote
	}
	unsafe := func(s string) bool {
		if strings.HasPrefix(s, "-") {
			return true
		}
		for _, c := range s {
			if pyval.Space(c) || c < 32 {
				return true
			}
		}
		return false
	}
	switch {
	case remote == ".":
		return "", "", fmt.Sprintf("this repository declares its trunk local (fab.trunkRemote is .); `fleet land` lands by a push "+
			"to the trunk's remote, so land on local %s by a plain merge there", branch)
	case unsafe(remote):
		return "", "", fmt.Sprintf("the trunk's remote %s is not a safe git remote name", pyval.ReprString(remote))
	case branch == "" || unsafe(branch):
		return "", "", fmt.Sprintf("the trunk's branch %s is not a safe git branch name", pyval.ReprString(branch))
	}
	return remote, branch, ""
}

// landPushURL is land/lander.py _push_target_url: the one URL `git push REMOTE` writes to, else why not.
func landPushURL(where, remote string) (string, string) {
	rc, urls := landRead(where, "remote", "get-url", "--push", "--all", remote)
	var targets []string
	if rc == 0 {
		for _, u := range pyval.Splitlines(urls) {
			if !landIn(targets, u) {
				targets = append(targets, u)
			}
		}
	}
	if len(targets) != 1 {
		return "", fmt.Sprintf("remote outcome UNKNOWN: %s has no single readable push destination", remote)
	}
	return targets[0], ""
}

// ------------------------------------------------------------------------------------------- ledgers

// landRowsOf is land/reads.py rows_of: the complete JSON object lines of an append-only ledger, oldest first; a missing
// ledger is none, one that does not read is why.
func landRowsOf(path string) ([]*pyval.Obj, string) {
	raw, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		return []*pyval.Obj{}, ""
	}
	if err != nil {
		return nil, fmt.Sprintf("%s does not read: %s", path, pyval.OSError(err))
	}
	rows := []*pyval.Obj{}
	lines := strings.Split(string(raw), "\n")
	for _, line := range lines[:len(lines)-1] { // the piece after the last newline is empty or torn
		v, err := pyval.Loads([]byte(line))
		if row, ok := v.(*pyval.Obj); err == nil && ok {
			rows = append(rows, row)
		}
	}
	return rows, ""
}

// landLoadObj is land/pushtrain.py _load: one JSON object file, nil when it does not read as one.
func landLoadObj(path string) *pyval.Obj {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	v, err := pyval.Loads(raw)
	if obj, ok := v.(*pyval.Obj); err == nil && ok {
		return obj
	}
	return nil
}

// landRealpath is os.path.realpath: symlinks resolved as far as the path exists, the rest kept as spelled.
func landRealpath(p string) string {
	p = landNormpath(landAbs(p))
	if real, err := filepath.EvalSymlinks(p); err == nil {
		return real
	}
	parent := filepath.Dir(p)
	if parent == p {
		return p
	}
	return filepath.Join(landRealpath(parent), filepath.Base(p))
}

func landAbs(p string) string {
	if filepath.IsAbs(p) {
		return p
	}
	wd, err := syscall.Getwd()
	if err != nil {
		return p
	}
	return filepath.Join(wd, p)
}

func landIsDir(p string) bool {
	info, err := os.Stat(p)
	return err == nil && info.IsDir()
}

func landExists(p string) bool {
	_, err := os.Stat(p)
	return err == nil
}

// landCommonGitdir is fleetd/gitident.py _common_gitdir: the shared .git directory from the files, "" when none reads.
func landCommonGitdir(root string) string {
	real := landRealpath(root)
	dot := filepath.Join(real, ".git")
	info, err := os.Stat(dot)
	if err != nil {
		return ""
	}
	if info.IsDir() {
		return dot
	}
	if !info.Mode().IsRegular() {
		return ""
	}
	head, err := landReadHead(dot)
	if err != nil || !strings.HasPrefix(head, "gitdir: ") {
		return ""
	}
	_, after, _ := strings.Cut(head, "gitdir: ")
	lines := pyval.Splitlines(after)
	gitdir := ""
	if len(lines) > 0 {
		gitdir = landStrip(lines[0])
	}
	if !filepath.IsAbs(gitdir) {
		gitdir = filepath.Join(real, gitdir)
	}
	gitdir = landRealpath(gitdir)
	commondir := filepath.Join(gitdir, "commondir")
	if info, err := os.Stat(commondir); err == nil && info.Mode().IsRegular() {
		rel, err := landReadHead(commondir)
		if err != nil {
			return ""
		}
		return landRealpath(filepath.Join(gitdir, landStrip(rel)))
	}
	return gitdir
}

// landReadHead is the first 4096 bytes of a small file, as gitident reads a .git file and a commondir.
func landReadHead(path string) (string, error) {
	fh, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer fh.Close()
	buf := make([]byte, 4096)
	n, err := io.ReadFull(fh, buf)
	if err != nil && !errors.Is(err, io.EOF) && !errors.Is(err, io.ErrUnexpectedEOF) {
		return "", err
	}
	return string(buf[:n]), nil
}

// landOriginURL is fleetd/gitident.py _origin_url: remote.origin.url from <common>/config, "" when absent.
func landOriginURL(common string) string {
	raw, err := os.ReadFile(filepath.Join(common, "config"))
	if err != nil {
		return ""
	}
	wanted := false
	for _, rawLine := range pyval.Splitlines(strings.ToValidUTF8(string(raw), "\uFFFD")) {
		line := landStrip(rawLine)
		if strings.HasPrefix(line, "[") {
			wanted = line == `[remote "origin"]`
			continue
		}
		name, value, _ := strings.Cut(line, "=")
		if wanted && landStrip(name) == "url" {
			return landStrip(value)
		}
	}
	return ""
}

var (
	landRemoteScheme = regexp.MustCompile(`^(?:https?|ssh|git)://`)
	landRemoteSCP    = regexp.MustCompile(`^[\p{L}\p{N}_.+-]+@([^:]+):(.+)$`)
)

// landNormalizeRemote is fleetd/gitident.py _normalize_remote.
func landNormalizeRemote(url string) string {
	u := landStrip(url)
	if u == "" {
		return ""
	}
	u = landRemoteScheme.ReplaceAllString(u, "")
	if m := landRemoteSCP.FindStringSubmatch(u); m != nil {
		u = m[1] + "/" + m[2]
	}
	if i := strings.LastIndex(u, "@"); i >= 0 {
		u = u[i+1:]
	}
	if strings.HasPrefix(u, "/") || strings.HasPrefix(u, ".") || strings.HasPrefix(u, "~") {
		u = landRealpath(landExpandUser(u))
	}
	u = strings.TrimRight(u, "/")
	u = strings.TrimSuffix(u, ".git")
	return strings.ToLower(u)
}

// landExpandUser is os.path.expanduser over the process's HOME.
func landExpandUser(p string) string {
	if p != "~" && !strings.HasPrefix(p, "~/") {
		return p
	}
	home := os.Getenv("HOME")
	if home == "" {
		if h, err := os.UserHomeDir(); err == nil {
			home = h
		}
	}
	if p == "~" {
		return home
	}
	return strings.TrimRight(home, "/") + p[1:]
}

// landProjectIdentity is fleetd/gitident.py project_identity.
func landProjectIdentity(root string) string {
	real := landRealpath(root)
	common := landCommonGitdir(real)
	if common != "" {
		if url := landOriginURL(common); url != "" {
			if norm := landNormalizeRemote(url); norm != "" {
				return norm
			}
		}
		return common
	}
	return real
}

// landRepoStateDir is fleetd/gitident.py repo_state_dir: the identity-keyed dir, else the legacy basename dir its
// .repo-id names this repository by.
func landRepoStateDir(fabHome, root string) string {
	base := filepath.Base(strings.TrimRight(root, "/"))
	sum := sha256.Sum256([]byte(landProjectIdentity(root)))
	keyed := filepath.Join(fabHome, base+"-"+hex.EncodeToString(sum[:])[:8])
	if landIsDir(keyed) {
		return keyed
	}
	legacy := filepath.Join(fabHome, base)
	if !landIsDir(legacy) {
		return keyed
	}
	raw, err := os.ReadFile(filepath.Join(legacy, ".repo-id"))
	if errors.Is(err, os.ErrNotExist) {
		return legacy
	}
	owner := ""
	if err == nil {
		owner = landStrip(string(raw))
	}
	if owner != "" && owner == landProjectIdentity(root) {
		return legacy
	}
	return keyed
}

// landRegistered is land/reads.py _registered: the registered checkouts' real paths.
func landRegistered(fleetHome string) []string {
	raw, err := os.ReadFile(filepath.Join(fleetHome, "_global", "registry.json"))
	if err != nil {
		return nil
	}
	doc, err := pyval.Loads(raw)
	obj, ok := doc.(*pyval.Obj)
	if err != nil || !ok {
		return nil
	}
	var rows []any
	switch p := obj.Get("projects").(type) {
	case *pyval.Obj:
		for _, k := range p.Keys {
			rows = append(rows, p.Vals[k])
		}
	case []any:
		rows = p
	}
	var out []string
	for _, r := range rows {
		if row, ok := r.(*pyval.Obj); ok {
			if path, ok := row.Get("path").(string); ok {
				out = append(out, landRealpath(landExpandUser(path)))
			}
		}
	}
	return out
}

// landTrainRoot is land/reads.py train_root: the checkout whose ledgers hold root's reads.
func landTrainRoot(root string) string {
	real := landRealpath(root)
	ceilings := map[string]bool{}
	for _, p := range filepath.SplitList(os.Getenv("GIT_CEILING_DIRECTORIES")) {
		if p != "" {
			ceilings[landRealpath(p)] = true
		}
	}
	checkout := real
	for here := real; ; {
		if ceilings[here] {
			break
		}
		if landExists(filepath.Join(here, ".git")) {
			checkout = here
			break
		}
		parent := filepath.Dir(here)
		if parent == here {
			break
		}
		here = parent
	}
	if common := landCommonGitdir(checkout); common != "" && filepath.Base(common) == ".git" {
		real = filepath.Dir(common)
	}
	fleetHome, err := envhome.FleetHome()
	if err != nil {
		return real
	}
	paths := landRegistered(fleetHome)
	if landIn(paths, real) {
		return real
	}
	mine := landProjectIdentity(real)
	var same []string
	for _, p := range paths {
		if landIsDir(p) && landProjectIdentity(p) == mine {
			same = append(same, p)
		}
	}
	if len(same) == 1 {
		return same[0]
	}
	return real
}

// ------------------------------------------------------------------------------------------- report

// landNum is a decoded value as Python's arithmetic reads it: an int, a float or a bool; ok false for anything else.
func landNum(v any) (float64, bool) {
	switch t := v.(type) {
	case pyval.Int:
		f, _ := new(big.Float).SetInt(t.V).Float64()
		return f, true
	case float64:
		return t, true
	case bool:
		if t {
			return 1, true
		}
		return 0, true
	}
	return 0, false
}

// landMedian is land/lander.py _median: the middle element as it is, or the mean of the two middle ones (a float).
func landMedian(xs []any) any {
	if len(xs) == 0 {
		return nil
	}
	xs = append([]any(nil), xs...)
	sort.SliceStable(xs, func(i, j int) bool {
		a, _ := landNum(xs[i])
		b, _ := landNum(xs[j])
		return a < b
	})
	n := len(xs)
	if n%2 == 1 {
		return xs[n/2]
	}
	a, _ := landNum(xs[n/2-1])
	b, _ := landNum(xs[n/2])
	return (a + b) / 2
}

// landMax is max(xs): the first of the largest.
func landMax(xs []any) any {
	if len(xs) == 0 {
		return nil
	}
	best := xs[0]
	for _, x := range xs[1:] {
		a, _ := landNum(x)
		b, _ := landNum(best)
		if a > b {
			best = x
		}
	}
	return best
}

// landRound3 is round(x, 3) of a float.
func landRound3(x float64) float64 {
	f, _ := strconv.ParseFloat(strconv.FormatFloat(x, 'f', 3, 64), 64)
	return f
}

func landInt(n int) pyval.Int { return pyval.Int{V: big.NewInt(int64(n))} }

// landNumber is isinstance(v, (int, float)): a bool is an int.
func landNumber(v any) bool {
	_, ok := landNum(v)
	return ok
}

const landReportWindow = 7 * 86400

// landReportOf is land/lander.py report: what the land record says over the last week.
func landReportOf(rows []*pyval.Obj, now float64) *pyval.Obj {
	var lands []*pyval.Obj
	for _, r := range rows {
		ts := r.Get("ts")
		if !pyval.Truth(ts) {
			ts = landInt(0)
		}
		t, ok := landNum(ts)
		if r.Get("kind") == "land" && ok && t >= now-landReportWindow {
			lands = append(lands, r)
		}
	}
	outcomes := map[string]int{}
	phases := map[string][]any{}
	var walls, ready, cpus, selves, kids []any
	gen3, over := 0, 0
	for _, r := range lands {
		raw := "UNKNOWN"
		if pyval.Truth(r.Get("outcome")) {
			raw = pyval.Str(r.Get("outcome"))
		}
		word, rest, colon := strings.Cut(raw, ":")
		key := word
		if (word == "refused" || word == "unknown") && colon {
			key = word + ":" + rest
		}
		outcomes[key]++
		if r.Get("outcome") == "landed" {
			wall := r.Get("wall_s")
			if !pyval.Truth(wall) {
				wall = landInt(0)
			}
			walls = append(walls, wall)
			if landNumber(r.Get("ready_s")) {
				ready = append(ready, r.Get("ready_s"))
			}
			if ph, ok := r.Get("phases").(*pyval.Obj); ok {
				for _, name := range ph.Keys {
					s := ph.Vals[name]
					if _, isBool := s.(bool); landNumber(s) && !isBool {
						f, _ := landNum(s)
						phases[name] = append(phases[name], f)
					}
				}
			}
		}
	}
	for _, r := range lands {
		if pyval.Equal(r.Get("gen"), landInt(3)) {
			gen3++
			if landNumber(r.Get("cpu_s")) {
				cpus = append(cpus, r.Get("cpu_s"))
			}
		}
		if landNumber(r.Get("self_cpu_s")) {
			selves = append(selves, r.Get("self_cpu_s"))
		}
		if landNumber(r.Get("child_cpu_s")) {
			kids = append(kids, r.Get("child_cpu_s"))
		}
		if r.Get("hub_cpu_over") != nil {
			over++
		}
	}
	outs := pyval.NewObj()
	words := make([]string, 0, len(outcomes))
	for w := range outcomes {
		words = append(words, w)
	}
	sort.Strings(words)
	for _, w := range words {
		outs.Set(w, landInt(outcomes[w]))
	}
	phaseDoc := pyval.NewObj()
	names := make([]string, 0, len(phases))
	for n := range phases {
		names = append(names, n)
	}
	sort.Strings(names)
	for _, n := range names {
		p := pyval.NewObj()
		p.Set("lands", landInt(len(phases[n])))
		m, _ := landNum(landMedian(phases[n]))
		p.Set("median_s", landRound3(m))
		phaseDoc.Set(n, p)
	}
	got := pyval.NewObj()
	got.Set("window_s", landInt(landReportWindow))
	got.Set("runs", landInt(len(lands)))
	got.Set("outcomes", outs)
	got.Set("gen3", landInt(gen3))
	got.Set("hub_cpu_p50_s", landMedian(cpus))
	got.Set("hub_cpu_max_s", landMax(cpus))
	got.Set("self_cpu_p50_s", landMedian(selves))
	got.Set("child_cpu_p50_s", landMedian(kids))
	got.Set("cpu_split_lands", landInt(len(selves)))
	got.Set("hub_cpu_over", landInt(over))
	got.Set("wall_p50_s", landMedian(walls))
	got.Set("ready_p50_s", landMedian(ready))
	got.Set("phases", phaseDoc)
	return got
}

func landSeconds(v any) string {
	if v == nil {
		return "UNKNOWN"
	}
	f, _ := landNum(v)
	return fmt.Sprintf("%.0f s", f)
}

func landCount(v any) int64 {
	if n, ok := v.(pyval.Int); ok {
		return n.V.Int64()
	}
	return 0
}

// landPrintReport is land/lander.py _print_report.
func landPrintReport(got *pyval.Obj) {
	fmt.Printf("land record, last %gh: %d runs (%d by fleet 0.1)\n", float64(landReportWindow)/3600.0, landCount(got.Get("runs")),
		landCount(got.Get("gen3")))
	outs := got.Get("outcomes").(*pyval.Obj)
	for _, w := range outs.Keys {
		fmt.Printf("  %s: %d\n", w, landCount(outs.Vals[w]))
	}
	fmt.Printf("landed wall p50 %s; READY->main p50 %s\n", landSeconds(got.Get("wall_p50_s")), landSeconds(got.Get("ready_p50_s")))
	fmt.Printf("hub CPU a fleet 0.1 run: p50 %s, max %s; %d over %s\n", landSeconds(got.Get("hub_cpu_p50_s")),
		landSeconds(got.Get("hub_cpu_max_s")), landCount(got.Get("hub_cpu_over")), "land.run.hub_cpu_s")
	if landCount(got.Get("cpu_split_lands")) > 0 {
		fmt.Printf("  of that tree: p50 %s this process, %s its children (the push's hook and rung); %d lands carry the split\n",
			landSeconds(got.Get("self_cpu_p50_s")), landSeconds(got.Get("child_cpu_p50_s")), landCount(got.Get("cpu_split_lands")))
	}
	fmt.Println("phases (median wall seconds over landed rows that record them):")
	phases := got.Get("phases").(*pyval.Obj)
	for _, name := range phases.Keys {
		p := phases.Vals[name].(*pyval.Obj)
		m, _ := landNum(p.Get("median_s"))
		fmt.Printf("  %s: %.3f s over %d lands\n", name, m, landCount(p.Get("lands")))
	}
	if len(phases.Keys) == 0 {
		fmt.Println("  none recorded")
	}
}

// landDumps is json.dumps(v, sort_keys=True).
func landDumps(v any) string {
	return pyval.Dumps(v, pyval.Opts{SortKeys: true, ASCII: true, Spaced: true})
}

// landReport is `SPELLING report`.
func landReport(where string, asJSON bool, spelling string) int {
	fabHome, err := envhome.FabHome()
	if err != nil {
		fmt.Fprintf(os.Stderr, "%s report: %v\n", spelling, err)
		return landUsageRC
	}
	path := filepath.Join(landRepoStateDir(fabHome, landTrainRoot(landProjectRoot(where))), ".state", "landfast", "land_runs.jsonl")
	if info, err := os.Stat(path); err != nil || !info.Mode().IsRegular() {
		why := fmt.Sprintf("no land record at %s: every number is UNKNOWN, not zero (run it in the project's checkout or pass --repo DIR)", path)
		if asJSON {
			doc := pyval.NewObj()
			doc.Set("unknown", why)
			fmt.Println(landDumps(doc))
		} else {
			fmt.Printf("%s report: %s\n", spelling, why)
		}
		return landUsageRC
	}
	rows, why := landRowsOf(path)
	if why != "" {
		fmt.Fprintf(os.Stderr, "%s report: %s\n", spelling, why)
		return landUsageRC
	}
	got := landReportOf(rows, float64(time.Now().UnixNano())/1e9)
	if asJSON {
		fmt.Println(landDumps(got))
	} else {
		landPrintReport(got)
	}
	return landOK
}

// ------------------------------------------------------------------------------------------- trains

// landSafe is land/stationlock.py _safe.
func landSafe(name string) string {
	var b strings.Builder
	for _, r := range name {
		if r < 0x80 && (unicode.IsLetter(r) || unicode.IsDigit(r) || r == '.' || r == '_' || r == '-') {
			b.WriteRune(r)
		} else {
			b.WriteByte('_')
		}
	}
	if b.Len() == 0 {
		return "_"
	}
	return b.String()
}

// landStation is land/stationlock.py destination: one station folder per exact push URL and trunk branch.
func landStation(fabHome, url, branch string) string {
	sum := sha256.Sum256([]byte(url + "\x00" + branch))
	return filepath.Join(fabHome, "_global", ".state", "landfast", "train", landSafe(branch)+"-"+hex.EncodeToString(sum[:])[:16])
}

// landPidStart is land/inflight.py pid_start: the kernel start time of pid, nil when it is gone or unreadable.
func landPidStart(pid any) any {
	raw, err := os.ReadFile(filepath.Join("/proc", pyval.Str(pid), "stat"))
	if err != nil {
		return nil
	}
	stat := strings.ToValidUTF8(string(raw), "\uFFFD")
	i := strings.LastIndex(stat, ")")
	if i < 0 || i+2 > len(stat) {
		return nil
	}
	fields := strings.Fields(stat[i+2:])
	if len(fields) < 20 {
		return nil
	}
	n, ok := new(big.Int).SetString(fields[19], 10)
	if !ok {
		return nil
	}
	return pyval.Int{V: n}
}

// landPidInt is isinstance(doc.get("pid"), int): an int, or a bool.
func landPidInt(v any) bool {
	switch v.(type) {
	case pyval.Int, bool:
		return true
	}
	return false
}

// landClockDayHM is fleetd/pk.py clock_day_hm: MM-DD HH:MMZ.
func landClockDayHM(v any) string {
	if !pyval.Truth(v) {
		v = landInt(0)
	}
	f, _ := landNum(v)
	return time.Unix(int64(math.Floor(f)), 0).UTC().Format("01-02 15:04Z")
}

func landOr(a any, b any) any {
	if pyval.Truth(a) {
		return a
	}
	return b
}

// landLen is len(v or ()).
func landLen(v any) int {
	switch t := v.(type) {
	case []any:
		return len(t)
	case string:
		return len([]rune(t))
	case *pyval.Obj:
		return len(t.Keys)
	}
	return 0
}

// landIter is iteration over v or (): a list's items, a dict's keys, a string's characters.
func landIter(v any) []any {
	switch t := v.(type) {
	case []any:
		return t
	case *pyval.Obj:
		out := make([]any, len(t.Keys))
		for i, k := range t.Keys {
			out[i] = k
		}
		return out
	case string:
		var out []any
		for _, r := range t {
			out = append(out, string(r))
		}
		return out
	}
	return nil
}

func landObj(v any) *pyval.Obj {
	o, _ := v.(*pyval.Obj)
	return o
}

func landJoin(v any, sep string) string {
	s, _ := pyval.Join(v, sep)
	return s
}

// landTrains is `SPELLING trains`: land/lander.py show_trains over the station's ledger and open window.
func landTrains(where string, last int, asJSON bool, spelling string) int {
	remote, branch, stop := landTrunkOf(where)
	url := ""
	if stop == "" {
		url, stop = landPushURL(where, remote)
	}
	if stop != "" {
		fmt.Fprintf(os.Stderr, "%s trains: UNKNOWN: %s\n", spelling, stop)
		return landUsageRC
	}
	fabHome, err := envhome.FabHome()
	if err != nil {
		fmt.Fprintf(os.Stderr, "%s trains: UNKNOWN: %v\n", spelling, err)
		return landUsageRC
	}
	station := landStation(fabHome, url, branch)
	rows, why := landRowsOf(filepath.Join(station, "trains.jsonl"))
	if rows == nil {
		if asJSON {
			doc := pyval.NewObj()
			doc.Set("unknown", why)
			fmt.Println(landDumps(doc))
		} else {
			fmt.Printf("%s trains: UNKNOWN: %s\n", spelling, why)
		}
		return landUsageRC
	}
	if last <= 0 {
		rows = rows[:0]
	} else if len(rows) > last {
		rows = rows[len(rows)-last:]
	}
	if doc := landLoadObj(filepath.Join(station, "open.json")); doc != nil && landPidInt(doc.Get("pid")) {
		start := landPidStart(doc.Get("pid"))
		mine := doc.Get("pid_start")
		row := doc.Clone()
		row.Set("open", true)
		row.Set("alive", start != nil && (mine == nil || pyval.Equal(mine, start)))
		rows = append(rows, row)
	}
	if asJSON {
		list := make([]any, len(rows))
		for i, r := range rows {
			list[i] = r
		}
		doc := pyval.NewObj()
		doc.Set("remote", remote)
		doc.Set("branch", branch)
		doc.Set("trains", list)
		fmt.Println(landDumps(doc))
		return landOK
	}
	if len(rows) == 0 {
		fmt.Printf("%s trains: no land train has run on %s/%s since the ledger began\n", spelling, remote, branch)
		return landOK
	}
	for _, row := range rows {
		if pyval.Truth(row.Get("open")) {
			landShowOpenTrain(row)
			continue
		}
		seat, fault := "", ""
		if pyval.Truth(row.Get("seat")) {
			seat = " seat " + pyval.Str(row.Get("seat"))
		}
		if pyval.Truth(row.Get("fault")) {
			fault = "; FAULT " + pyval.Str(row.Get("fault"))
		}
		end := []rune(landClockDayHM(row.Get("end")))
		fmt.Printf("train %s %s-%s driver %s%s (%s): %d train(s), %d member(s)%s\n",
			pyval.Str(landOr(row.Get("kind"), "train")), landClockDayHM(row.Get("start")), string(end[min(6, len(end)):]),
			pyval.Str(landOr(row.Get("driver"), "UNKNOWN")), seat, "pid "+pyval.Str(row.Get("pid")),
			landLen(row.Get("rides")), landLen(row.Get("members")), fault)
		for _, d := range landIter(row.Get("decisions")) {
			decision := landObj(d)
			for _, s := range landIter(decision.Get("shown")) {
				shown := landObj(s)
				if pyval.Equal(shown.Get("id"), decision.Get("choice")) {
					fmt.Printf("  %s chose %s: %s\n", pyval.Str(decision.Get("point")), pyval.Str(shown.Get("id")),
						pyval.Str(shown.Get("why")))
					break
				}
			}
		}
		for n, r := range landIter(row.Get("rides")) {
			ride := landObj(r)
			jobs := landJoin(ride.Get("jobs"), ",")
			if jobs == "" {
				jobs = "none recorded"
			}
			tail := ""
			if pyval.Truth(ride.Get("why")) && !strings.HasPrefix(pyval.Str(ride.Get("outcome")), "landed") {
				tail = "; " + pyval.Str(ride.Get("why"))
			}
			fmt.Printf("  train %d on %s: %s head %s jobs %s: %s%s\n", n+1, pyval.Cut(pyval.Str(ride.Get("base")), 12),
				pyval.Str(ride.Get("outcome")), pyval.Cut(pyval.Str(ride.Get("head")), 12), jobs,
				landJoin(ride.Get("lanes"), ", "), tail)
		}
		for _, mv := range landIter(row.Get("members")) {
			m := landObj(mv)
			state := pyval.Str(landOr(m.Get("state"), "UNKNOWN"))
			head, failing, why := "", "", ""
			if state == "landed" && pyval.Truth(m.Get("head")) {
				head = " in " + pyval.Cut(pyval.Str(m.Get("head")), 12)
			}
			if pyval.Truth(m.Get("failing")) {
				failing = "; failing: " + landJoin(m.Get("failing"), " ")
			}
			if pyval.Truth(m.Get("why")) && state != "landed" {
				why = ": " + pyval.Str(m.Get("why"))
			}
			fmt.Printf("  %s %s %s%s%s%s\n", pyval.Left(strings.ToUpper(state), 9), pyval.Str(landOr(m.Get("lane"), m.Get("id"))),
				pyval.Cut(pyval.Str(landOr(m.Get("tip"), m.Get("id"))), 12), head, failing, why)
		}
	}
	return landOK
}

// landShowOpenTrain is land/lander.py _show_open_train: the hold driving a train now, or a driver gone without its record.
func landShowOpenTrain(row *pyval.Obj) {
	state := "its driver is gone and wrote no record"
	if pyval.Truth(row.Get("alive")) {
		state = "running"
	}
	seat := ""
	if pyval.Truth(row.Get("seat")) {
		seat = " seat " + pyval.Str(row.Get("seat"))
	}
	fmt.Printf("train %s OPEN, %s since %s, driver %s%s (pid %s): %d train(s) done, %d member(s)\n",
		pyval.Str(landOr(row.Get("kind"), "train")), state, landClockDayHM(row.Get("start")),
		pyval.Str(landOr(row.Get("driver"), "UNKNOWN")), seat, pyval.Str(row.Get("pid")), landLen(row.Get("rides")),
		landLen(row.Get("members")))
	if riding := landObj(row.Get("riding")); riding != nil && len(riding.Keys) > 0 {
		var mark *pyval.Obj
		if path, ok := riding.Get("marker").(string); ok && path != "" {
			if doc := landLoadObj(path); doc != nil && landPidInt(doc.Get("pid")) {
				mark = doc
			}
		}
		rung := "its rung unread (no driver marker)"
		if mark != nil {
			if pyval.Truth(mark.Get("running_at")) {
				at, _ := landNum(mark.Get("running_at"))
				rung = fmt.Sprintf("rung RUNNING %.1f min", math.Max(float64(time.Now().UnixNano())/1e9-at, 0.0)/60.0)
			} else {
				rung = "phase " + pyval.Str(landOr(mark.Get("phase"), "UNKNOWN"))
			}
			if pyval.Truth(mark.Get("jobs")) {
				rung += " (jobs " + landJoin(mark.Get("jobs"), ", ") + ")"
			}
		}
		fmt.Printf("  riding %s on %s since %s: %s\n", landJoin(riding.Get("lanes"), ", "), pyval.Cut(pyval.Str(riding.Get("base")), 12),
			landClockDayHM(riding.Get("start")), rung)
	}
	for n, r := range landIter(row.Get("rides")) {
		ride := landObj(r)
		fmt.Printf("  train %d on %s: %s head %s\n", n+1, pyval.Cut(pyval.Str(ride.Get("base")), 12), pyval.Str(ride.Get("outcome")),
			pyval.Cut(pyval.Str(ride.Get("head")), 12))
	}
	for _, mv := range landIter(row.Get("members")) {
		m := landObj(mv)
		fmt.Printf("  %s %s %s\n", pyval.Left(strings.ToUpper(pyval.Str(landOr(m.Get("state"), "waiting"))), 9),
			pyval.Str(landOr(m.Get("lane"), m.Get("id"))), pyval.Cut(pyval.Str(landOr(m.Get("tip"), m.Get("id"))), 12))
	}
}
