package main

// fab mirror ensure: the one writer of the host's bare mirrors. A seat's ensure, the fab-mirror-refresh timer's --all
// (mirror_refresh.argv: entry-points/fab mirror ensure --all) and fab work clone --view (scripts/workclone.py, through
// --json) all write here, and none starts Python. fabd/mirror.py keeps only readers (fab mirror status|timer, fab src).
// The mirror owner operates on the caller's local disk, never the fabd host's. Every bound is a fab setting, read
// through client/internal/fabsettings (fab.store.root, lane_prefix, git_timeout_s, ref_max_age_days, ship_grace_min).
// Ported from fabd/mirror.py's ensure (12-02), held equal to it case by case until that writer was deleted (12-03);
// tests/fabd/test_mirror_native.py keeps those cases on this writer alone.
//
// THE MIRROR. <fab.store.root>/<name>-<origin hash>.git, keyed by the origin URL so every checkout of one repo on the
// host shares it. Its config keeps every object for ever (gc.pruneExpire=never), its pre-receive hook accepts pushes
// only under fab.store.lane_prefix, and its refs are refreshed from origin. Prior art: minidregg
// scripts/pipeline/shared-remote (one shared bare remote per box, a lane-only pre-receive, a timer syncing from GitHub).
//
// A REFRESH PRUNES REFS, NEVER OBJECTS. A head or tag origin stopped advertising is deleted only when the mirror's own
// record (fab-store.json origin_refs) says origin gave it that sha and the mirror still holds it: a plain
// fetch --prune would also delete every lane a seat pushed that origin never saw.
//
// A REF NEITHER ORIGIN NOR THE RECORD OWNS HAS A BOUNDED AGE (task/12186). Such a ref (an abandoned lane, an origin ref
// the record lost) would otherwise survive every refresh and pin the objects it cites; when the object store is rebuilt
// those go absent while the ref still cites them, and git aborts ref enumeration on it. So it is dropped once unshipped
// past fab.store.ref_max_age_days (its loose ref file's mtime, else packed-refs'), never inside fab.store.ship_grace_min,
// and never when the record owns it. Both drops go as one compare-and-swap update-ref batch; objects are never pruned.

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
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

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabsettings"
	"github.com/akapug/fleet/client/internal/pyval"
)

const (
	// mirrorRecord and mirrorSuffix are fabd/mirror.py RECORD and SUFFIX.
	mirrorRecord = "fab-store.json"
	mirrorSuffix = ".git"
	mirrorUsage  = "fab mirror ensure [--repo R [--json] | --all] | status [--repo R] [--probe] [--json] | timer"
	// mirrorLockWait is fleetd/pk.py DEFAULT_LOCK_WAIT_S, the bound pk.flock_ex puts on ensure's per-mirror flock
	// (task/11): a code constant there, never a setting, so the same constant here.
	mirrorLockWait = 30 * time.Second
	mirrorLockStep = 10 * time.Millisecond
)

var (
	mirrorURLTarget = regexp.MustCompile(`^(?:(?:https?|ssh|git|file)://|[^/\s]+@[^/:\s]+:)`)
	mirrorGitTail   = regexp.MustCompile(`\.git$`)
	mirrorNameBad   = regexp.MustCompile(`[^A-Za-z0-9._-]`)
	mirrorRefPrefix = regexp.MustCompile(`^refs/[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*/$`)
	mirrorShellSafe = regexp.MustCompile(`^[A-Za-z0-9_@%+=:,./-]+$`)
	// mirrorGitDrop is fabd/sources.py GIT_ENV_DROP: the repository selectors no mirror git call inherits.
	mirrorGitDrop = []string{"GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
		"GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_COMMON_DIR", "GIT_NAMESPACE"}
)

func cmdMirror(argv []string) int {
	if len(argv) > 0 && argv[0] == "ensure" {
		return mirrorEnsureVerb(argv[1:])
	}
	return execPython("mirror.py", append([]string{"mirror"}, argv...))
}

