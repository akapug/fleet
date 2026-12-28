package main

import (
	"bufio"
	"bytes"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"os"
	"os/exec"
	"path"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
)

// Tree is one tree's tracked content: the tip on disk, or the base the work lands onto, read through git.
type Tree interface {
	// Files lists the files under prefix (a folder or a file, repo-relative, slash-separated), sorted.
	Files(prefix string) ([]string, error)
	// Read returns a file's bytes, or an error wrapping fs.ErrNotExist when the tree does not hold it.
	Read(name string) ([]byte, error)
}

// filterPrefixSorted returns every path in the sorted slice files equal to p or under p+"/", in sorted order.
// Handles ASCII ordering where '-' (45) and '.' (46) sort before '/' (47) by checking p and p+"/" separately.
func filterPrefixSorted(files []string, p string) []string {
	if p == "" || p == "." {
		out := make([]string, len(files))
		copy(out, files)
		return out
	}
	var out []string
	if idx := sort.SearchStrings(files, p); idx < len(files) && files[idx] == p {
		out = append(out, p)
	}
	pfx := p + "/"
	lo := sort.SearchStrings(files, pfx)
	hi := lo
	for hi < len(files) && strings.HasPrefix(files[hi], pfx) {
		hi++
	}
	if hi > lo {
		out = append(out, files[lo:hi]...)
	}
	return out
}

// GitTree is one commit of the repository at Root.
type GitTree struct {
	Root, Rev string
	// renames, when set, keeps the renames git finds from Rev to the index: an edit preview asks for them once per
	// file and check, and each ask was one git process. nil asks git every time.
	renames *renameMemo
}

type renameMemo struct {
	once  sync.Once
	pairs []renamePair
	err   error
}

func (t GitTree) renamePairs() ([]renamePair, error) {
	if t.renames == nil {
		return renamePairs(t.Root, t.Rev)
	}
	t.renames.once.Do(func() { t.renames.pairs, t.renames.err = renamePairs(t.Root, t.Rev) })
	return t.renames.pairs, t.renames.err
}

type gitTreeKey struct{ root, rev string }

type gitTreeEntry struct {
	once    sync.Once
	err     error
	files   []string
	oids    map[string]string // path -> blob id: what the tree holds, and by which bytes
	mu      sync.RWMutex
	blobs   map[string][]byte
	batchMu sync.Mutex
}

type gitBatchProc struct {
	cmd    *exec.Cmd
	stdin  io.WriteCloser
	stdout io.ReadCloser
	out    *bufio.Reader
}

var (
	gitCacheMu sync.Mutex
	gitTrees   = map[gitTreeKey]*gitTreeEntry{}
	gitBatches = map[string]*gitBatchProc{}
)

func isFullHexSHA(s string) bool {
	if len(s) != 40 {
		return false
	}
	for i := 0; i < 40; i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}

func closeGitBatches() {
	gitCacheMu.Lock()
	procs := gitBatches
	gitBatches = map[string]*gitBatchProc{}
	gitCacheMu.Unlock()
	for _, p := range procs {
		_ = p.stdin.Close()
		if p.stdout != nil {
			_ = p.stdout.Close()
		}
		_ = p.cmd.Wait()
	}
}

func loadGitTreeEntry(root, rev string) (*gitTreeEntry, error) {
	key := gitTreeKey{root: root, rev: rev}
	gitCacheMu.Lock()
	e := gitTrees[key]
	if e == nil {
		e = &gitTreeEntry{blobs: map[string][]byte{}}
		gitTrees[key] = e
	}
	gitCacheMu.Unlock()
	e.once.Do(func() {
		out, err := git(root, "ls-tree", "-r", "-z", "--end-of-options", rev)
		if err != nil {
			e.err = err
			gitCacheMu.Lock()
			if gitTrees[key] == e {
				delete(gitTrees, key)
			}
			gitCacheMu.Unlock()
			return
		}
		e.oids = map[string]string{}
		for _, rec := range strings.Split(out, "\x00") {
			meta, name, ok := strings.Cut(rec, "\t")
			if f := strings.Fields(meta); ok && len(f) == 3 {
				e.oids[name] = f[2]
			}
		}
		e.files = sortedKeys(e.oids)
	})
	if e.err != nil {
		return nil, e.err
	}
	return e, nil
}

