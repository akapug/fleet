package fabd

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// ArtifactBase, SnapshotExclude and ExcludeLine are client.py's: a fetch puts a job's files in
// <cwd>/.fab-artifacts/<job> (FAB_ARTIFACT_DIR moves the base), beside the caller because the old release's
// `fab gate` imports $PWD/.fab-artifacts/<id>/gate-receipts.jsonl. No snapshot ships it, and a fetch into a
// checkout names it in that checkout's info/exclude (ExcludeArtifacts).
const (
	ArtifactBase    = ".fab-artifacts"
	SnapshotExclude = ":(top,exclude,glob)**/" + ArtifactBase + "/**"
	ExcludeLine     = ArtifactBase + "/"
)

// ExcludeArtifacts is client.py's exclude_artifacts: name ArtifactBase, at any depth, in the info/exclude of the
// checkout base was made in, once. A moved base, no checkout or an unwritable file is left as it is: the
// snapshot's own exclusion still holds.
func ExcludeArtifacts(base string) bool {
	abs, err := filepath.Abs(base)
	if err != nil || filepath.Base(abs) != ArtifactBase {
		return false
	}
	where := filepath.Dir(abs)
	if top, _ := git(where, false, nil, "rev-parse", "--show-toplevel"); top == "" {
		return false
	}
	path, _ := git(where, false, nil, "rev-parse", "--path-format=absolute", "--git-path", "info/exclude")
	if path == "" {
		return false
	}
	raw, err := os.ReadFile(path)
	if err != nil && !os.IsNotExist(err) {
		return false
	}
	text := string(raw)
	for _, line := range strings.Split(text, "\n") {
		if line == ExcludeLine {
			return true
		}
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return false
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		return false
	}
	defer f.Close()
	lead := ""
	if text != "" && !strings.HasSuffix(text, "\n") {
		lead = "\n"
	}
	_, err = f.WriteString(lead + "# fab: job artifacts fetched here (fabd/client.py)\n" + ExcludeLine + "\n")
	return err == nil
}

// gitDrop is client.py's GIT_DROP: the environment a `git -C` call must not
// inherit, so a caller's repo context never leaks into the snapshot or the
// bundle.
var gitDrop = map[string]bool{
	"GIT_DIR": true, "GIT_WORK_TREE": true, "GIT_INDEX_FILE": true,
	"GIT_OBJECT_DIRECTORY": true, "GIT_ALTERNATE_OBJECT_DIRECTORIES": true,
	"GIT_COMMON_DIR": true,
}

// gitEnv is _git's environ: os.environ minus GIT_DROP, plus the call's own
// overrides (GIT_INDEX_FILE, author/committer stamps).
func gitEnv(extra map[string]string) []string {
	env := make(map[string]string, len(extra)+16)
	for _, kv := range os.Environ() {
		k, v, _ := strings.Cut(kv, "=")
		if !gitDrop[k] {
			env[k] = v
		}
	}
	for k, v := range extra {
		env[k] = v
	}
	out := make([]string, 0, len(env))
	for k, v := range env {
		out = append(out, k+"="+v)
	}
	return out
}

// shortPeel is client.py's SHORT_PEEL: a short object id with a commit or tree peel. git 2.53.0 never returns from one
// whose candidates sit in two packs outside the multi-pack-index (task/49): the peel's hint looks each candidate up, and
// the lookup reorders the pack list the search is walking.
var shortPeel = regexp.MustCompile(`\A([0-9a-f]{4,39})(\^\{(?:commit|tree)\})\z`)

// unabbreviated is client.py's unabbreviated: args with each short id that carries a peel resolved first, on its own and
// with no hint, to the one full id it names (a ref of that name, else the single object with that prefix). An id that
// names no single thing is refused here, and the peel is never run on it.
func unabbreviated(repo string, env map[string]string, args []string) ([]string, error) {
	if len(args) == 0 || (args[0] != "rev-parse" && args[0] != "cat-file") {
		return args, nil
	}
	out := make([]string, 0, len(args))
	for _, arg := range args {
		if hit := shortPeel.FindStringSubmatch(arg); hit != nil {
			cmd := exec.Command("git", "-C", repo, "-c", "core.disambiguate=none", "rev-parse", "--verify", "--quiet",
				"--end-of-options", hit[1])
			cmd.Env = gitEnv(env)
			full, err := cmd.Output()
			id := strings.TrimSpace(string(full))
			if err != nil || !haveShape.MatchString(id) {
				return nil, fmt.Errorf("fab: git %s: the short id %s names no single ref or object here; give the full id",
					args[0], hit[1])
			}
			arg = id + hit[2]
		}
		out = append(out, arg)
	}
	return out, nil
}