func cmdSource(argv []string) int { return execPython("mirror.py", append([]string{"src"}, argv...)) }

// mirrorEnsureVerb is cmd_mirror's ensure branch: --repo taken first (a missing value is a usage refusal), then
// --all or one target, the lines printed together on stdout when every ensure answered 0, else on stderr.
func mirrorEnsureVerb(rest []string) int {
	target, rest, why := mirrorTake(rest, "--repo")
	if why != "" {
		fmt.Fprintln(os.Stderr, "fab mirror: "+why)
		return 2
	}
	everything, asJSON := false, false
	left := []string{}
	for _, a := range rest {
		switch a {
		case "--all":
			everything = true
		case "--json":
			asJSON = true
		default:
			left = append(left, a)
		}
	}
	if len(left) > 0 || everything && (target != nil && *target != "" || asJSON) {
		said := strings.Join(left, " ")
		if said == "" && asJSON {
			said = "--all with --json"
		} else if said == "" {
			said = "--all with --repo"
		}
		fmt.Fprintf(os.Stderr, "fab mirror ensure: unexpected %s (%s)\n", said, mirrorUsage)
		return 2
	}
	m, err := newMirrorPass()
	if err != nil {
		fmt.Fprintln(os.Stderr, "fab mirror: "+err.Error())
		return 1
	}
	var rc int
	var lines []string
	if everything {
		have, err := m.mirrors()
		if err != nil {
			fmt.Fprintln(os.Stderr, "fab mirror: "+err.Error())
			return 1
		}
		for _, name := range have.names {
			one, out, _ := m.ensure(&name)
			rc, lines = max(rc, one), append(lines, out...)
		}
		if len(lines) == 0 {
			root, err := m.root()
			if err != nil {
				fmt.Fprintln(os.Stderr, "fab mirror: "+err.Error())
				return 1
			}
			lines = []string{"fab mirror: no mirror under " + root + " yet; create one: fab mirror ensure --repo PATH"}
		}
	} else {
		var where *mirrorWhere
		rc, lines, where = m.ensure(target)
		if asJSON {
			return mirrorEnsureJSON(rc, lines, where)
		}
	}
	out := os.Stdout
	if rc != 0 {
		out = os.Stderr
	}
	fmt.Fprintln(out, strings.Join(lines, "\n"))
	return rc
}

// mirrorEnsureJSON is --json: one object on stdout whatever the outcome, the lines ensure said and the mirror it
// ensured (name, path, origin url; null when the target named none), so a caller borrows exactly the mirror this writer
// wrote rather than resolving it a second time (scripts/workclone.py, fab work clone --view).
func mirrorEnsureJSON(rc int, lines []string, where *mirrorWhere) int {
	doc := map[string]any{"rc": rc, "lines": lines, "mirror": nil}
	if where != nil {
		doc["mirror"] = map[string]string{"name": where.name, "path": where.path, "url": where.url}
	}
	text, err := json.Marshal(doc)
	if err != nil {
		return die(err.Error())
	}
	fmt.Println(string(text))
	return rc
}

// mirrorTake is mirror.py _take: the first --flag and its value off argv; a value that is absent or starts "-" refuses.
func mirrorTake(argv []string, flag string) (*string, []string, string) {
	for i, a := range argv {
		if a != flag {
			continue
		}
		if i+1 >= len(argv) || strings.HasPrefix(argv[i+1], "-") {
			return nil, argv, flag + " takes a value"
		}
		value := argv[i+1]
		return &value, append(append([]string{}, argv[:i]...), argv[i+2:]...), ""
	}
	return nil, argv, ""
}

// ------------------------------------------------------------------------------------------------------ places

// mirrorPass is one ensure call's reads: fab's home and the settings it reads once.
type mirrorPass struct {
	fabHome  string
	settings *fabsettings.Reader
}