// preloadTree warms the blob cache for names in one streaming `git cat-file --batch` when t is a full-SHA GitTree.
// Callers still call t.Read(name) as usual; preloading replaces thousands of serialized IPC round-trips with one pass.
func preloadTree(t Tree, names []string) error {
	gt, ok := t.(GitTree)
	if !ok || !isFullHexSHA(gt.Rev) || len(names) == 0 {
		return nil
	}
	e, err := loadGitTreeEntry(gt.Root, gt.Rev)
	if err != nil {
		return err
	}
	e.batchMu.Lock()
	defer e.batchMu.Unlock()
	var missing []string
	seen := make(map[string]struct{}, len(names))
	e.mu.RLock()
	for _, name := range names {
		if e.oids[name] == "" {
			continue
		}
		if _, dup := seen[name]; dup {
			continue
		}
		if _, cached := e.blobs[name]; cached {
			continue
		}
		seen[name] = struct{}{}
		missing = append(missing, name)
	}
	e.mu.RUnlock()
	if len(missing) == 0 {
		return nil
	}
	specs := make([]string, len(missing))
	for i, name := range missing {
		specs[i] = gt.Rev + ":" + name
	}
	blobs, _, err := readGitBatchObjects(gt.Root, specs, false)
	if err != nil {
		return err
	}
	e.mu.Lock()
	for i, name := range missing {
		e.blobs[name] = blobs[i]
	}
	e.mu.Unlock()
	return nil
}

func readGitBatchEntry(r *bufio.Reader, spec string, allowMissing bool, kinds ...string) ([]byte, bool, error) {
	header, err := r.ReadString('\n')
	if err != nil {
		return nil, false, fmt.Errorf("git cat-file --batch header %s: %w", spec, err)
	}
	if allowMissing && strings.TrimRight(header, "\r\n") == spec+" missing" {
		return nil, false, nil
	}
	fields := strings.Fields(header)
	if len(fields) != 3 || !slices.Contains(append(kinds, "blob"), fields[1]) {
		return nil, false, fmt.Errorf("git cat-file --batch %s: unexpected header %q", spec, strings.TrimSpace(header))
	}
	size, err := strconv.Atoi(fields[2])
	if err != nil || size < 0 || size == math.MaxInt {
		return nil, false, fmt.Errorf("git cat-file --batch %s: bad size %q", spec, fields[2])
	}
	buf := make([]byte, size+1) // blob bytes followed by cat-file's trailing newline
	if _, err := io.ReadFull(r, buf); err != nil {
		return nil, false, fmt.Errorf("git cat-file --batch body %s: %w", spec, err)
	}
	if buf[size] != '\n' {
		return nil, false, fmt.Errorf("git cat-file --batch body %s: missing trailing newline", spec)
	}
	return buf[:size], true, nil
}

// readGitBatchObjects reads specs through one streaming `git cat-file --batch` invocation: blobs, and objects of the kinds named.
func readGitBatchObjects(root string, specs []string, allowMissing bool, kinds ...string) ([][]byte, []bool, error) {
	if len(specs) == 0 {
		return nil, nil, nil
	}
	for _, spec := range specs {
		if strings.ContainsAny(spec, "\r\n") {
			return nil, nil, fmt.Errorf("git cat-file --batch: newline in spec %q", spec)
		}
	}
	cmd := newGitCmd(root, "cat-file", "--batch")
	cmd.Stdin = strings.NewReader(strings.Join(specs, "\n") + "\n")
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, nil, err
	}
	if err := cmd.Start(); err != nil {
		_ = stdout.Close()
		return nil, nil, err
	}
	cleanup := func() {
		_ = stdout.Close()
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = cmd.Wait()
	}
	rd := bufio.NewReaderSize(stdout, 1<<20)
	out := make([][]byte, len(specs))
	present := make([]bool, len(specs))
	for i, spec := range specs {
		b, ok, err := readGitBatchEntry(rd, spec, allowMissing, kinds...)
		if err != nil {
			cleanup()
			if msg := strings.TrimSpace(stderr.String()); msg != "" {
				return nil, nil, fmt.Errorf("%v: %s", err, msg)
			}
			return nil, nil, err
		}
		out[i], present[i] = b, ok
	}
	if err := cmd.Wait(); err != nil {
		return nil, nil, fmt.Errorf("git cat-file --batch: %v: %s", err, strings.TrimSpace(stderr.String()))
	}
	return out, present, nil
}

