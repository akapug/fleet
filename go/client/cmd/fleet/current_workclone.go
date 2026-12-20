package main

//	fab work clone SRC [DST] [-- CLONE-ARGS]     git clone, then the leak guard when SRC is guarded
//	fab work clone --view REV SRC [DST]          a sparse reader borrowing the retained origin mirror, detached at REV
//
// It runs in the caller's own process, with its working directory (DST is relative to it), environment and git
// credentials, as the script did; nothing is asked of the front.
//
// THE GUARD. git carries no config into a clone, so a clone of a guarded repository is born unarmed. A clone of a guarded
// source (a local checkout declaring fab.guard.profile, or a URL a registered project's checkout has as its origin) is
// armed with the fleet home's leak profile. An undeclared source is a plain clone.
//
// VIEWS. --view asks this release's fab client (bin/fabc-client mirror ensure --repo SRC --json, the mirror's one writer)
// for the host's retained mirror and resolves REV there, never in SRC's possibly stale branches. A view holds only an
// objects/info/alternates link onto that never-pruned mirror. A view builds privately beneath DST's existing parent and
// publishes without replacement only after checkout succeeds; failure never cleans up DST.

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"syscall"
	"unsafe"

	"github.com/akapug/fleet/client/internal/envhome"
)

const workCloneUsage = "usage: fab work clone SRC [DST] [-- CLONE-ARGS] | fab work clone --view REV SRC [DST]"

const workCloneHelp = workCloneUsage + `

A git clone born under the leak guard. A clone of a guarded source (a local checkout declaring fab.guard.profile, or
a URL a registered project's checkout has as its origin) is armed with the fleet home's leak profile. A clone of an
undeclared source is a plain clone. The source's trunk declaration (fab.trunkRef /
fab.trunkRemote) is carried onto the clone's remote of the same URL. A local-path source's own origin becomes the clone's
origin, and the source checkout is the remote "source".

--view REV births a sparse, detached reader that borrows the host's retained origin mirror (fab mirror ensure) and
resolves REV there; an unpublished revision refuses before creating DST: push it first. DST must not exist and its
parent must already exist.

Refused by name: --scratch (the legacy scratch receipt has no reader), a destination containing a '..' component, and a
RAM-backed destination (tmpfs, ramfs).`

// workCloneMounts is the mount table volatileMount reads; a test plants its own.
var workCloneMounts = "/proc/self/mounts"

// workCloneArm arms DST with the fleet home's leak guard; a test can stand in for the installer.
var workCloneArm = armWorkClone