func newMirrorPass() (*mirrorPass, error) {
	tree, err := releaseTree()
	if err != nil {
		return nil, err
	}
	fab, err := envhome.FabHome()
	if err != nil {
		return nil, err
	}
	return &mirrorPass{fabHome: fab, settings: fabsettings.New(tree, fab)}, nil
}

func (m *mirrorPass) text(key string) (string, error) {
	value, err := m.settings.Setting(key, "")
	if err != nil {
		return "", err
	}
	text, ok := value.(string)
	if !ok {
		return "", fmt.Errorf("fab setting %s is not text: %v", key, value)
	}
	return text, nil
}

// whole is a whole-number setting; ok is false for a value that is no Python int (mirror.py's isinstance(v, int)).
func (m *mirrorPass) whole(key string) (int64, bool, error) {
	value, err := m.settings.Setting(key, "")
	if err != nil {
		return 0, false, err
	}
	n, isNumber := value.(json.Number)
	if !isNumber || strings.ContainsAny(n.String(), ".eE") {
		return 0, false, nil
	}
	v, err := n.Int64()
	return v, err == nil, nil
}

// root is mirror.py root(): fab.store.root with {state} (<fab home>/_global/.state) and ~ expanded, made absolute.
func (m *mirrorPass) root() (string, error) {
	value, err := m.text("fab.store.root")
	if err != nil {
		return "", err
	}
	state := filepath.Join(m.fabHome, envhome.Global, ".state")
	return envhome.Abspath(envhome.ExpandUser(strings.ReplaceAll(value, "{state}", state)))
}

// mirrorName is mirror.py mirror_name: <repo name>-<10 hex of sha256(url)>; two spellings of one origin are two mirrors.
func mirrorName(url string) string {
	tail := mirrorGitTail.ReplaceAllString(strings.TrimRight(url, "/"), "")
	base := mirrorNameBad.ReplaceAllString(tail[strings.LastIndexAny(tail, "/:")+1:], "-")
	if base == "" {
		base = "repo"
	}
	sum := sha256.Sum256([]byte(url))
	return base + "-" + hex.EncodeToString(sum[:])[:10]
}

// mirrorSet is mirror.py mirrors(): every mirror under the root by name, sorted (a half-made .tmp- one is none).
type mirrorSet struct {
	root  string
	names []string
	paths map[string]string
}

func (m *mirrorPass) mirrors() (*mirrorSet, error) {
	root, err := m.root()
	if err != nil {
		return nil, err
	}
	set := &mirrorSet{root: root, paths: map[string]string{}}
	entries, err := os.ReadDir(root)
	if err != nil {
		return set, nil
	}
	for _, entry := range entries { // ReadDir sorts by name, as sorted(os.listdir) does
		name := entry.Name()
		full := filepath.Join(root, name)
		if !strings.HasSuffix(name, mirrorSuffix) || strings.Contains(name, ".tmp-") || !mirrorIsDir(full) {
			continue
		}
		short := strings.TrimSuffix(name, mirrorSuffix)
		set.names = append(set.names, short)
		set.paths[short] = full
	}
	return set, nil
}

func mirrorIsDir(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir()
}

// ------------------------------------------------------------------------------------------------------ git

type mirrorGitOut struct {
	rc             int
	stdout, stderr string
}

// mirrorGitEnv is fabd/sources.py git_env: this environment without the repository selectors, prompts off.
func mirrorGitEnv() []string {
	env := []string{}
	for _, kv := range os.Environ() {
		name, _, _ := strings.Cut(kv, "=")
		drop := name == "GIT_TERMINAL_PROMPT"
		for _, d := range mirrorGitDrop {
			drop = drop || name == d
		}
		if !drop {
			env = append(env, kv)
		}
	}
	return append(env, "GIT_TERMINAL_PROMPT=0")
}