// git runs `git -C repo args` with stdin detached, the way _git does.
// check=true failures are a SystemExit(1) in Python; here they are a plain
// error the command turns into exit 1. The message keeps client.py's
// "fab: git <args0> failed: <stderr[:300]>" shape — args0 is literally the
// first argv word, so `git -c pack.threads=... bundle` reports "git -c".
func git(repo string, check bool, env map[string]string, args ...string) (string, error) {
	args, err := unabbreviated(repo, env, args)
	if err != nil {
		return "", err
	}
	argv := append([]string{"-C", repo}, args...)
	cmd := exec.Command("git", argv...)
	cmd.Env = gitEnv(env)
	cmd.Stdin = nil
	var stdout, stderr strings.Builder
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err = cmd.Run()
	if err != nil {
		if check {
			return "", gitFailed(args[0], stderr.String())
		}
	}
	// check=False ignores the exit status but still returns stdout, as
	// _git does — the update-ref -d cleanup relies on reaching it.
	return strings.TrimSpace(stdout.String()), nil
}

// Git is _git(repo, args...) with the check=True contract: a failed git
// is the "fab: git <args0> failed: <stderr[:300]>" error the commands
// turn into exit 1. cmd_test's rev-parse calls go through it.
func Git(repo string, args ...string) (string, error) {
	return git(repo, true, nil, args...)
}

// Snapshot is client.py's snapshot(): (tip, tree) — the full working tree,
// tracked and untracked, as the hub froze it. Author, committer and date
// come from HEAD, so the same tree on the same HEAD is the same commit and
// a retry carrying --key keeps its payload.
func Snapshot(repo string, how ...Sending) (tip, tree string, err error) {
	at, err := headOf(repo)
	if err != nil {
		return "", "", err
	}
	return snapshotAt(repo, at, how...)
}

func SnapshotSafe(repo string, held func(string) (bool, error), how ...Sending) (tip, tree string, err error) {
	at, err := headOf(repo)
	if err != nil {
		return "", "", err
	}
	if tip, tree, err = snapshotAt(repo, at, how...); err != nil || !at.shallow {
		return tip, tree, err
	}
	if tip != at.commit {
		held = nil // a dirty snapshot is a new commit whose parent the bundle cannot carry: fabd never holds it
	}
	safe, err := heldOrSnapshot(repo, tip, tree, held)
	return safe, tree, err
}

// head is what one `git rev-parse` says of a checkout before its snapshot.
type head struct {
	commit, tree, gitdir, top string
	shallow                   bool
}

func headOf(repo string) (head, error) {
	out, err := git(repo, true, nil, "rev-parse", "--absolute-git-dir", "--is-shallow-repository", "--show-toplevel",
		"HEAD^{commit}", "HEAD^{tree}", "--")
	if err != nil {
		return head{}, err
	}
	lines := strings.Split(out, "\n")
	if len(lines) < 5 {
		return head{}, fmt.Errorf("fab: git rev-parse failed: %q is not a git dir, shallow flag, top, commit and tree", out)
	}
	return head{gitdir: lines[0], shallow: lines[1] == "true", top: lines[2], commit: lines[3], tree: lines[4]}, nil
}

func snapshotAt(repo string, at head, how ...Sending) (tip, tree string, err error) {
	if err := RefuseFleetHome(at.top); err != nil {
		return "", "", err
	}
	tip, tree, err = readFolder(repo, at, how...)
	var gone goneError
	if !errors.As(err, &gone) {
		return tip, tree, err
	}
	var send Sending
	if len(how) > 0 {
		send = how[0]
	}
	// The list and the add are taken again together, so what is sent stood there at one moment.
	send.say(fmt.Sprintf("%q went away while this folder was read: reading it once more, whole", gone.name))
	if tip, tree, err = readFolder(repo, at, how...); err != nil {
		return "", "", fmt.Errorf("%w. Files in this folder come and go while it is read; a room of one's own"+
			" (fab work claim NAME) does not have this", err)
	}
	return tip, tree, nil
}