func readGitBlobBatch(root, rev, name string) ([]byte, error) {
	if strings.ContainsAny(rev, "\r\n") || strings.ContainsAny(name, "\r\n") {
		return nil, fmt.Errorf("git cat-file --batch: newline in object spec %q", name)
	}
	gitCacheMu.Lock()
	defer gitCacheMu.Unlock()
	p := gitBatches[root]
	if p == nil {
		cmd := newGitCmd(root, "cat-file", "--batch")
		stdin, err := cmd.StdinPipe()
		if err != nil {
			return nil, fmt.Errorf("git cat-file --batch stdin: %w", err)
		}
		stdout, err := cmd.StdoutPipe()
		if err != nil {
			_ = stdin.Close()
			return nil, fmt.Errorf("git cat-file --batch stdout: %w", err)
		}
		if err := cmd.Start(); err != nil {
			_ = stdin.Close()
			_ = stdout.Close()
			return nil, fmt.Errorf("git cat-file --batch start: %w", err)
		}
		p = &gitBatchProc{cmd: cmd, stdin: stdin, stdout: stdout, out: bufio.NewReaderSize(stdout, 64*1024)}
		gitBatches[root] = p
	}
	drop := func() {
		_ = p.stdin.Close()
		if p.stdout != nil {
			_ = p.stdout.Close()
		}
		if p.cmd.Process != nil {
			_ = p.cmd.Process.Kill()
		}
		_ = p.cmd.Wait()
		delete(gitBatches, root)
	}
	spec := rev + ":" + name
	if _, err := io.WriteString(p.stdin, spec+"\n"); err != nil {
		drop()
		return nil, fmt.Errorf("git cat-file --batch write %s: %w", name, err)
	}
	b, found, err := readGitBatchEntry(p.out, spec, true)
	if err != nil {
		drop()
		return nil, err
	}
	if !found {
		return nil, fmt.Errorf("%s: %w", spec, fs.ErrNotExist)
	}
	return b, nil
}

func (t GitTree) Files(prefix string) ([]string, error) {
	if isFullHexSHA(t.Rev) {
		e, err := loadGitTreeEntry(t.Root, t.Rev)
		if err != nil {
			return nil, err
		}
		p := ""
		if prefix != "" {
			p = path.Clean(prefix)
		}
		return filterPrefixSorted(e.files, p), nil
	}
	// After --end-of-options, ls-tree takes the tree-ish followed directly by paths.
	args := []string{"ls-tree", "-r", "--name-only", "-z", "--end-of-options", t.Rev}
	if prefix != "" {
		args = append(args, prefix)
	}
	out, err := git(t.Root, args...)
	if err != nil {
		return nil, err
	}
	return parseNulPaths(out), nil
}

func (t GitTree) Read(name string) ([]byte, error) {
	if isFullHexSHA(t.Rev) {
		e, err := loadGitTreeEntry(t.Root, t.Rev)
		if err != nil {
			return nil, err
		}
		if e.oids[name] == "" {
			return nil, fmt.Errorf("%s:%s: %w", t.Rev, name, fs.ErrNotExist)
		}
		e.mu.RLock()
		cached, ok := e.blobs[name]
		e.mu.RUnlock()
		if ok {
			return cached, nil
		}
		b, err := readGitBlobBatch(t.Root, t.Rev, name)
		if err != nil {
			return nil, err
		}
		e.mu.Lock()
		e.blobs[name] = b
		e.mu.Unlock()
		return b, nil
	}
	// Absence is read from the tree listing, so a git that fails reads as an error, never as an empty base.
	listed, err := git(t.Root, "ls-tree", "--name-only", "-z", "--end-of-options", t.Rev, name)
	if err != nil {
		return nil, err
	}
	if strings.TrimSuffix(listed, "\x00") != name {
		return nil, fmt.Errorf("%s:%s: %w", t.Rev, name, fs.ErrNotExist)
	}
	out, err := git(t.Root, "cat-file", "blob", "--end-of-options", t.Rev+":"+name)
	return []byte(out), err
}