// mirrorGit is mirror.py _git: git [--git-dir=D] ARGS in cwd; a run past timeoutS (0: none) answers rc 124, as
// subprocess's TimeoutExpired arm does. stdin carries input when one is given (update-ref --stdin, cat-file).
func mirrorGit(args []string, gitDir, cwd string, timeoutS int64, input string) mirrorGitOut {
	argv := args
	if gitDir != "" {
		argv = append([]string{"--git-dir=" + gitDir}, args...)
	}
	ctx := context.Background()
	if timeoutS > 0 {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(timeoutS)*time.Second)
		defer cancel()
	}
	cmd := exec.CommandContext(ctx, "git", argv...)
	cmd.Dir = cwd
	cmd.Env = mirrorGitEnv()
	cmd.WaitDelay = 5 * time.Second
	if input != "" {
		cmd.Stdin = strings.NewReader(input)
	}
	var out, errb bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errb
	err := cmd.Run()
	if timeoutS > 0 && errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return mirrorGitOut{124, "", fmt.Sprintf("timed out after %ds (fab.store.git_timeout_s)", timeoutS)}
	}
	rc := 0
	if err != nil {
		var exit *exec.ExitError
		if !errors.As(err, &exit) {
			return mirrorGitOut{-1, "", err.Error()}
		}
		rc = exit.ExitCode()
	}
	return mirrorGitOut{rc, out.String(), errb.String()}
}

func mirrorStrip(s string) string { return strings.TrimFunc(s, pyval.Space) }

// ------------------------------------------------------------------------------------------------------ the record

// mirrorReadRecord is mirror.py read_record: the mirror's fab-store.json, an empty object when it is absent, unreadable
// or not an object.
func mirrorReadRecord(path string) *pyval.Obj {
	raw, err := os.ReadFile(filepath.Join(path, mirrorRecord))
	if err != nil {
		return pyval.NewObj()
	}
	doc, err := pyval.Loads(raw)
	if obj, ok := doc.(*pyval.Obj); err == nil && ok {
		return obj
	}
	return pyval.NewObj()
}

// mirrorWriteRecord writes the record as json.dumps(rec, indent=1, sort_keys=True) (ensure_ascii) and a newline,
// replaced in one rename (fleetd/pk.py atomic_write).
func mirrorWriteRecord(path string, rec *pyval.Obj) error {
	text := pyval.Dumps(rec, pyval.Opts{Indent: 1, SortKeys: true, ASCII: true}) + "\n"
	full := filepath.Join(path, mirrorRecord)
	tmp := fmt.Sprintf("%s.%d.go.tmp", full, os.Getpid())
	if err := os.WriteFile(tmp, []byte(text), 0o666); err != nil {
		return err
	}
	return os.Rename(tmp, full)
}

// mirrorRecordURL is rec.Get("url") as text ("" when absent or not text).
func mirrorRecordURL(rec *pyval.Obj) string {
	url, _ := rec.Get("url").(string)
	return url
}

// ------------------------------------------------------------------------------------------------------ resolve

// mirrorWhere is the mirror a target names: its name, path, origin url, and the checkout it was named by ("" for none).
type mirrorWhere struct{ name, path, url, repo string }