// readFolder is the index as it stands, every untracked file git does not ignore, and a commit of the result when
// that tree is not HEAD's. A file that goes away while it is read ends it with a goneError.
func readFolder(repo string, at head, how ...Sending) (tip, tree string, err error) {
	headSHA, gitdir := at.commit, at.gitdir
	scratch, err := os.MkdirTemp("", "fabc-")
	if err != nil {
		return "", "", err
	}
	defer os.RemoveAll(scratch)
	index := filepath.Join(scratch, "index")
	source := filepath.Join(gitdir, "index")
	if _, err := os.Stat(source); err == nil {
		data, err := os.ReadFile(source)
		if err != nil {
			return "", "", err
		}
		if err := os.WriteFile(index, data, 0o600); err != nil {
			return "", "", err
		}
	} else {
		if _, err := git(repo, true, map[string]string{"GIT_INDEX_FILE": index}, "read-tree", headSHA); err != nil {
			return "", "", err
		}
	}
	env := map[string]string{"GIT_INDEX_FILE": index}
	var send Sending
	if len(how) > 0 {
		send = how[0]
	}
	out, err := leaveOut(repo, at.top, env, send)
	if err != nil {
		return "", "", err
	}
	if err := addAll(repo, at.top, index, out); err != nil {
		return "", "", err
	}
	tree, err = git(repo, true, env, "write-tree")
	if err != nil {
		return "", "", err
	}
	if tree == at.tree {
		return headSHA, tree, nil
	}
	env, err = stampOf(repo, headSHA)
	if err != nil {
		return "", "", err
	}
	tip, err = git(repo, true, env, "commit-tree", tree, "-p", headSHA,
		"-m", "fab snapshot of "+shortSHA(headSHA)+"+dirty")
	if err != nil {
		return "", "", err
	}
	return tip, tree, nil
}

// addNamed finds the file git's add names when it cannot read one.
var addNamed = regexp.MustCompile(`(?m)(?:unable to stat|unable to index file) '(.+)'|open\("(.+)"\):`)

// goneError is an add that ended on a file which is not there any more: the folder changed while it was read.
type goneError struct {
	name string
	err  error
}

func (e goneError) Error() string { return e.err.Error() }

// addAll is the snapshot's one add, everything but what specs keep out. LC_ALL=C: the file is read out of git's words,
// all of them, since warnings before the fatal line would push it past the part an error shows.
func addAll(repo, top, index string, specs []string) error {
	cmd := exec.Command("git", append([]string{"-C", repo, "add", "-A", "--", ":/", SnapshotExclude}, specs...)...)
	cmd.Env = gitEnv(map[string]string{"GIT_INDEX_FILE": index, "LC_ALL": "C"})
	var stderr strings.Builder
	cmd.Stderr = &stderr
	if cmd.Run() == nil {
		return nil
	}
	words := stderr.String()
	failed := gitFailed("add", words)
	for _, hit := range addNamed.FindAllStringSubmatch(words, -1) {
		name := hit[1] + hit[2]
		if _, err := os.Lstat(filepath.Join(top, name)); errors.Is(err, fs.ErrNotExist) {
			return goneError{name: name, err: failed}
		}
	}
	return failed
}

// gitFailed is client.py's "fab: git <args0> failed: <stderr[:300]>".
func gitFailed(verb, stderr string) error {
	msg := strings.TrimSpace(stderr)
	if r := []rune(msg); len(r) > 300 {
		msg = string(r[:300])
	}
	return fmt.Errorf("fab: git %s failed: %s", verb, msg)
}

// stampOf is the author and committer of rev, as the environment commit-tree reads, so a commit made from rev's
// stamp is the same commit on every retry.
func stampOf(repo, rev string) (map[string]string, error) {
	stamp, err := git(repo, true, nil, "log", "-1", "--format=%an%x00%ae%x00%aI%x00%cn%x00%ce%x00%cI", rev)
	if err != nil {
		return nil, err
	}
	parts := strings.Split(stamp, "\x00")
	for len(parts) < 6 {
		parts = append(parts, "")
	}
	return map[string]string{
		"GIT_AUTHOR_NAME": parts[0], "GIT_AUTHOR_EMAIL": parts[1], "GIT_AUTHOR_DATE": parts[2],
		"GIT_COMMITTER_NAME": parts[3], "GIT_COMMITTER_EMAIL": parts[4], "GIT_COMMITTER_DATE": parts[5],
	}, nil
}