func newGitCmd(root string, args ...string) *exec.Cmd {
	cmd := exec.Command("git", append([]string{"-C", root}, args...)...)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	return cmd
}

func git(root string, args ...string) (string, error) {
	cmd := newGitCmd(root, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		return "", fmt.Errorf("git %s: %v: %s", strings.Join(args, " "), err, strings.TrimSpace(stderr.String()))
	}
	return string(out), nil
}

func parseNulPaths(out string) []string {
	var files []string
	for _, f := range strings.Split(out, "\x00") {
		if f != "" {
			files = append(files, f)
		}
	}
	sort.Strings(files)
	return files
}

func sortedKeys[V any](m map[string]V) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}

// commitTree is the tree of the commit rev names, an error where it names none.
func commitTree(root, rev string) (Tree, error) {
	sha, err := git(root, "rev-parse", "--verify", "--quiet", "--end-of-options", rev+"^{commit}")
	if err != nil {
		return nil, err
	}
	return GitTree{Root: root, Rev: strings.TrimSpace(sha)}, nil
}

// mainRef is the main branch the work goes to: base_env, then base_ref; empty for none.
func mainRef(s scanSettings) string {
	ref := s.BaseRef
	if env := os.Getenv(s.BaseEnv); s.BaseEnv != "" && env != "" {
		ref = env
	}
	if ref == "none" {
		return ""
	}
	return ref
}

// editBase is where an edit preview's ratchets start: the merge-base of HEAD and mainRef, so a red an earlier commit on the lane carried still shows at the next
// edit, as it will at the land. A checkout with no such main falls back to HEAD and says so.
func editBase(dir string, s scanSettings, w io.Writer) Tree {
	if main := mainRef(s); main != "" {
		args := []string{"merge-base", "--end-of-options", main + "^{commit}", "HEAD"}
		// In a merge not yet committed, what merges in is not this change's own: main is judged against both.
		if _, err := git(dir, "rev-parse", "-q", "--verify", "MERGE_HEAD"); err == nil {
			args = append(args, "MERGE_HEAD")
		}
		if out, err := git(dir, args...); err == nil {
			return GitTree{Root: dir, Rev: strings.TrimSpace(out)}
		}
	}
	fmt.Fprintln(w, "note: no merge-base of HEAD and the main ref; compared with HEAD")
	head, err := commitTree(dir, "HEAD")
	if err != nil {
		return nil
	}
	return head
}

// readOptional reads a file a tree may lack: ok is false only when the tree does not hold it.
func readOptional(t Tree, name string) (b []byte, ok bool, err error) {
	b, err = t.Read(name)
	if errors.Is(err, fs.ErrNotExist) {
		return nil, false, nil
	}
	return b, err == nil, err
}

// inAny reports whether a relative path passes through a folder of one of these names.
func inAny(rel string, dirs []string) bool {
	parts := strings.Split(rel, "/")
	for _, p := range parts[:len(parts)-1] {
		for _, d := range dirs {
			if p == d {
				return true
			}
		}
	}
	return false
}

// renamePair is one rename git itself finds between the base commit and the index. From is the path the base
// holds; To is the path the tip holds. A copy git did not record as a rename yields no pair at all.
type renamePair struct{ from, to string }

// The index holds HEAD's moves and the staged ones no commit records yet, which the commit hook judges. -l0: past
// 1,000 files git skips the search for edited renames without an exit code, and a release's worth of moved files
// then read as new ones. Unlimited took 1.4 s there. Request only renames and consume whole triples. A path
// starting with R (e.g. README) is never a status, even immediately before a rename.
func renamePairs(root, baseRev string) ([]renamePair, error) {
	out, err := git(root, "diff-index", "--cached", "--no-ext-diff", "--name-status", "-M", "-l0", "--diff-filter=R", "-z", "--end-of-options", baseRev, "--")
	if err != nil {
		return nil, err
	}
	var pairs []renamePair
	fields := strings.Split(out, "\x00")
	for len(fields) > 1 {
		if len(fields) < 4 || !strings.HasPrefix(fields[0], "R") || fields[1] == "" || fields[2] == "" {
			return nil, fmt.Errorf("malformed rename record in git diff-index")
		}
		pairs = append(pairs, renamePair{from: fields[1], to: fields[2]})
		fields = fields[3:]
	}
	return pairs, nil
}