// resolve is mirror.py resolve: a clone URL, a checkout (or the one at cwd when target is nil), a bare clone source,
// or a mirror name or unique prefix of one.
func (m *mirrorPass) resolve(target *string) (*mirrorWhere, string, error) {
	at := func(url, repo string) (*mirrorWhere, string, error) {
		root, err := m.root()
		if err != nil {
			return nil, "", err
		}
		name := mirrorName(url)
		return &mirrorWhere{name, filepath.Join(root, name+mirrorSuffix), url, repo}, "", nil
	}
	if target != nil && *target != "" && mirrorURLTarget.MatchString(*target) {
		return at(*target, "")
	}
	if target == nil || mirrorIsDir(*target) {
		cwd := ""
		if target != nil {
			cwd = *target
		}
		top := mirrorGit([]string{"rev-parse", "--show-toplevel"}, "", cwd, 0, "")
		if top.rc != 0 {
			if target != nil && mirrorStrip(mirrorGit([]string{"rev-parse", "--is-bare-repository"}, "", cwd, 0, "").stdout) == "true" {
				// A bare clone source is itself the origin; a retained mirror named by its path is its recorded origin.
				url := mirrorRecordURL(mirrorReadRecord(*target))
				if url == "" {
					abs, err := envhome.Abspath(*target)
					if err != nil {
						return nil, "", err
					}
					url = abs
				}
				return at(url, "")
			}
			if target == nil {
				return nil, "not inside a git checkout; name one: --repo PATH, or a mirror `fab mirror status` lists", nil
			}
			return nil, *target + " is not a git checkout", nil
		}
		repo := mirrorStrip(top.stdout)
		got := mirrorGit([]string{"remote", "get-url", "origin"}, "", repo, 0, "")
		url := mirrorStrip(got.stdout)
		if got.rc != 0 || url == "" {
			return nil, repo + " has no origin remote; a store mirror refreshes from origin", nil
		}
		return at(url, repo)
	}
	have, err := m.mirrors()
	if err != nil {
		return nil, "", err
	}
	var hits []string
	for _, n := range have.names {
		if n == *target {
			hits = append(hits, n)
		}
	}
	if len(hits) == 0 {
		for _, n := range have.names {
			if strings.HasPrefix(n, *target) {
				hits = append(hits, n)
			}
		}
	}
	if len(hits) != 1 {
		article, listed := "one", have.names
		if len(hits) > 0 {
			article, listed = "a unique", hits
		}
		names := strings.Join(listed, ", ")
		if names == "" {
			names = "none yet"
		}
		return nil, fmt.Sprintf("%s is neither a checkout nor %s mirror under %s (%s)", *target, article, have.root, names), nil
	}
	path := have.paths[hits[0]]
	return &mirrorWhere{hits[0], path, mirrorRecordURL(mirrorReadRecord(path)), ""}, "", nil
}

// ------------------------------------------------------------------------------------------------------ the hook

// mirrorHookText is the pre-receive that takes pushes only under the lane prefix.
func mirrorHookText(path, prefix string) string {
	short := strings.TrimPrefix(prefix, "refs/heads/")
	why := fmt.Sprintf("this mirror accepts pushes only to %s<name>, because every other ref is refreshed from origin by "+
		"fab mirror ensure and is what every reader on this host reads. Next: git push %s HEAD:%s<name>", prefix, path, short)
	return "#!/bin/sh\n" +
		"# fab mirror pre-receive (task/7137). This mirror is shared by every reader on\n" +
		"# the host: a push may write only " + prefix + "<name>. main and every other ref\n" +
		"# move only when `fab mirror ensure` refreshes them from origin.\n" +
		"rc=0\n" +
		"while read -r old new ref; do\n" +
		"  case \"$ref\" in\n" +
		"    " + prefix + "?*) ;;\n" +
		"    *) echo \"fab mirror: refused $ref:\" " + mirrorShellQuote(why) + " >&2; rc=1 ;;\n" +
		"  esac\n" +
		"done\n" +
		"exit $rc\n"
}

// mirrorShellQuote is shlex.quote.
func mirrorShellQuote(s string) string {
	if s == "" {
		return "''"
	}
	if mirrorShellSafe.MatchString(s) {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", "'\"'\"'") + "'"
}