// ShallowSafe is client.py's shallow_safe: tip, or from a shallow checkout one parentless commit of tree, stamped
// as tip is. A shallow checkout's commits name parents it doesn't hold, and a bundle carries no shallow boundary,
// so fabd's mirror took them as broken history and every ship to a node failed. A job needs the tree, never
// history the checkout lacks.
func ShallowSafe(repo, tip, tree string, held func(string) (bool, error)) (string, error) {
	shallow, err := git(repo, true, nil, "rev-parse", "--is-shallow-repository")
	if err != nil || shallow != "true" {
		return tip, err
	}
	return heldOrSnapshot(repo, tip, tree, held)
}

// Held asks fabd whether it already holds tip (source.check, the question ShipSource asks first), for ShallowSafe.
func Held(b *Binding, project, repoID string) func(string) (bool, error) {
	return func(tip string) (bool, error) {
		check, err := CallRetrying(b, proto.Request{Op: "source.check", Fields: map[string]any{
			"project": project, "repo": repoID, "tip": tip,
		}}, "")
		if err != nil {
			return false, err
		}
		return Str(check["tree"]) != "", nil
	}
}

func heldOrSnapshot(repo, tip, tree string, held func(string) (bool, error)) (string, error) {
	if held != nil {
		// An unanswered question falls back to the snapshot: ShipSource asks fabd next and reports its transport error
		// with the exit code a caller retries on.
		if ok, err := held(tip); err == nil && ok {
			return tip, nil
		}
	}
	return shallowCommit(repo, tip, tree)
}

func shallowCommit(repo, tip, tree string) (string, error) {
	env, err := stampOf(repo, tip)
	if err != nil {
		return "", err
	}
	return git(repo, true, env, "commit-tree", tree, "-m", "fab snapshot of "+shortSHA(tip)+" from a shallow checkout")
}