var (
	workCloneRev     = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._/~^-]*$`)
	workCloneDropped = map[string]string{"--scratch": "the legacy scratch-purpose receipt has no reader; a clone needs none"}
	workCloneRAM     = map[string]bool{"tmpfs": true, "ramfs": true, "devtmpfs": true}
	workCloneGitTail = regexp.MustCompile(`(\.git)?/*$`)
)

// serveWorkClone answers fab work clone in the caller's process.
func serveWorkClone(args []string, call routeCall) routeOutcome {
	return routeOutcome{served: true, exit: workClone(args, call.release, os.Stdout, os.Stderr)}
}

// workClone is the verb: 0 done, 1 a clone that failed or a guard that did not take, 2 a refused argv.
func workClone(argv []string, release string, out, errw io.Writer) int {
	head := argv
	for i, w := range argv {
		if w == "--" {
			head = argv[:i]
			break
		}
	}
	for _, w := range head {
		if w == "-h" || w == "--help" {
			fmt.Fprintln(out, workCloneHelp)
			return 0
		}
	}
	src, dst, rev, extra, err := workCloneParse(argv)
	if err != nil {
		fmt.Fprintln(errw, err)
		return 2
	}
	if kind := volatileMount(dst, workCloneMounts); kind != "" {
		fmt.Fprintf(errw, "fab work clone: %s is on a RAM-backed %s mount, gone at the next reboot with whatever is built there; "+
			"clone under your home instead. Nothing cloned\n", dst, kind)
		return 1
	}
	if rev != "" {
		return workCloneView(src, dst, rev, release, out, errw)
	}
	if rc, _, e := cloneGit("", append(append([]string{"clone", "-q"}, extra...), src, dst)...); rc != 0 {
		fmt.Fprintf(errw, "fab work clone: git clone failed: %s\n", e)
		return 1
	}
	if path := localCheckout(src); path != "" {
		_, upstream, _ := cloneGit(path, "config", "--get", "remote.origin.url")
		if upstream != "" {
			if rc, _, _ := cloneGit(dst, "remote", "add", "source", path); rc == 0 {
				cloneGit(dst, "remote", "set-url", "origin", upstream)
				fmt.Fprintf(out, "fab work clone: origin is %s (the source's own); the source checkout is the remote `source`\n", upstream)
			}
		}
	}
	source := sourceCheckout(src)
	fmt.Fprintln(out, "fab work clone: "+carryTrunk(src, source, dst))
	if !guardedCheckout(source) {
		cloneGit(dst, "config", "fab.guard.birth", "undeclared")
		fmt.Fprintf(out, "fab work clone: %s: its source declares no fab guard, so it is a plain clone\n", dst)
		return 0
	}
	return finishGuardedWorkClone(dst, out, errw, workCloneArm, verifyGuardChain)
}

func finishGuardedWorkClone(dst string, out, errw io.Writer, arm func(string, io.Writer, io.Writer) int, verify func(string) guardVerdict) int {
	if rc := arm(dst, out, errw); rc != 0 {
		fmt.Fprintf(errw, "fab work clone: %s cloned, and its leak guard did NOT take: it is unarmed until the fleet guard installer succeeds (said above)\n", dst)
		if rc < 0 {
			rc = 1
		}
		return rc
	}
	if verdict := verify(dst); !verdict.armed() {
		fmt.Fprintf(errw, "fab work clone: %s cloned, but its effective leak guard did NOT verify (%s): %s\n", dst, verdict.State, verdict.Reason)
		return 1
	}
	fmt.Fprintf(out, "fab work clone: %s armed with the leak guard\n", dst)
	return 0
}

// workCloneParse is (src, absolute dst, rev or "", clone args), or the refusal naming why.
func workCloneParse(argv []string) (src, dst, rev string, extra []string, err error) {
	words := append([]string(nil), argv...)
	for i, w := range words {
		if w == "--" {
			words, extra = words[:i], append([]string(nil), words[i+1:]...)
			break
		}
	}
	for i, w := range words {
		if w != "--view" {
			continue
		}
		if i+1 >= len(words) || !workCloneRev.MatchString(words[i+1]) || len(extra) > 0 {
			return "", "", "", nil, fmt.Errorf("fab work clone: --view takes one revision and no clone options (%s)", workCloneUsage)
		}
		rev = words[i+1]
		words = append(words[:i:i], words[i+2:]...)
		break
	}
	for _, w := range words {
		if why, dropped := workCloneDropped[w]; dropped {
			return "", "", "", nil, fmt.Errorf("fab work clone: %s is not carried: %s; nothing cloned", w, why)
		}
		if strings.HasPrefix(w, "-") {
			return "", "", "", nil, fmt.Errorf("fab work clone: %s is not a flag of this verb, REFUSED rather than dropped (%s)", w, workCloneUsage)
		}
	}
	if len(words) < 1 || len(words) > 2 {
		return "", "", "", nil, errors.New(workCloneUsage)
	}
	src = words[0]
	if len(words) == 2 {
		dst = words[1]
	} else {
		dst = workCloneGitTail.ReplaceAllString(strings.TrimRight(src, "/"), "")
		dst = dst[strings.LastIndex(dst, "/")+1:]
		dst = dst[strings.LastIndex(dst, ":")+1:]
	}
	if dst == "" || strings.IndexByte(dst, 0) >= 0 {
		return "", "", "", nil, errors.New("fab work clone: a nonempty destination path without NUL is required")
	}
	// Abs cleans lexically, but the filesystem resolves symlinks before applying a parent component.
	// Refuse that spelling before either arm can pass a different destination to Git.
	for _, part := range strings.Split(dst, string(filepath.Separator)) {
		if part == ".." {
			return "", "", "", nil, errors.New("fab work clone: destination cannot contain '..'; name its parent directly")
		}
	}
	if dst, err = filepath.Abs(dst); err != nil {
		return "", "", "", nil, fmt.Errorf("fab work clone: %v", err)
	}
	return src, dst, rev, extra, nil
}

// cloneGit runs git with the caller's environment less its GIT_* selection (GIT_CEILING_DIRECTORIES kept) and no
// terminal prompt: (rc, stdout, stderr), both trimmed; rc -1 when git did not start.
func cloneGit(cwd string, args ...string) (int, string, string) {
	cmd := exec.Command("git", args...)
	cmd.Dir = cwd
	env := []string{"GIT_TERMINAL_PROMPT=0"}
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "GIT_") || strings.HasPrefix(kv, "GIT_CEILING_DIRECTORIES=") {
			env = append(env, kv)
		}
	}
	cmd.Env = env
	var stdout, stderr strings.Builder
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	rc := 0
	if err := cmd.Run(); err != nil {
		var exit *exec.ExitError
		if !errors.As(err, &exit) {
			return -1, "", err.Error()
		}
		rc = exit.ExitCode()
	}
	return rc, strings.TrimSpace(stdout.String()), strings.TrimSpace(stderr.String())
}

// volatileMount is the filesystem type when path would land on a RAM-backed mount, else "" (the longest mount prefix
// wins). Asked of the path as named AND as resolved: a folder can sit on disk by name and in RAM by fact (a link onto a
// tmpfs, as a node's fab hot dir moved into RAM is), and the bytes land where the link points.
func volatileMount(path, mounts string) string {
	raw, err := os.ReadFile(mounts)
	if err != nil {
		return ""
	}
	type mount struct{ where, kind string }
	var table []mount
	for _, line := range strings.Split(string(raw), "\n") {
		if parts := strings.Fields(line); len(parts) >= 3 {
			table = append(table, mount{strings.ReplaceAll(parts[1], `\040`, " "), parts[2]})
		}
	}
	candidates := []string{path}
	if real := resolvedPath(path); real != path {
		candidates = append(candidates, real)
	}
	for _, candidate := range candidates {
		best, kind := "", ""
		for _, m := range table {
			if (candidate == m.where || strings.HasPrefix(candidate, strings.TrimRight(m.where, "/")+"/")) && len(m.where) >= len(best) {
				best, kind = m.where, m.kind
			}
		}
		if workCloneRAM[kind] {
			return kind
		}
	}
	return ""
}

// resolvedPath is path with every link in its longest existing prefix resolved (os.path.realpath's answer for a path
// that does not exist yet).
func resolvedPath(path string) string {
	rest := ""
	for dir := path; ; {
		if real, err := filepath.EvalSymlinks(dir); err == nil {
			return filepath.Join(real, rest)
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			return path
		}
		rest = filepath.Join(filepath.Base(dir), rest)
		dir = parent
	}
}

// localCheckout is src's absolute path when it is a directory git reads as a repository, else "".
func localCheckout(src string) string {
	path := src
	if path == "~" || strings.HasPrefix(path, "~/") {
		if home, err := os.UserHomeDir(); err == nil {
			path = home + path[1:]
		}
	}
	path, err := filepath.Abs(path)
	if err != nil {
		return ""
	}
	if info, err := os.Stat(path); err != nil || !info.IsDir() {
		return ""
	}
	if rc, _, _ := cloneGit(path, "rev-parse", "--git-dir"); rc != 0 {
		return ""
	}
	return path
}

// sourceCheckout is the checkout src is: a local path itself, else the registered project's checkout whose origin is
// the URL src; "" when no checkout answers for it.
func sourceCheckout(src string) string {
	if path := localCheckout(src); path != "" {
		return path
	}
	registry, err := envhome.RegistryPath()
	if err != nil {
		return ""
	}
	raw, err := os.ReadFile(registry)
	if err != nil {
		return ""
	}
	var doc struct {
		Projects map[string]json.RawMessage `json:"projects"`
	}
	if json.Unmarshal(raw, &doc) != nil {
		return ""
	}
	for _, rec := range doc.Projects {
		var project struct {
			Path any `json:"path"`
		}
		if json.Unmarshal(rec, &project) != nil {
			continue
		}
		root, ok := project.Path.(string)
		if !ok {
			continue
		}
		if info, err := os.Stat(root); err != nil || !info.IsDir() {
			continue
		}
		if _, url, _ := cloneGit(root, "config", "--get", "remote.origin.url"); url == src {
			return root
		}
	}
	return ""
}

// guardedCheckout is whether the source checkout declares a fab guard.
func guardedCheckout(source string) bool {
	if source == "" {
		return false
	}
	_, profile, _ := cloneGit(source, "config", "--get", "fab.guard.profile")
	return profile != ""
}

func trunkDeclaration(root string) (remote, branch string, err error) {
	read := func(key string) (string, bool, error) {
		rc, out, e := cloneGit(root, "config", "--local", "--get-all", key)
		if rc == 1 && out == "" {
			return "", false, nil
		}
		if rc != 0 || e != "" {
			return "", false, fmt.Errorf("declared trunk config unreadable (%s): %s", key, firstNonEmpty(e, fmt.Sprintf("git returned %d", rc)))
		}
		if lines := strings.Split(out, "\n"); len(lines) != 1 {
			return "", false, fmt.Errorf("%s is ambiguous: it holds %d values", key, len(lines))
		}
		return strings.TrimSpace(out), true, nil
	}
	var ref, held string
	var hasRef, hasRemote bool
	for _, pair := range [][2]string{{"fab.trunkRef", "fab.trunkRemote"}, {"fleet.trunkRef", "fleet.trunkRemote"}} {
		if ref, hasRef, err = read(pair[0]); err != nil {
			return "", "", err
		}
		if held, hasRemote, err = read(pair[1]); err != nil {
			return "", "", err
		}
		if hasRef || hasRemote {
			break
		}
	}
	if ref == "" && !hasRemote {
		return "", "", nil
	}
	named := ""
	if ref != "" {
		switch {
		case strings.HasPrefix(ref, "refs/heads/"):
			branch = strings.TrimPrefix(ref, "refs/heads/")
		case strings.HasPrefix(ref, "refs/remotes/"):
			named, branch, _ = strings.Cut(strings.TrimPrefix(ref, "refs/remotes/"), "/")
		case !strings.Contains(ref, "/") && !strings.HasPrefix(ref, "refs"):
			branch = ref
		}
		if rc, _, _ := cloneGit(root, "check-ref-format", "refs/heads/"+branch); branch == "" || rc != 0 {
			return "", "", fmt.Errorf("fab.trunkRef %q names no branch (want refs/heads/BRANCH)", ref)
		}
	}
	if hasRemote && (held == "" || held == ".") {
		held = "."
	}
	return firstNonEmpty(held, named, "origin"), branch, nil
}

func baseBranch(root string) string {
	if rc, _, _ := cloneGit(root, "rev-parse", "--verify", "-q", "refs/heads/main"); rc == 0 {
		return "main"
	}
	const prefix = "refs/remotes/origin/"
	if rc, out, _ := cloneGit(root, "symbolic-ref", "-q", "refs/remotes/origin/HEAD"); rc == 0 && strings.HasPrefix(out, prefix) && len(out) > len(prefix) && !strings.Contains(out, "\n") {
		return out[len(prefix):]
	}
	for _, ref := range []string{"refs/heads/master", "refs/remotes/origin/master"} {
		if rc, _, _ := cloneGit(root, "rev-parse", "--verify", "-q", ref); rc == 0 {
			return "master"
		}
	}
	return "main"
}

// carryTrunk writes the source checkout's trunk declaration onto the clone's remote of the same URL (a local trunk onto
// the clone's "source" remote) and returns the line that says what it did. A declaration the clone already holds is
// never replaced, and two keys are one declaration: a second write that fails takes the first back.
func carryTrunk(src, source, dst string) string {
	if source == "" {
		return fmt.Sprintf("%s: no checkout answers for %s, so its trunk is not carried; `fleet land check` reads UNKNOWN until "+
			"`fab trunk declare --ref refs/heads/<branch> --apply` runs there", dst, src)
	}
	remote, branch, err := trunkDeclaration(source)
	if err != nil {
		return fmt.Sprintf("%s: the source's trunk declaration does not read (%v), so none is carried", dst, err)
	}
	if remote == "" {
		return fmt.Sprintf("%s: its source %s declares no trunk, so none is carried; `fleet land check` judges the trunk origin/HEAD "+
			"names, and refuses when it names none, until `fab trunk declare --ref refs/heads/<branch> --apply` runs there", dst, source)
	}
	if branch == "" {
		branch = baseBranch(source)
	}
	want := source
	if remote != "." {
		_, want, _ = cloneGit(source, "config", "--get", "remote."+remote+".url")
	}
	name := ""
	if _, names, _ := cloneGit(dst, "remote"); want != "" {
		for _, n := range strings.Fields(names) {
			if _, url, _ := cloneGit(dst, "config", "--get", "remote."+n+".url"); url == want {
				name = n
				break
			}
		}
	}
	if name == "" {
		where := remote
		if remote == "." {
			where = "its own local branch"
		}
		return fmt.Sprintf("%s: its source's trunk %s on %s is reachable from no remote here, so none is carried", dst, branch, where)
	}
	ref := "refs/heads/" + branch
	heldRemote, heldBranch, err := trunkDeclaration(dst)
	if err != nil {
		return fmt.Sprintf("%s: the source's trunk was not carried: %v", dst, err)
	}
	if heldRemote != "" {
		if heldRemote != name || heldBranch != "" && "refs/heads/"+heldBranch != ref {
			return fmt.Sprintf("%s: the source's trunk %s on %s was not carried: the clone already declares another, and a declaration is never replaced", dst, ref, name)
		}
		return fmt.Sprintf("%s: trunk %s on %s, already declared", dst, ref, name)
	}
	var done []string
	for _, kv := range [][2]string{{"fab.trunkRef", ref}, {"fab.trunkRemote", name}} {
		if rc, _, e := cloneGit(dst, "config", "--local", kv[0], kv[1]); rc != 0 {
			for _, key := range done {
				cloneGit(dst, "config", "--local", "--unset-all", key)
			}
			return fmt.Sprintf("%s: the source's trunk was not carried: git config --local %s %s did not take: %s; nothing this call wrote is kept",
				dst, kv[0], kv[1], firstLine(e))
		}
		done = append(done, kv[0])
	}
	return fmt.Sprintf("%s: trunk %s on %s, carried from %s (git config fab.trunkRef / fab.trunkRemote)", dst, ref, name, source)
}

// armWorkClone uses the same fleet-owned installer as install-guard: the estate's live fleetd (fleetd commit-guard install).
// A source declaration makes arming mandatory; the source does not choose the executable.
func armWorkClone(dst string, out, errw io.Writer) int {
	fleetd, err := guardFleetd()
	if err != nil {
		fmt.Fprintf(errw, "fab work clone: %v\n", err)
		return 1
	}
	rc := guardInstallRun([]string{fleetd, "commit-guard", "install", "--repo", dst, "--apply", "--profile", "leak"}, out, errw)
	if rc != 0 {
		fmt.Fprintf(errw, "fab work clone: the fleet guard installer exited %d\n", rc)
	}
	return rc
}

// workCloneView births a view: the retained mirror, REV resolved there, a shared sparse no-checkout clone of it detached
// at that commit with origin's URL.
func workCloneView(src, dst, rev, release string, out, errw io.Writer) int {
	mirror, why := retainedMirror(src, release)
	if why != "" {
		fmt.Fprintln(errw, "fab work clone: the view's retained store is unavailable: "+why)
		return 1
	}
	// The mirror stores origin's branches under refs/heads, where a normal clone shows them as origin/<branch>.
	revision := rev
	if strings.HasPrefix(rev, "origin/") {
		revision = "refs/heads/" + strings.TrimPrefix(rev, "origin/")
	}
	rc, tip, e := cloneGit("", "--git-dir="+mirror.Path, "rev-parse", "--verify", "--end-of-options", revision+"^{commit}")
	if rc != 0 {
		fmt.Fprintln(errw, "fab work clone: the view revision is not in the retained store; push it to origin first: "+e)
		return 1
	}
	if err := publishWorkCloneView(dst, workCloneMounts, func(checkout string) error {
		if rc, _, why := cloneGit("", "clone", "-q", "--shared", "--no-checkout", mirror.Path, checkout); rc != 0 {
			return fmt.Errorf("git clone: %s", why)
		}
		for _, args := range [][]string{{"remote", "set-url", "origin", mirror.URL}, {"sparse-checkout", "set", "--cone"}, {"checkout", "-q", "--detach", tip}} {
			if rc, _, why := cloneGit(checkout, args...); rc != 0 {
				return fmt.Errorf("git %s: %s", args[0], why)
			}
		}
		if rc, head, _ := cloneGit(checkout, "rev-parse", "--verify", "HEAD"); rc != 0 || head != tip {
			return errors.New("checked-out view HEAD did not verify")
		}
		return nil
	}); err != nil {
		fmt.Fprintf(errw, "fab work clone: the view failed for %s: %v\n", dst, err)
		return 1
	}
	fmt.Fprintf(out, "%s\t%s\n", dst, tip)
	return 0
}

// publishWorkCloneView never populates or cleans up the requested name. Its only write there is an atomic no-replace
// rename from private staging on the same filesystem.
func publishWorkCloneView(dst, mounts string, populate func(string) error) (result error) {
	parentName, name := filepath.Dir(dst), filepath.Base(dst)
	if name == "." || name == ".." || name == string(filepath.Separator) {
		return errors.New("a view needs a destination directory name")
	}
	parent, err := os.OpenFile(parentName, os.O_RDONLY|syscall.O_DIRECTORY, 0)
	if err != nil {
		return fmt.Errorf("open existing destination parent: %w", err)
	}
	defer parent.Close()
	info, err := parent.Stat()
	if err != nil {
		return err
	}
	if info.Mode().Perm()&0o022 != 0 && info.Mode()&os.ModeSticky == 0 {
		return errors.New("view destination parent is shared-writable without sticky protection")
	}
	// Use this process's live descriptors so Git subprocesses can use the same paths without inheriting the FDs.
	parentPath := fmt.Sprintf("/proc/%d/fd/%d", os.Getpid(), parent.Fd())
	realParent, err := os.Readlink(parentPath)
	if err != nil || !filepath.IsAbs(realParent) {
		return errors.New("cannot resolve the opened view destination parent")
	}
	if kind := volatileMount(filepath.Join(realParent, name), mounts); kind != "" {
		return fmt.Errorf("view destination parent is on a RAM-backed %s mount", kind)
	}
	if _, err := os.Lstat(filepath.Join(parentPath, name)); err == nil {
		return errors.New("view destination already exists; nothing replaced")
	} else if !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("check destination: %w", err)
	}
	prefix := ".fab-view-stage-"
	if strings.HasPrefix(name, prefix) {
		prefix = ".fab-view-private-"
	}
	stageName, err := os.MkdirTemp(parentPath, prefix)
	if err != nil {
		return fmt.Errorf("create private view staging: %w", err)
	}
	stage, err := os.OpenFile(stageName, os.O_RDONLY|syscall.O_DIRECTORY|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return fmt.Errorf("open private view staging: %w", err)
	}
	defer stage.Close()
	stageInfo, err := stage.Stat()
	if err != nil || stageInfo.Mode().Perm()&0o077 != 0 {
		return errors.New("cannot establish private view staging")
	}
	const checkoutName = "checkout"
	checkout := fmt.Sprintf("/proc/%d/fd/%d/%s", os.Getpid(), stage.Fd(), checkoutName)
	defer func() {
		if result != nil {
			if err := os.RemoveAll(checkout); err != nil {
				result = errors.Join(result, fmt.Errorf("clean private view staging: %w", err))
			}
		}
		// Only rmdir the wrapper by name; recursive cleanup stays under the held stage descriptor.
		if current, err := os.Lstat(stageName); err == nil && os.SameFile(current, stageInfo) {
			_ = syscall.Rmdir(stageName)
		}
	}()
	if err := populate(checkout); err != nil {
		return err
	}
	if current, err := os.Stat(parentName); err != nil || !os.SameFile(current, info) {
		return errors.New("view destination parent changed before publication")
	}
	if err := renameWorkCloneView(stage, checkoutName, parent, name); err != nil {
		return fmt.Errorf("publish view without replacing destination: %w", err)
	}
	return nil
}

// Go 1.23's standard library has no no-replace rename. Use Linux renameat2 on the supported ABIs;
// an unknown ABI, kernel or filesystem refuses instead of falling back to an overwriting rename.
func renameWorkCloneView(from *os.File, old string, to *os.File, name string) error {
	if runtime.GOOS != "linux" {
		return syscall.ENOSYS
	}
	var renameat2 uintptr
	switch runtime.GOARCH {
	case "amd64":
		renameat2 = 316
	case "arm64":
		renameat2 = 276
	default:
		return syscall.ENOSYS
	}
	oldPath, err := syscall.BytePtrFromString(old)
	if err != nil {
		return err
	}
	newPath, err := syscall.BytePtrFromString(name)
	if err != nil {
		return err
	}
	const renameNoReplace = 1
	_, _, errno := syscall.Syscall6(renameat2, from.Fd(), uintptr(unsafe.Pointer(oldPath)), to.Fd(), uintptr(unsafe.Pointer(newPath)), renameNoReplace, 0)
	if errno != 0 {
		return errno
	}
	return nil
}

// retainedStore is the mirror fab mirror ensure --json names.
type retainedStore struct {
	Name string `json:"name"`
	Path string `json:"path"`
	URL  string `json:"url"`
}

// retainedMirror is the host's mirror of src as fab mirror ensure --repo SRC --json wrote it (this release's
// bin/fabc-client, the one writer), or why it is not at hand.
func retainedMirror(src, release string) (*retainedStore, string) {
	client := filepath.Join(release, "bin", "fabc-client")
	cmd := exec.Command(client, "mirror", "ensure", "--repo", src, "--json")
	cmd.Env = os.Environ()
	var stdout, stderr strings.Builder
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	rc := 0
	if err := cmd.Run(); err != nil {
		var exit *exec.ExitError
		if !errors.As(err, &exit) {
			return nil, fmt.Sprintf("%s: %v", client, err)
		}
		rc = exit.ExitCode()
	}
	var doc struct {
		Mirror *retainedStore `json:"mirror"`
		Lines  []string       `json:"lines"`
	}
	if err := json.Unmarshal([]byte(stdout.String()), &doc); err != nil {
		said := firstNonEmpty(strings.TrimSpace(stderr.String()), strings.TrimSpace(stdout.String()))
		if len(said) > 400 {
			said = said[:400]
		}
		return nil, fmt.Sprintf("fab mirror ensure answered rc %d with no JSON: %s", rc, said)
	}
	if rc != 0 || doc.Mirror == nil || doc.Mirror.Path == "" {
		if len(doc.Lines) == 0 {
			return nil, fmt.Sprintf("rc %d", rc)
		}
		return nil, strings.Join(doc.Lines, "; ")
	}
	return doc.Mirror, ""
}

func firstNonEmpty(values ...string) string {
	for _, v := range values {
		if v != "" {
			return v
		}
	}
	return ""
}

func firstLine(s string) string {
	line, _, _ := strings.Cut(s, "\n")
	return line
}
