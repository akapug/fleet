package main

// THE MIRROR. <fab.store.root>/<name>-<origin hash>.git, keyed by the origin URL so every checkout of one repo on the
// host shares it. Its config keeps every object for ever (gc.pruneExpire=never), its pre-receive hook accepts pushes
// only under fab.store.lane_prefix, and its refs are refreshed from origin. Prior art: minidregg
// scripts/pipeline/shared-remote (one shared bare remote per box, a lane-only pre-receive, a timer syncing from GitHub).
//
// A REFRESH PRUNES REFS, NEVER OBJECTS. A head or tag origin stopped advertising is deleted only when the mirror's own
// record (fab-store.json origin_refs) says origin gave it that sha and the mirror still holds it: a plain
// fetch --prune would also delete every lane a seat pushed that origin never saw.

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
	mirrorRecord = "fab-store.json"
	mirrorSuffix = ".git"
	mirrorUsage  = "fab mirror ensure [--repo R [--json] | --all] | status [--repo R] [--probe] [--json] | timer"
	mirrorLockWait = 30 * time.Second
	mirrorLockStep = 10 * time.Millisecond
)

var (
	mirrorURLTarget = regexp.MustCompile(`^(?:(?:https?|ssh|git|file)://|[^/\s]+@[^/:\s]+:)`)
	mirrorGitTail   = regexp.MustCompile(`\.git$`)
	mirrorNameBad   = regexp.MustCompile(`[^A-Za-z0-9._-]`)
	mirrorRefPrefix = regexp.MustCompile(`^refs/[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*/$`)
	mirrorShellSafe = regexp.MustCompile(`^[A-Za-z0-9_@%+=:,./-]+$`)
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
	m, err := newMirrorPassFn()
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
		failed := 0
		for _, name := range have.names {
			one, out, _, unreachable := m.ensure(&name)
			if one != 0 {
				failed++
			}
			if one != 0 && unreachable {
				for i, line := range out {
					out[i] = "fab mirror: DEGRADED " + name + ": " + strings.TrimPrefix(line, "fab mirror: ")
				}
			} else {
				rc = max(rc, one)
			}
			lines = append(lines, out...)
		}
		if failed > 0 && failed == len(have.names) {
			rc = 1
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
		rc, lines, where, _ = m.ensure(target)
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

var newMirrorPassFn = newMirrorPass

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

// wholeOrDefault reads key through fabsettings; if the staged catalog does not yet ship key (e.g. before
// shipped_fab.json carries the newer stall-bound keys, or a minimal test catalog), it honors an explicit
// _global/settings.json override and otherwise returns fallback.
func (m *mirrorPass) wholeOrDefault(key string, fallback int64) (int64, bool, error) {
	v, ok, err := m.whole(key)
	if err == nil || !strings.Contains(err.Error(), " ships no "+key) {
		return v, ok, err
	}
	path := filepath.Join(m.fabHome, envhome.Global, "settings.json")
	raw, readErr := os.ReadFile(path)
	if errors.Is(readErr, os.ErrNotExist) {
		return fallback, true, nil
	}
	if readErr != nil {
		return 0, false, fmt.Errorf("fab setting %s: %s did not read: %v", key, path, readErr)
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var doc any
	if decErr := dec.Decode(&doc); decErr != nil {
		return 0, false, fmt.Errorf("fab setting %s: %s did not read: %v", key, path, decErr)
	}
	obj, isObj := doc.(map[string]any)
	if !isObj {
		return 0, false, fmt.Errorf("fab setting %s: %s is not a JSON object", key, path)
	}
	val, named := obj[key]
	if !named {
		return fallback, true, nil
	}
	n, isNumber := val.(json.Number)
	if !isNumber || strings.ContainsAny(n.String(), ".eE") {
		return 0, false, nil
	}
	parsed, perr := n.Int64()
	return parsed, perr == nil, nil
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

func mirrorGitEnv() []string {
	env := []string{}
	for _, kv := range os.Environ() {
		name, _, _ := strings.Cut(kv, "=")
		// The prompt is off, and git's stall abort is the fab.store.low_speed_* settings, never an inherited override.
		drop := name == "GIT_TERMINAL_PROMPT" || name == "GIT_HTTP_LOW_SPEED_LIMIT" || name == "GIT_HTTP_LOW_SPEED_TIME"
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
// subprocess's TimeoutExpired arm does, its whole process group killed (git-remote-https and ssh with it, so none
// outlives the call holding its pipes). stdin carries input when one is given (update-ref --stdin, cat-file).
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
	if timeoutS > 0 {
		cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
		cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
	}
	if input != "" {
		cmd.Stdin = strings.NewReader(input)
	}
	var out, errb bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errb
	err := cmd.Run()
	if timeoutS > 0 && errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return mirrorGitOut{124, "", fmt.Sprintf("timed out after %ds", timeoutS)}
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
	// One read of what the config already says, a write only for a key that differs: a refresh of a mirror whose
	// config is as it should be spawns one git, not four.
	have := map[string]string{}
	if listed := mirrorGit([]string{"config", "--local", "--list"}, path, "", 0, ""); listed.rc == 0 {
		for _, line := range strings.Split(listed.stdout, "\n") {
			if key, value, ok := strings.Cut(line, "="); ok {
				have[strings.ToLower(key)] = value
			}
		}
	}
	for _, kv := range [][2]string{
		// Shared readers must never lose objects to gc: they resolve shas learned minutes ago.
		{"gc.pruneExpire", "never"},
		{"gc.worktreePruneExpire", "never"},
		// The mirror's own hooks dir, so a host-wide core.hooksPath cannot skip the lane-only pre-receive.
		{"core.hooksPath", filepath.Join(shown, "hooks")},
		{"remote.origin.url", url},
	} {
		if value, ok := have[strings.ToLower(kv[0])]; ok && value == kv[1] {
			continue
		}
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

// mirrorHolds is whether local already holds every ref of remote at remote's sha: a fetch would change nothing.
func mirrorHolds(local, remote map[string]string) bool {
	for ref, sha := range remote {
		if local[ref] != sha {
			return false
		}
	}
	return true
}

// mirrorHeadIs is whether the mirror's HEAD file already names head (refs/heads/...); an unread HEAD is no.
func mirrorHeadIs(path, head string) bool {
	raw, err := os.ReadFile(filepath.Join(path, "HEAD"))
	return err == nil && strings.TrimSpace(string(raw)) == "ref: "+head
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

// mirrorBudget bounds one refresh's network git calls: the deadline and the setting it came from, and git's own stall
// abort as -c options.
type mirrorBudget struct {
	key     string
	seconds int64
	config  []string
}

// budget is a new mirror's (fab.store.git_timeout_s: the first fetch copies the whole history) or an existing one's
// (fab.store.refresh_timeout_s), each with fab.store.low_speed_limit_bytes/low_speed_time_s as http.lowSpeedLimit/Time
// (0 in either turns git's abort off).
func (m *mirrorPass) budget(made bool) (mirrorBudget, error) {
	key := "fab.store.refresh_timeout_s"
	if made {
		key = "fab.store.git_timeout_s"
	}
	b := mirrorBudget{key: key}
	defaults := map[string]int64{
		"fab.store.refresh_timeout_s":     120,
		"fab.store.low_speed_limit_bytes": 1000,
		"fab.store.low_speed_time_s":      60,
	}
	values := map[string]int64{}
	for _, k := range []string{key, "fab.store.low_speed_limit_bytes", "fab.store.low_speed_time_s"} {
		var (
			v   int64
			ok  bool
			err error
		)
		if fallback, hasFallback := defaults[k]; hasFallback {
			v, ok, err = m.wholeOrDefault(k, fallback)
		} else {
			v, ok, err = m.whole(k)
		}
		if err != nil {
			return b, err
		}
		if !ok || v < 0 {
			return b, fmt.Errorf("fab setting %s is not a whole number of zero or more", k)
		}
		values[k] = v
	}
	b.seconds = values[key]
	b.config = []string{"-c", fmt.Sprintf("http.lowSpeedLimit=%d", values["fab.store.low_speed_limit_bytes"]),
		"-c", fmt.Sprintf("http.lowSpeedTime=%d", values["fab.store.low_speed_time_s"])}
	return b, nil
}

// net is one network git call to origin under the budget; a timeout names the setting that bounded it.
func (b mirrorBudget) net(path string, args ...string) mirrorGitOut {
	got := mirrorGit(append(append([]string{}, b.config...), args...), path, "", b.seconds, "")
	if got.rc == 124 {
		got.stderr += " (" + b.key + ")"
	}
	return got
}

// refresh fetches origin's heads and tags, keeps its default branch as HEAD, prunes only the refs the record says
// origin gave, ages out the unowned ones, and writes the record. A why is the refusal, never a panic; unreachable says
// the why is origin's (its ls-remote or fetch failed or timed out), not this host's store.
func (m *mirrorPass) refresh(path string, made bool) (stats *mirrorStats, why string, unreachable bool, err error) {
	budget, err := m.budget(made)
	if err != nil {
		return nil, "", false, err
	}
	listed := budget.net(path, "ls-remote", "--symref", "origin", "HEAD", "refs/heads/*", "refs/tags/*")
	if listed.rc != 0 {
		return nil, "ls-remote origin failed: " + mirrorStrip(listed.stderr), true, nil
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
	// A mirror that already holds every head and tag origin advertises, at origin's sha, has nothing to fetch: the
	// fetch (its transport, its negotiation) runs only when a ref moved, appeared, or is missing here.
	local := mirrorRefs(path)
	if !mirrorHolds(local, remote) {
		got := budget.net(path, "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin",
			"+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*")
		if got.rc != 0 {
			return nil, "fetch origin failed: " + mirrorStrip(got.stderr), true, nil
		}
		local = mirrorRefs(path)
	}
	// git init's default branch is not origin's: HEAD and HEAD~1 must resolve as origin's default in this mirror.
	if head != "" && !mirrorHeadIs(path, head) {
		if got := mirrorGit([]string{"symbolic-ref", "HEAD", head}, path, "", 0, ""); got.rc != 0 {
			return nil, "setting origin HEAD failed: " + mirrorStrip(got.stderr), false, nil
		}
	}
	rec := mirrorReadRecord(path)
	before, _ := rec.Get("origin_refs").(*pyval.Obj)
	if before == nil {
		before = pyval.NewObj()
	}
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
		return nil, "", false, err
	}
	if len(gone)+len(aged) > 0 {
		var batch strings.Builder
		for _, r := range append(append([]string{}, gone...), aged...) {
			fmt.Fprintf(&batch, "delete %s %s\n", r, local[r])
		}
		if dropped := mirrorGit([]string{"update-ref", "--stdin"}, path, "", 0, batch.String()); dropped.rc != 0 {
			return nil, "pruning refs failed: " + mirrorStrip(dropped.stderr), false, nil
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
		return nil, "", false, err
	}
	return &mirrorStats{len(local), len(remote), len(gone), len(aged)}, "", false, nil
}

// ------------------------------------------------------------------------------------------------------ ensure

// ensure creates the target's mirror (under a temporary name, renamed in only once it is whole) or refreshes it, under
// its own flock beside it: (rc, lines, the mirror the target names, nil when it names none, whether a failure was
// origin's network call rather than this host's store).
func (m *mirrorPass) ensure(target *string) (int, []string, *mirrorWhere, bool) {
	where, why, err := m.resolve(target)
	if err != nil {
		return 1, []string{"fab mirror: " + err.Error()}, nil, false
	}
	if why != "" {
		return 1, []string{"fab mirror: " + why}, nil, false
	}
	rc, lines, unreachable := m.ensureAt(where)
	return rc, lines, where, unreachable
}

func (m *mirrorPass) ensureAt(where *mirrorWhere) (int, []string, bool) {
	fail := func(err error) (int, []string, bool) { return 1, []string{"fab mirror: " + err.Error()}, false }
	prefix, err := m.text("fab.store.lane_prefix")
	if err != nil {
		return fail(err)
	}
	if !mirrorRefPrefix.MatchString(prefix) {
		return 1, []string{"fab mirror: fab.store.lane_prefix " + pyval.ReprString(prefix) + " is not a ref prefix like refs/heads/lane/"}, false
	}
	if where.url == "" {
		return 1, []string{"fab mirror: " + where.path + " records no origin url; recreate it from a checkout: fab mirror ensure --repo PATH"}, false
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
			return 1, []string{"fab mirror: git init failed: " + mirrorStrip(init.stderr)}, false
		}
		first := pyval.NewObj()
		first.Set("url", where.url)
		if err := mirrorWriteRecord(work, first); err != nil {
			return fail(err)
		}
	}
	why := mirrorConfigure(work, where.url, prefix, path)
	var stats *mirrorStats
	unreachable := false
	if why == "" {
		if stats, why, unreachable, err = m.refresh(work, made); err != nil {
			why = err.Error()
		}
	}
	if why != "" {
		doing := "refreshing"
		if made {
			doing = "creating"
			_ = os.RemoveAll(work)
		}
		return 1, []string{fmt.Sprintf("fab mirror: %s %s: %s", doing, path, why)}, unreachable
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
		stats.origin, stats.pruned)}, false
}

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