// ShipSource is client.py's ship_source: make fabd hold tip, by whatever the
// project's forge allows, and return the tree it reports. repo "" is
// Python's repo=None — fabd must already hold the tip or there is nothing
// to upload from. say, when non-nil, gets the progress lines _err prints.
func ShipSource(b *Binding, repo, project, repoID, tip string, say func(string)) (string, error) {
	if repo != "" {
		if err := RefuseFleetHome(repo); err != nil {
			return "", err // refuse before contacting fabd, even if a prior commit was held
		}
	}
	check, err := CallRetrying(b, proto.Request{Op: "source.check", Fields: map[string]any{
		"project": project, "repo": repoID, "tip": tip,
	}}, "")
	if err != nil {
		return "", err
	}
	if tree, ok := heldTreeFrom(check, tip, say); ok {
		return tree, nil
	}
	if strings.HasPrefix(PyStr(check["origin"]), "forge-miss") && say != nil {
		say(fmt.Sprintf("source: forge does not have %s (%s); uploading", shortSHA(tip), PyStr(check["origin"])))
	}
	if repo == "" {
		return "", fmt.Errorf("fab: fabd does not hold %s and there is no local repo to upload from", tip)
	}
	if top, _ := git(repo, false, nil, "rev-parse", "--show-toplevel"); top != "" {
		if err := RefuseFleetHome(top); err != nil {
			return "", err // a commit of it holds the same keys
		}
	}
	var haves []any
	if list, ok := check["haves"].([]any); ok {
		haves = list
	}
	known := HeldCommits(repo, haves)
	if slices.Contains(known, tip) {
		return recheckHeld(b, project, repoID, tip, say, nil)
	}
	var held []string
	if limit, ok := NumIntOK(check["object_haves_max"]); ok && limit > 0 && len(known) == 0 {
		// No have in this checkout: its own ancestors are asked, and with none held (a fresh one-commit copy of a known
		// tree) what fabd already holds of the tree stays out of the upload.
		bases, err := AncestorsOf(repo, tip, 16)
		if err != nil {
			return "", err
		}
		listed, err := ObjectsOf(repo, tip)
		if err != nil {
			return "", err
		}
		if room := limit - int64(len(bases)); int64(len(listed)) > room {
			listed = listed[:max(room, 0)]
		}
		asked := make([]any, 0, len(bases)+len(listed))
		for _, base := range bases {
			asked = append(asked, base)
		}
		for _, row := range listed {
			asked = append(asked, row[2])
		}
		reply, err := CallRetrying(b, proto.Request{Op: "source.check", Fields: map[string]any{
			"project": project, "repo": repoID, "tip": tip, "objects": asked,
		}}, "")
		if err != nil {
			return "", err
		}
		if tree, ok := heldTreeFrom(reply, tip, say); ok {
			return tree, nil
		}
		var heldList []any
		if list, ok := reply["objects_held"].([]any); ok {
			heldList = list
		}
		if replyClaimsHeld(reply, tip, heldList) {
			return recheckHeld(b, project, repoID, tip, say, nil)
		}
		for _, base := range bases {
			if containsAny(heldList, base) {
				known = []string{base}
				break
			}
		}
		if len(known) == 0 {
			held = Outermost(listed, heldList)
		}
	} else if most, ok := NumIntOK(check["ancestor_haves_max"]); ok && most > 0 && !holdsAncestor(repo, tip, known) {
		base, heldReply, err := heldAncestor(b, project, repoID, repo, tip, most)
		if err != nil {
			return "", err
		}
		if heldReply != nil {
			if tree, ok := heldTreeFrom(heldReply, tip, say); ok {
				return tree, nil
			}
			return recheckHeld(b, project, repoID, tip, say, nil)
		}
		if base != "" {
			known = append(known, base)
		}
	}
	scratch, err := os.MkdirTemp("", "fabc-")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(scratch)
	path := filepath.Join(scratch, "source.bundle")
	ref := "refs/fabc/" + tip + "-" + strconv.Itoa(os.Getpid()) // each its own: a sibling submission deletes its ref
	if _, err := git(repo, true, nil, "update-ref", ref, tip); err != nil {
		return "", err
	}
	exclude := make([]string, 0, len(known)+len(held))
	for _, h := range append(append([]string{}, known...), held...) {
		exclude = append(exclude, "^"+h)
	}
	// check["pack_threads"] is a direct index in client.py — absent or
	// non-numeric is the KeyError/TypeError that exits 1.
	threads, ok := NumIntOK(check["pack_threads"])
	if !ok {
		return "", fmt.Errorf("fabd source.check reply carried no pack_threads")
	}
	bundleArgs := append([]string{"-c", "pack.threads=" + strconv.FormatInt(threads, 10),
		"bundle", "create", "--quiet", path, ref}, exclude...)
	_, bundleErr := git(repo, true, nil, bundleArgs...)
	// update-ref -d runs even when the bundle failed, as client.py's finally.
	git(repo, false, nil, "update-ref", "-d", ref)
	if bundleErr != nil {
		if isEmptyBundleErr(bundleErr) {
			return recheckHeld(b, project, repoID, tip, say, bundleErr)
		}
		return "", bundleErr
	}
	info, err := os.Stat(path)
	if err != nil {
		return "", err
	}
	if say != nil {
		extra := ""
		if len(held) > 0 {
			extra = fmt.Sprintf(", %d held objects", len(held))
		}
		say(fmt.Sprintf("source: uploading %d bytes (%d known tips%s excluded)", info.Size(), len(known), extra))
	}
	put := map[string]any{"project": project, "repo": repoID, "tip": tip, "size": info.Size()}
	if len(held) > 0 {
		heldObjects := make([]any, 0, len(held))
		for _, sha := range held {
			heldObjects = append(heldObjects, sha)
		}
		put["objects_held"] = heldObjects
	}
	reply, err := Call(b, proto.Request{Op: "source.put", Fields: put}, path, 3600*time.Second)
	if err != nil {
		return "", err
	}
	// reply["tree"] is a direct index in client.py's return.
	tree, ok := reply["tree"]
	if !ok {
		return "", fmt.Errorf("fabd source.put reply carried no tree")
	}
	return Str(tree), nil
}

var haveShape = regexp.MustCompile(`\A(?:[0-9a-f]{40}|[0-9a-f]{64})\z`)