// mirrorConfigure sets the four config keys and the hook, each step idempotent. shown is the path the
// hook's refusal and core.hooksPath name (the final one while a new mirror is still made under a temporary name).
func mirrorConfigure(path, url, prefix, shown string) string {
	for _, kv := range [][2]string{
		// Shared readers must never lose objects to gc: they resolve shas learned minutes ago.
		{"gc.pruneExpire", "never"},
		{"gc.worktreePruneExpire", "never"},
		// The mirror's own hooks dir, so a host-wide core.hooksPath cannot skip the lane-only pre-receive.
		{"core.hooksPath", filepath.Join(shown, "hooks")},
		{"remote.origin.url", url},
	} {
		if got := mirrorGit([]string{"config", kv[0], kv[1]}, path, "", 0, ""); got.rc != 0 {
			return fmt.Sprintf("git config %s failed: %s", kv[0], mirrorStrip(got.stderr))
		}
	}
	hook := filepath.Join(path, "hooks", "pre-receive")
	text := mirrorHookText(shown, prefix)
	if was, err := os.ReadFile(hook); err != nil || string(was) != text {
		if err := os.MkdirAll(filepath.Dir(hook), 0o777); err != nil {
			return err.Error()
		}
		if err := os.WriteFile(hook+".tmp", []byte(text), 0o666); err != nil {
			return err.Error()
		}
		if err := os.Rename(hook+".tmp", hook); err != nil {
			return err.Error()
		}
	}
	if err := os.Chmod(hook, 0o755); err != nil {
		return err.Error()
	}
	return ""
}

// ------------------------------------------------------------------------------------------------------ refresh

// mirrorRefs is mirror.py _refs: {refname: sha} of the mirror's heads and tags.
func mirrorRefs(path string) map[string]string {
	got := mirrorGit([]string{"for-each-ref", "--format=%(objectname) %(refname)", "refs/heads/", "refs/tags/"}, path, "", 0, "")
	refs := map[string]string{}
	for _, line := range strings.Split(got.stdout, "\n") {
		if sha, name, ok := strings.Cut(line, " "); ok {
			refs[name] = sha
		}
	}
	return refs
}

// mirrorShipTimes is each ref's loose file mtime (the write a push makes), else packed-refs'
// mtime for a ref only packed. A ref whose time does not read is absent, so it is never aged on a guess.
func mirrorShipTimes(path string, local map[string]string) map[string]int64 {
	times := map[string]int64{}
	top := filepath.Join(path, "refs")
	_ = filepath.WalkDir(top, func(full string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || full == top {
			return nil
		}
		if d.Type()&fs.ModeSymlink != 0 && mirrorIsDir(full) {
			return nil // os.walk lists a symlinked directory among dirs, never files
		}
		rel, err := filepath.Rel(path, full)
		if err != nil {
			return nil
		}
		ref := filepath.ToSlash(rel)
		if !strings.HasPrefix(ref, "refs/heads/") && !strings.HasPrefix(ref, "refs/tags/") {
			return nil
		}
		if info, err := os.Lstat(full); err == nil {
			times[ref] = info.ModTime().Unix()
		}
		return nil
	})
	if info, err := os.Lstat(filepath.Join(path, "packed-refs")); err == nil {
		for ref := range local {
			if _, ok := times[ref]; !ok {
				times[ref] = info.ModTime().Unix()
			}
		}
	}
	return times
}

// aged is the refs origin no longer advertises, the record does not cover, and nobody shipped within
// fab.store.ref_max_age_days, never one shipped inside fab.store.ship_grace_min.
func (m *mirrorPass) aged(path string, covered *pyval.Obj, remote map[string]string, local map[string]string, now float64) ([]string, error) {
	maxAge, isInt, err := m.whole("fab.store.ref_max_age_days")
	if err != nil || !isInt || maxAge <= 0 {
		return nil, err
	}
	grace, graceInt, err := m.whole("fab.store.ship_grace_min")
	if err != nil {
		return nil, err
	}
	graceS := 0.0
	if graceInt && grace > 0 {
		graceS = float64(grace * 60)
	}
	times := mirrorShipTimes(path, local)
	out := []string{}
	for _, ref := range mirrorSorted(local) {
		if _, ok := remote[ref]; ok || covered.Has(ref) {
			continue
		}
		shipped, ok := times[ref]
		if !ok || now-float64(shipped) < graceS {
			continue
		}
		if now-float64(shipped) >= float64(maxAge*86400) {
			out = append(out, ref)
		}
	}
	return out, nil
}

func mirrorSorted(m map[string]string) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}

type mirrorStats struct{ refs, origin, pruned, aged int }