// AncestorsOf is client.py's ancestors_of: tip's first-parent ancestors 1, 2, 4, ... 2**(most-1) back, nearest first.
// ancestorProbeSteps is the doubling sample a check may ask about: tip~1, ~2, ~4 ... ~2**15 (client.py ancestors_of's 16);
// fabd's source.ancestor_haves_max (the reply's ancestor_haves_max) bounds how many of them one check names.
const ancestorProbeSteps = 16

// holdsAncestor reports whether a have this checkout holds is an ancestor of tip. One `git merge-base
// --independent` keeps every have no other commit given reaches; tip itself is never below a held have (fabd would
// hold tip), so a kept have is no ancestor of tip, and only the haves it drops are asked one by one. A failed read
// answers true: today's bundle, never a wrong one.
func holdsAncestor(repo, tip string, known []string) bool {
	if len(known) == 0 {
		return false
	}
	out, err := git(repo, true, nil, append([]string{"merge-base", "--independent", tip}, known...)...)
	if err != nil {
		return true
	}
	kept := strings.Fields(out)
	for _, have := range known {
		if slices.Contains(kept, have) {
			continue
		}
		if _, err := git(repo, true, nil, "merge-base", "--is-ancestor", have, tip); err == nil {
			return true
		}
	}
	return false
}

func heldTreeFrom(reply map[string]any, tip string, say func(string)) (string, bool) {
	if tree := Str(reply["tree"]); tree != "" {
		if say != nil {
			say(fmt.Sprintf("source: %s held (%s)", shortSHA(tip), PyStr(reply["origin"])))
		}
		return tree, true
	}
	return "", false
}

func replyClaimsHeld(reply map[string]any, tip string, heldList []any) bool {
	if b, ok := reply["held"].(bool); ok && b {
		return true
	}
	return containsAny(heldList, tip)
}

func isEmptyBundleErr(err error) bool {
	return err != nil && strings.Contains(strings.ToLower(err.Error()), "empty bundle")
}

func recheckHeld(b *Binding, project, repoID, tip string, say func(string), why error) (string, error) {
	recheck, err := CallRetrying(b, proto.Request{Op: "source.check", Fields: map[string]any{
		"project": project, "repo": repoID, "tip": tip,
	}}, "")
	if err != nil {
		return "", err
	}
	if tree, ok := heldTreeFrom(recheck, tip, say); ok {
		return tree, nil
	}
	if why != nil {
		return "", fmt.Errorf("%w (fabd source.check still does not hold %s)", why, shortSHA(tip))
	}
	return "", fmt.Errorf("fab: source.check reported %s held, but recheck still returned no tree", shortSHA(tip))
}

// heldAncestor asks fabd which of tip's sampled first-parent ancestors it holds (source.check's objects), at most most of
// them, and returns the nearest held, or "" when it holds none or reads no objects (a fabd that answers no objects_held).
// When fabd already holds tip by the time this check arrives, heldReply carries that reply so the caller skips bundling.
func heldAncestor(b *Binding, project, repoID, repo, tip string, most int64) (string, map[string]any, error) {
	bases, err := AncestorsOf(repo, tip, ancestorProbeSteps)
	if err != nil || len(bases) == 0 {
		return "", nil, err
	}
	if int64(len(bases)) > most {
		bases = bases[:most]
	}
	asked := make([]any, 0, len(bases))
	for _, base := range bases {
		asked = append(asked, base)
	}
	reply, err := CallRetrying(b, proto.Request{Op: "source.check", Fields: map[string]any{
		"project": project, "repo": repoID, "tip": tip, "objects": asked,
	}}, "")
	if err != nil {
		return "", nil, err
	}
	var heldList []any
	if list, ok := reply["objects_held"].([]any); ok {
		heldList = list
	}
	if Str(reply["tree"]) != "" || replyClaimsHeld(reply, tip, heldList) {
		return "", reply, nil
	}
	for _, base := range bases {
		if containsAny(heldList, base) {
			return base, nil, nil
		}
	}
	return "", nil, nil
}

func AncestorsOf(repo, tip string, most int) ([]string, error) {
	out, err := git(repo, true, nil, "rev-list", "--first-parent", "--skip=1", "--max-count="+strconv.Itoa(1<<(most-1)), tip)
	if err != nil {
		return nil, err
	}
	rows := strings.Fields(out)
	var bases []string
	for n := 0; n < most && (1<<n)-1 < len(rows); n++ {
		bases = append(bases, rows[(1<<n)-1])
	}
	return bases, nil
}

func containsAny(list []any, want string) bool {
	for _, v := range list {
		if s, ok := v.(string); ok && s == want {
			return true
		}
	}
	return false
}

// ObjectsOf is client.py's objects_of: [path, kind, id] of tip's trees and blobs, its root tree ("") first and each tree
// before what it holds.
func ObjectsOf(repo, tip string) ([][3]string, error) {
	root, err := git(repo, true, nil, "rev-parse", tip+"^{tree}")
	if err != nil {
		return nil, err
	}
	out, err := git(repo, true, nil, "ls-tree", "-r", "-t", "-z", tip)
	if err != nil {
		return nil, err
	}
	listed := [][3]string{{"", "tree", root}}
	for _, row := range strings.Split(out, "\x00") {
		meta, path, _ := strings.Cut(row, "\t")
		if fields := strings.Split(meta, " "); len(fields) == 3 && (fields[1] == "tree" || fields[1] == "blob") {
			listed = append(listed, [3]string{path, fields[1], fields[2]})
		}
	}
	return listed, nil
}

// Outermost is client.py's outermost: of the held objects, those no held tree above them holds, by their paths in listed.
func Outermost(listed [][3]string, held []any) []string {
	want := map[string]bool{}
	for _, h := range held {
		if sha, ok := h.(string); ok {
			want[sha] = true
		}
	}
	var kept, out []string
	for _, row := range listed {
		path, kind, sha := row[0], row[1], row[2]
		if !want[sha] || slices.ContainsFunc(kept, func(top string) bool { return top == "" || strings.HasPrefix(path, top+"/") }) {
			continue
		}
		if kind == "tree" {
			kept = append(kept, path)
		}
		out = append(out, sha)
		delete(want, sha)
	}
	return out
}

// HeldCommits is client.py's held_commits: the haves this checkout holds as commits, in their order, from one `git
// cat-file --batch-check`.
func HeldCommits(repo string, haves []any) []string {
	asked := make([]string, 0, len(haves))
	var input strings.Builder
	for _, h := range haves {
		sha, ok := h.(string)
		if !ok || !haveShape.MatchString(sha) {
			continue
		}
		asked = append(asked, sha)
		input.WriteString(sha + "^{commit}\n")
	}
	known := make([]string, 0, len(asked))
	if len(asked) == 0 {
		return known
	}
	cmd := exec.Command("git", "-C", repo, "cat-file", "--batch-check")
	cmd.Env = gitEnv(nil)
	cmd.Stdin = strings.NewReader(input.String())
	var stdout strings.Builder
	cmd.Stdout = &stdout
	_ = cmd.Run() // a failed check holds fewer haves: a bigger bundle, never a wrong one
	for i, line := range strings.Split(stdout.String(), "\n") {
		if i >= len(asked) {
			break
		}
		if fields := strings.Fields(line); len(fields) >= 2 && fields[1] == "commit" {
			known = append(known, asked[i])
		}
	}
	return known
}

// shortSHA is tip[:12] — a sha is always longer, but a malformed reply
// field must not panic the port where Python would just slice short.
func shortSHA(s string) string {
	if len(s) > 12 {
		return s[:12]
	}
	return s
}

// NewKey is client.py's new_key(): "fabc-" + 16 random bytes hex.
func NewKey() string {
	var b [16]byte
	if _, err := rand.Read(b[:]); err != nil {
		// crypto/rand failing means the OS is broken; client.py's
		// secrets.token_hex would raise the same way.
		panic(err)
	}
	return "fabc-" + hex.EncodeToString(b[:])
}

// HeldTree is the tree of tip as fabd holds it for project/repo (asking the project's forge when fabd has not seen it), or ""
// when neither holds the commit: the land reads the same copy, so a block heard against it names the tree the land checks.
func HeldTree(b *Binding, project, repoID, tip string) (string, error) {
	check, err := CallRetrying(b, proto.Request{Op: "source.check", Fields: map[string]any{
		"project": project, "repo": repoID, "tip": tip,
	}}, "")
	if err != nil {
		return "", err
	}
	return Str(check["tree"]), nil
}