// refresh fetches origin's heads and tags, keeps its default branch as HEAD, prunes only the refs the record says
// origin gave, ages out the unowned ones, and writes the record. A why is the refusal, never a panic.
func (m *mirrorPass) refresh(path string) (*mirrorStats, string, error) {
	timeout, _, err := m.whole("fab.store.git_timeout_s")
	if err != nil {
		return nil, "", err
	}
	listed := mirrorGit([]string{"ls-remote", "--symref", "origin", "HEAD", "refs/heads/*", "refs/tags/*"}, path, "", timeout, "")
	if listed.rc != 0 {
		return nil, "ls-remote origin failed: " + mirrorStrip(listed.stderr), nil
	}
	remote := map[string]string{}
	head := ""
	for _, line := range strings.Split(listed.stdout, "\n") {
		value, ref, ok := strings.Cut(line, "\t")
		if !ok {
			continue
		}
		if (strings.HasPrefix(ref, "refs/heads/") || strings.HasPrefix(ref, "refs/tags/")) && !strings.HasSuffix(ref, "^{}") {
			remote[ref] = value
		}
		if head == "" && ref == "HEAD" && strings.HasPrefix(value, "ref: refs/heads/") {
			head = value[5:]
		}
	}
	got := mirrorGit([]string{"fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin",
		"+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"}, path, "", timeout, "")
	if got.rc != 0 {
		return nil, "fetch origin failed: " + mirrorStrip(got.stderr), nil
	}
	// git init's default branch is not origin's: HEAD and HEAD~1 must resolve as origin's default in this mirror.
	if head != "" {
		if got := mirrorGit([]string{"symbolic-ref", "HEAD", head}, path, "", 0, ""); got.rc != 0 {
			return nil, "setting origin HEAD failed: " + mirrorStrip(got.stderr), nil
		}
	}
	rec := mirrorReadRecord(path)
	before, _ := rec.Get("origin_refs").(*pyval.Obj)
	if before == nil {
		before = pyval.NewObj()
	}
	local := mirrorRefs(path)
	keys := append([]string(nil), before.Keys...)
	sort.Strings(keys)
	gone := []string{}
	for _, r := range keys {
		sha, isText := before.Get(r).(string)
		if _, advertised := remote[r]; !advertised && isText && local[r] == sha {
			if _, held := local[r]; held {
				gone = append(gone, r)
			}
		}
	}
	now := float64(time.Now().UnixNano()) / 1e9
	aged, err := m.aged(path, before, remote, local, now)
	if err != nil {
		return nil, "", err
	}
	if len(gone)+len(aged) > 0 {
		var batch strings.Builder
		for _, r := range append(append([]string{}, gone...), aged...) {
			fmt.Fprintf(&batch, "delete %s %s\n", r, local[r])
		}
		if dropped := mirrorGit([]string{"update-ref", "--stdin"}, path, "", 0, batch.String()); dropped.rc != 0 {
			return nil, "pruning refs failed: " + mirrorStrip(dropped.stderr), nil
		}
		local = mirrorRefs(path)
	}
	origin := pyval.NewObj()
	for _, r := range mirrorSorted(remote) {
		if sha, ok := local[r]; ok {
			origin.Set(r, sha)
		}
	}
	rec.Set("url", mirrorRecordURL(rec))
	rec.Set("refreshed", now)
	rec.Set("origin_refs", origin)
	rec.Set("pruned", pyval.Int{V: big.NewInt(int64(len(gone)))})
	rec.Set("aged", pyval.Int{V: big.NewInt(int64(len(aged)))})
	if err := mirrorWriteRecord(path, rec); err != nil {
		return nil, "", err
	}
	return &mirrorStats{len(local), len(remote), len(gone), len(aged)}, "", nil
}

// ------------------------------------------------------------------------------------------------------ ensure

// ensure creates the target's mirror (under a temporary name, renamed in only once it is whole) or refreshes it, under
// its own flock beside it: (rc, lines, the mirror the target names, nil when it names none).
func (m *mirrorPass) ensure(target *string) (int, []string, *mirrorWhere) {
	where, why, err := m.resolve(target)
	if err != nil {
		return 1, []string{"fab mirror: " + err.Error()}, nil
	}
	if why != "" {
		return 1, []string{"fab mirror: " + why}, nil
	}
	rc, lines := m.ensureAt(where)
	return rc, lines, where
}

func (m *mirrorPass) ensureAt(where *mirrorWhere) (int, []string) {
	fail := func(err error) (int, []string) { return 1, []string{"fab mirror: " + err.Error()} }
	prefix, err := m.text("fab.store.lane_prefix")
	if err != nil {
		return fail(err)
	}
	if !mirrorRefPrefix.MatchString(prefix) {
		return 1, []string{"fab mirror: fab.store.lane_prefix " + pyval.ReprString(prefix) + " is not a ref prefix like refs/heads/lane/"}
	}
	if where.url == "" {
		return 1, []string{"fab mirror: " + where.path + " records no origin url; recreate it from a checkout: fab mirror ensure --repo PATH"}
	}
	root, err := m.root()
	if err != nil {
		return fail(err)
	}
	if err := os.MkdirAll(root, 0o777); err != nil {
		return fail(err)
	}
	lock, err := os.OpenFile(filepath.Join(root, where.name+".lock"), os.O_WRONLY|os.O_CREATE|os.O_APPEND, 0o666)
	if err != nil {
		return fail(err)
	}
	defer lock.Close()
	if err := mirrorFlock(lock, where.name+".lock"); err != nil {
		return fail(err)
	}
	path := where.path
	made := !mirrorIsDir(path)
	work := path
	if made {
		work = fmt.Sprintf("%s.tmp-%d", path, os.Getpid())
		_ = os.RemoveAll(work)
		if init := mirrorGit([]string{"init", "--quiet", "--bare", work}, "", "", 0, ""); init.rc != 0 {
			return 1, []string{"fab mirror: git init failed: " + mirrorStrip(init.stderr)}
		}
		first := pyval.NewObj()
		first.Set("url", where.url)
		if err := mirrorWriteRecord(work, first); err != nil {
			return fail(err)
		}
	}
	why := mirrorConfigure(work, where.url, prefix, path)
	var stats *mirrorStats
	if why == "" {
		if stats, why, err = m.refresh(work); err != nil {
			why = err.Error()
		}
	}
	if why != "" {
		doing := "refreshing"
		if made {
			doing = "creating"
			_ = os.RemoveAll(work)
		}
		return 1, []string{fmt.Sprintf("fab mirror: %s %s: %s", doing, path, why)}
	}
	rec := mirrorReadRecord(work)
	rec.Set("url", where.url)
	if where.repo != "" {
		rec.Set("repo", where.repo)
	}
	if err := mirrorWriteRecord(work, rec); err != nil {
		return fail(err)
	}
	done := "refreshed"
	if made {
		done = "created"
		if err := os.Rename(work, path); err != nil {
			return fail(err)
		}
	}
	return 0, []string{fmt.Sprintf("fab mirror: %s %s (%d refs, %d from origin, %d pruned)", done, path, stats.refs,
		stats.origin, stats.pruned)}
}

// mirrorFlock is fleetd/pk.py flock_ex: LOCK_EX polled until mirrorLockWait, then the same timeout words.
func mirrorFlock(f *os.File, label string) error {
	deadline := time.Now().Add(mirrorLockWait)
	for {
		err := syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
		if err == nil {
			return nil
		}
		if !errors.Is(err, syscall.EWOULDBLOCK) {
			return err
		}
		left := time.Until(deadline)
		if left <= 0 {
			return fmt.Errorf("flock LOCK_EX timed out after %s (%s)", strconv.FormatFloat(mirrorLockWait.Seconds(), 'f', 2, 64)+"s", label)
		}
		time.Sleep(min(mirrorLockStep, left))
	}
}
