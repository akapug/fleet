package main


import (
	"crypto/sha256"
	"encoding/base32"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabsettings"
	"github.com/akapug/fleet/client/internal/jobroot"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// The words routewrap.py names (VERBS, READS, NODE_READS, SELF_READS), the files and keys it reads.
var (
	routeDispatchVerbs = []string{"test", "build", "job", "run", "jest", "js", "vitest"}
	routeJobReads      = []string{"status", "tail", "kill", "artifacts", "log", "logs"}
	routeNodeReads     = []string{"capacity", "nodes"}
	routeSelfReads     = []string{"whoami"}
	routeReadForms     = []string{"config", "job", "capacity"}
	fabdProjectID      = regexp.MustCompile(`^prj_[0-9a-f]+$`)
	routeRouted        = []string{"test", "land"}
	routeNotProjects   = []string{"_global"}
	fabdJobID          = regexp.MustCompile(`^job_[0-9a-f]{24}$`)
	fabdAtom           = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)
	engineStep      = regexp.MustCompile(`FAB_GATESLICE_LEAKS=fail timeout ([0-9]+) ([A-Za-z0-9_./+-]+) "\$FAB_AUDIT_ENGINE" --serial "\$1"( >"\$2/\$1\.log" 2>&1; rc=\$\?;)`)
	runnerWord      = regexp.MustCompile(`^[A-Za-z0-9_./=:+,-]+$`)
	remoteSCP       = regexp.MustCompile(`^[\w.+-]+@([^:]+):(.+)$`)
	remoteScheme    = regexp.MustCompile(`^(?:https?|ssh|git)://`)
	routePartialEnv = []string{"FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"}
)

const (
	routeClientFile    = "fabd-client.json"
	routeOnboardedFile = "fabd-onboarded.json"
	routeKey           = "fabd.route"
	clientRootKey      = "fabd.client_root"
	boxRootKey         = "fabd.box_client_root"
	namePrefixKey      = "fabd.reserved_project_prefix"
	moduleRunnerKey    = "fabd.module_runner"
	boundMaxKey        = "routewrap.job_root_bound_max"
	engineMark         = `"$FAB_AUDIT_ENGINE"`
	engineModuleRun    = engineMark + ` --serial "$1"`
	// The project a dispatch from a checkout of no registered project runs as.
	unregisteredProject = "scratch"
	// Roots a job read asks at once while it looks for the one that holds the job.
	probeWorkers   = 4
	projectHops    = 4
	onboardTimeout = 60 * time.Second
	nodePinTimeout = 10 * time.Second
	// The job-root probe's fast window and its patience for a root that only went silent (routewrap.py
	// JOB_ROOT_PROBE_TIMEOUT_S, JOB_ROOT_PROBE_PATIENCE_S); the binding bound is a fab setting.
	probeFast     = 1500 * time.Millisecond
	probePatience = 30 * time.Second
)

// routeState is one resolution's reads: the release tree, the two homes, and the fab settings read once each.
type routeState struct {
	tree, fabHome, registry string
	settings                *fabsettings.Reader
	frontRegOnce            sync.Once
	frontReg                []registryRecord
	frontRegErr             error
}

func newRouteState(release string) (*routeState, error) {
	tree, err := filepath.EvalSymlinks(release)
	if err != nil {
		return nil, fmt.Errorf("this release (%s) does not resolve: %v", release, err)
	}
	fab, err := envhome.FabHome()
	if err != nil {
		return nil, err
	}
	registry, err := envhome.RegistryPath()
	if err != nil {
		return nil, err
	}
	return &routeState{tree: tree, fabHome: fab, registry: registry, settings: fabsettings.New(tree, fab)}, nil
}

func (s *routeState) setting(key, project string) (any, error) {
	return s.settings.Setting(key, project)
}

func (s *routeState) text(key, project string) (string, error) {
	value, err := s.setting(key, project)
	if err != nil {
		return "", err
	}
	text, _ := value.(string)
	return text, nil
}

// ---------------------------------------------------------------------------------------- projects, roots and records

// rootOf is routeread.py root_of: the project's fabd.client_root, else <fab home>/<project>/fabd-client; "" for no project
// and no host setting.
func (s *routeState) rootOf(project string) (string, error) {
	named, err := s.text(clientRootKey, project)
	if err != nil {
		return "", err
	}
	if named != "" {
		return expandUser(named), nil
	}
	if project == "" {
		return "", nil
	}
	return filepath.Join(s.fabHome, project, "fabd-client"), nil
}

// boxRoot is routeread.py box_root.
func (s *routeState) boxRoot() (string, error) {
	named, err := s.text(boxRootKey, "")
	if err != nil {
		return "", err
	}
	if named != "" {
		return expandUser(named), nil
	}
	return filepath.Join(s.fabHome, envhome.Global, "fabd-client"), nil
}

func holdsClient(root string) bool {
	if root == "" {
		return false
	}
	info, err := os.Stat(filepath.Join(root, routeClientFile))
	return err == nil && info.Mode().IsRegular()
}

// recordedName is routeread.py recorded_name: the fabd project the box root onboarded a project as, "" when none.
func (s *routeState) recordedName(project, root string) (string, error) {
	raw, err := os.ReadFile(filepath.Join(s.fabHome, project, routeOnboardedFile))
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	if err != nil {
		return "", fmt.Errorf("onboarding record for %s does not read (%v)", project, err)
	}
	var held map[string]any
	if err := json.Unmarshal(raw, &held); err != nil {
		return "", fmt.Errorf("onboarding record for %s does not read (%v)", project, err)
	}
	if held == nil {
		return "", fmt.Errorf("onboarding record for %s must be an object", project)
	}
	if at, _ := held["root"].(string); at != realPath(root) {
		return "", nil
	}
	name, _ := held["project"].(string)
	if !fabdAtom.MatchString(name) {
		return "", fmt.Errorf("onboarding record for %s holds no valid fabd project", project)
	}
	return name, nil
}

// projectFiles is routewrap.py project_files: <fab home>/*/TAIL and <fab home>/.*/TAIL that exist.
func (s *routeState) projectFiles(tail ...string) []string {
	var out []string
	for _, pattern := range []string{"*", ".*"} {
		hits, _ := filepath.Glob(filepath.Join(append([]string{s.fabHome, pattern}, tail...)...))
		for _, hit := range hits {
			dir := hit
			for range tail {
				dir = filepath.Dir(dir)
			}
			if base := filepath.Base(dir); base == "." || base == ".." {
				continue
			}
			out = append(out, hit)
		}
	}
	return out
}

type registryRecord struct {
	key, name, path string
}

func (s *routeState) registered() ([]registryRecord, error) {
	raw, err := os.ReadFile(s.registry)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if errors.Is(err, os.ErrPermission) {
		return s.registeredViaFront(err)
	}
	if err != nil {
		return nil, err
	}
	var doc struct {
		Projects map[string]any `json:"projects"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, fmt.Errorf("%s does not read: %v", s.registry, err)
	}
	keys := make([]string, 0, len(doc.Projects))
	for key := range doc.Projects {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	var out []registryRecord
	for _, key := range keys {
		rec, ok := doc.Projects[key].(map[string]any)
		if !ok || rec["kind"] != "git" || fabd.Truthy(rec["retired"]) {
			continue
		}
		name, _ := rec["name"].(string)
		if name == "" {
			name = key
		}
		path, _ := rec["path"].(string)
		out = append(out, registryRecord{key: key, name: name, path: path})
	}
	return out, nil
}

func (s *routeState) registeredViaFront(permErr error) ([]registryRecord, error) {
	s.frontRegOnce.Do(func() {
		socket, sockErr := resolveFrontSocketForTree(s.tree)
		if sockErr != nil || socket == "" {
			s.frontRegErr = fmt.Errorf("%w (no fleetd.sock resolved for isolated project lookup: %v)", permErr, sockErr)
			return
		}
		keyPath := chatKeyPath("")
		if keyPath == "" {
			s.frontRegErr = fmt.Errorf("%w (no seat key for isolated project lookup over fleetd.sock)", permErr)
			return
		}
		key, err := seatkey.Load(keyPath)
		if err != nil {
			s.frontRegErr = fmt.Errorf("%w (seat key load for fleetd.sock failed: %v)", permErr, err)
			return
		}
		cwd, _ := os.Getwd()
		conn, err := sock.DialKey(socket, 5*time.Second, key)
		if err != nil {
			s.frontRegErr = fmt.Errorf("%w (fleetd.sock dial failed: %v)", permErr, err)
			return
		}
		defer conn.Close()
		resp, err := conn.Call(proto.Request{
			Op: "cli.run",
			Fields: map[string]any{
				"words":   []string{"projects", "list", "--git-only", "--json"},
				"cwd":     cwd,
				"session": chatSession(),
			},
		}, 5*time.Second)
		if err != nil {
			s.frontRegErr = fmt.Errorf("%w (fleetd.sock projects list failed: %v)", permErr, err)
			return
		}
		if !resp.OK {
			s.frontRegErr = fmt.Errorf("%w (fleetd.sock projects list refused: %s)", permErr, resp.Text())
			return
		}
		var answer cliAnswer
		if err := json.Unmarshal(resp.Data, &answer); err != nil {
			s.frontRegErr = fmt.Errorf("%w (fleetd.sock projects list answer unreadable: %v)", permErr, err)
			return
		}
		if answer.RC != 0 {
			s.frontRegErr = fmt.Errorf("%w (fleetd.sock projects list exited %d)", permErr, answer.RC)
			return
		}
		var rows []struct {
			Name string `json:"name"`
			Path string `json:"path"`
		}
		if err := json.Unmarshal([]byte(strings.Join(answer.Lines, "\n")), &rows); err != nil {
			s.frontRegErr = fmt.Errorf("%w (fleetd.sock projects list JSON invalid: %v)", permErr, err)
			return
		}
		out := make([]registryRecord, 0, len(rows))
		for _, row := range rows {
			if row.Name == "" {
				continue
			}
			out = append(out, registryRecord{key: row.Name, name: row.Name, path: row.Path})
		}
		sort.Slice(out, func(i, j int) bool { return out[i].key < out[j].key })
		s.frontReg = out
	})
	return s.frontReg, s.frontRegErr
}

// namedProjectKnown reports whether a named --project is one the registry knows. A read of an
// unknown name answers "no project named X; known: ..." with exit 2 and writes nothing; it never
// onboards. A call that names no project is not checked here: it falls to the unregistered
// project and onboards that, as before (the first fab test in a new repository still onboards).
func (s *routeState) namedProjectKnown(project string) (bool, error) {
	records, err := s.registered()
	if err != nil {
		return false, err
	}
	// No list (another machine, a new user): nothing to compare with, so fabd answers.
	if len(records) == 0 {
		return true, nil
	}
	for _, rec := range records {
		if rec.name == project {
			return true, nil
		}
	}
	var authored struct {
		Projects map[string]struct{ Aliases []string } `json:"projects"`
	}
	raw, err := os.ReadFile(filepath.Join(s.fabHome, "_global", "registry-authored.json"))
	if err == nil && json.Unmarshal(raw, &authored) == nil {
		for _, rec := range authored.Projects {
			if slices.Contains(rec.Aliases, project) {
				return true, nil
			}
		}
	}
	return false, nil
}

// knownProjectNames lists the registry's project names for a refusal's "known:" tail.
func (s *routeState) knownProjectNames() []string {
	records, err := s.registered()
	if err != nil {
		return nil
	}
	names := make([]string, 0, len(records))
	for _, rec := range records {
		names = append(names, rec.name)
	}
	return names
}

func (s *routeState) readRefusesUnknownProject(args []string) bool {
	if !slices.Contains(routeReadForms, args[0]) {
		return false
	}
	named := flagValue(args, "project")
	if named == "" {
		for _, w := range args {
			if v, ok := strings.CutPrefix(w, "--project="); ok {
				named = v
				break
			}
		}
	}
	// A project id is never refused here: the registry carries no ids, so fabd itself answers for it. The release
	// follower names its project so.
	if named == "" || fabdProjectID.MatchString(named) || slices.Contains(routeNotProjects, named) {
		return false
	}
	known, err := s.namedProjectKnown(named)
	if err != nil || known {
		return false
	}
	routeRefuse(2, "fab: no project named %s; known: %s", named, strings.Join(s.knownProjectNames(), ", "))
	return true
}

// pathResolver memoizes realPath across directory prefixes so resolving many sibling paths
// (such as every entry in registry.json) stats each shared ancestor once instead of once per path.
type pathResolver struct {
	cache map[string]cachedRealPath
}

type cachedRealPath struct {
	path   string
	exists bool
}

func newPathResolver() *pathResolver {
	return &pathResolver{cache: map[string]cachedRealPath{}}
}

func (r *pathResolver) real(path string) string {
	abs, err := filepath.Abs(path)
	if err != nil {
		return path
	}
	return r.eval(filepath.Clean(abs)).path
}

func (r *pathResolver) eval(clean string) cachedRealPath {
	if got, ok := r.cache[clean]; ok {
		return got
	}
	parent := filepath.Dir(clean)
	if parent == clean {
		res := cachedRealPath{path: clean, exists: true}
		r.cache[clean] = res
		return res
	}
	rp := r.eval(parent)
	if !rp.exists {
		res := cachedRealPath{path: clean, exists: false}
		r.cache[clean] = res
		return res
	}
	joined := filepath.Join(rp.path, filepath.Base(clean))
	info, err := os.Lstat(joined)
	if err != nil {
		res := cachedRealPath{path: clean, exists: false}
		r.cache[clean] = res
		return res
	}
	if info.Mode()&os.ModeSymlink == 0 {
		res := cachedRealPath{path: joined, exists: true}
		r.cache[clean] = res
		return res
	}
	resolved, err := filepath.EvalSymlinks(joined)
	if err != nil {
		res := cachedRealPath{path: clean, exists: false}
		r.cache[clean] = res
		return res
	}
	res := cachedRealPath{path: resolved, exists: true}
	r.cache[clean] = res
	return res
}

// projectOf is routeread.py project_of: the registered project this checkout, linked worktree or unambiguous remote
// serves, followed up to projectHops clones of local checkouts; "" for none.
func (s *routeState) projectOf(root string) (string, error) {
	records, err := s.registered()
	if err != nil {
		return "", err
	}
	resolver := newPathResolver()
	here := resolver.real(root)
	hop0Common := commonGitDir(here)
	hop0Parent := ""
	if hop0Common != "" && filepath.Base(hop0Common) == ".git" {
		hop0Parent = filepath.Dir(hop0Common)
	}
	type checkout struct{ real, name string }
	checkouts := make([]checkout, 0, len(records))
	seen := make(map[string]bool, len(records))
	commonHit := ""
	for _, rec := range records {
		if rec.path == "" {
			continue
		}
		real := resolver.real(rec.path)
		if !seen[real] {
			seen[real] = true
			if real == here {
				return rec.name, nil
			}
			if commonHit == "" && hop0Parent != "" && real == hop0Parent {
				commonHit = rec.name
			}
			checkouts = append(checkouts, checkout{real, rec.name})
		}
	}
	if commonHit != "" {
		return commonHit, nil
	}
	find := func(real string) (string, bool) {
		for _, c := range checkouts {
			if c.real == real {
				return c.name, true
			}
		}
		return "", false
	}
	for hop := 0; hop < projectHops; hop++ {
		var common string
		if hop == 0 {
			common = hop0Common
		} else {
			if name, ok := find(here); ok {
				return name, nil
			}
			common = commonGitDir(here)
			if common != "" && filepath.Base(common) == ".git" {
				if name, ok := find(filepath.Dir(common)); ok {
					return name, nil
				}
			}
		}
		url := ""
		if common != "" {
			url = originURL(common)
		}
		norm := normalizeRemote(url)
		if norm == "" {
			return "", nil
		}
		var same []string
		for _, c := range checkouts {
			if info, err := os.Stat(c.real); err == nil && info.IsDir() && projectIdentity(c.real) == norm {
				same = append(same, c.name)
			}
		}
		if len(same) == 0 && filepath.IsAbs(norm) {
			here = norm
			continue
		}
		if len(same) > 0 && !slices.ContainsFunc(same, func(n string) bool { return n != same[0] }) {
			return same[0], nil
		}
		return "", nil
	}
	return "", nil
}

func commonGitDir(root string) string {
	dot := filepath.Join(realPath(root), ".git")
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
	raw, err := readHead(dot, 4096)
	if err != nil || !strings.HasPrefix(raw, "gitdir: ") {
		return ""
	}
	gitdir := strings.TrimSpace(strings.SplitN(strings.TrimPrefix(raw, "gitdir: "), "\n", 2)[0])
	if !filepath.IsAbs(gitdir) {
		gitdir = filepath.Join(filepath.Dir(dot), gitdir)
	}
	gitdir = realPath(gitdir)
	if rel, err := readHead(filepath.Join(gitdir, "commondir"), 4096); err == nil {
		return realPath(filepath.Join(gitdir, strings.TrimSpace(rel)))
	}
	return gitdir
}

func readHead(path string, n int) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	buf := make([]byte, n)
	got, err := f.Read(buf)
	if err != nil && got == 0 {
		return "", err
	}
	return string(buf[:got]), nil
}

// originURL is gitident.py _origin_url: remote.origin.url from <common>/config.
func originURL(common string) string {
	raw, err := os.ReadFile(filepath.Join(common, "config"))
	if err != nil {
		return ""
	}
	wanted := false
	for _, line := range strings.Split(string(raw), "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "[") {
			wanted = line == `[remote "origin"]`
			continue
		}
		if name, value, _ := strings.Cut(line, "="); wanted && strings.TrimSpace(name) == "url" {
			return strings.TrimSpace(value)
		}
	}
	return ""
}

// normalizeRemote is gitident.py _normalize_remote.
func normalizeRemote(url string) string {
	u := strings.TrimSpace(url)
	if u == "" {
		return ""
	}
	u = remoteScheme.ReplaceAllString(u, "")
	if m := remoteSCP.FindStringSubmatch(u); m != nil {
		u = m[1] + "/" + m[2]
	}
	if at := strings.LastIndex(u, "@"); at >= 0 {
		u = u[at+1:]
	}
	if strings.HasPrefix(u, "/") || strings.HasPrefix(u, ".") || strings.HasPrefix(u, "~") {
		u = realPath(expandUser(u))
	}
	u = strings.TrimRight(u, "/")
	u = strings.TrimSuffix(u, ".git")
	return strings.ToLower(u)
}

// projectIdentity is gitident.py project_identity.
func projectIdentity(root string) string {
	real := realPath(root)
	common := commonGitDir(real)
	if common != "" {
		if norm := normalizeRemote(originURL(common)); norm != "" {
			return norm
		}
		return common
	}
	return real
}

// realPath is os.path.realpath: symlinks resolved where the path exists, the absolute path where it does not.
func realPath(path string) string {
	abs, err := filepath.Abs(path)
	if err != nil {
		return path
	}
	if real, err := filepath.EvalSymlinks(abs); err == nil {
		return real
	}
	return abs
}

// expandUser is os.path.expanduser over HOME.
func expandUser(path string) string {
	if !strings.HasPrefix(path, "~") {
		return path
	}
	name, rest, _ := strings.Cut(path[1:], "/")
	home := os.Getenv("HOME")
	if name != "" {
		u, err := user.Lookup(name)
		if err != nil {
			return path
		}
		home = u.HomeDir
	}
	if home == "" {
		return path
	}
	return filepath.Join(home, rest)
}

// repoOf is routewrap.py repo_of: the toplevel of the checkout the line names by --repo (before --), else the working
// directory's; "" outside a checkout.
func repoOf(args []string) string {
	here := "."
	for i, word := range args {
		if word == "--" {
			break
		}
		if word == "--repo" && i+1 < len(args) {
			here = args[i+1]
		} else if v, ok := strings.CutPrefix(word, "--repo="); ok {
			here = v
		}
	}
	if top, ok := gitTopLevel(here); ok {
		return top
	}
	out, err := exec.Command("git", "-C", here, "rev-parse", "--show-toplevel").Output()
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(out))
}

var gitOverrideEnv = []string{
	"GIT_DIR",
	"GIT_WORK_TREE",
	"GIT_COMMON_DIR",
	"GIT_CEILING_DIRECTORIES",
	"GIT_DISCOVERY_ACROSS_FILESYSTEM",
	"GIT_ALTERNATE_OBJECT_DIRECTORIES",
}

func statDevice(info os.FileInfo) (uint64, bool) {
	st, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		return 0, false
	}
	return uint64(st.Dev), true
}

// gitConfigDefaultWorktree checks that a .git/config file does not override core.bare, core.worktree,
// or include external files that might do so. Any uncertainty returns false so git itself decides.
func gitConfigDefaultWorktree(configPath string) bool {
	raw, err := os.ReadFile(configPath)
	if errors.Is(err, os.ErrNotExist) {
		return true
	}
	if err != nil {
		return false
	}
	inCore := false
	for _, line := range strings.Split(string(raw), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") || strings.HasPrefix(line, ";") {
			continue
		}
		if strings.HasPrefix(line, "[") {
			lower := strings.ToLower(line)
			if strings.HasPrefix(lower, "[include]") || strings.HasPrefix(lower, "[includeif") {
				return false
			}
			inCore = lower == "[core]"
			continue
		}
		if !inCore {
			continue
		}
		name, val, hasEq := strings.Cut(line, "=")
		key := strings.ToLower(strings.TrimSpace(name))
		if key == "worktree" {
			return false
		}
		if key == "bare" {
			if !hasEq {
				return false
			}
			if idx := strings.IndexAny(val, "#;"); idx >= 0 {
				val = val[:idx]
			}
			if strings.ToLower(strings.TrimSpace(val)) != "false" {
				return false
			}
		}
	}
	return true
}

// gitTopLevel resolves `git -C dir rev-parse --show-toplevel` in-process for ordinary checkouts and linked
// worktrees, returning ok=false to fall back to git on overrides, symlinks, bare repos, or mount crossings.
func gitTopLevel(dir string) (string, bool) {
	if dir == "" {
		return "", false
	}
	for _, name := range gitOverrideEnv {
		if _, set := os.LookupEnv(name); set {
			return "", false
		}
	}
	abs, err := filepath.Abs(dir)
	if err != nil {
		return "", false
	}
	real, err := filepath.EvalSymlinks(abs)
	if err != nil {
		return "", false
	}
	startInfo, err := os.Stat(real)
	if err != nil || !startInfo.IsDir() {
		return "", false
	}
	startDev, haveDev := statDevice(startInfo)
	cur := real
	for {
		if filepath.Base(cur) == ".git" {
			return "", false
		}
		dot := filepath.Join(cur, ".git")
		linfo, err := os.Lstat(dot)
		if err == nil {
			if linfo.Mode()&os.ModeSymlink != 0 {
				return "", false
			}
			if linfo.IsDir() {
				if _, herr := os.Stat(filepath.Join(dot, "HEAD")); herr != nil {
					return "", false
				}
				if !gitConfigDefaultWorktree(filepath.Join(dot, "config")) {
					return "", false
				}
				return cur, true
			}
			if linfo.Mode().IsRegular() {
				raw, rerr := readHead(dot, 4096)
				if rerr != nil || !strings.HasPrefix(raw, "gitdir: ") {
					return "", false
				}
				gitdir := strings.TrimSpace(strings.SplitN(strings.TrimPrefix(raw, "gitdir: "), "\n", 2)[0])
				if gitdir == "" {
					return "", false
				}
				if !filepath.IsAbs(gitdir) {
					gitdir = filepath.Join(cur, gitdir)
				}
				if _, herr := os.Stat(filepath.Join(gitdir, "HEAD")); herr != nil {
					return "", false
				}
				if !gitConfigDefaultWorktree(filepath.Join(gitdir, "config")) {
					return "", false
				}
				return cur, true
			}
			return "", false
		}
		if !errors.Is(err, os.ErrNotExist) {
			return "", false
		}
		if _, herr := os.Stat(filepath.Join(cur, "HEAD")); herr == nil {
			if oinfo, oerr := os.Stat(filepath.Join(cur, "objects")); oerr == nil && oinfo.IsDir() {
				return "", false
			}
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return "", true
		}
		if haveDev {
			pinfo, perr := os.Stat(parent)
			if perr != nil {
				return "", false
			}
			if pdev, pok := statDevice(pinfo); !pok || pdev != startDev {
				return "", false
			}
		}
		cur = parent
	}
}

// flagValue is routewrap.py flag_value: the word after --NAME.
func flagValue(args []string, name string) string {
	for i, word := range args {
		if word == "--"+name && i+1 < len(args) {
			return args[i+1]
		}
	}
	return ""
}

// isConfigRead reports whether a `fab config ...` call is read-only (`get` or bare `fab config`),
// so binding a known project through the box root never triggers `project.onboard`.
func isConfigRead(args []string) bool {
	if len(args) == 0 || args[0] != "config" {
		return false
	}
	for i := 1; i < len(args); i++ {
		w := args[i]
		if w == "--" {
			break
		}
		if strings.HasPrefix(w, "--") {
			if !strings.Contains(w, "=") && i+1 < len(args) {
				i++
			}
			continue
		}
		return w == "get"
	}
	return true
}

// ------------------------------------------------------------------------------------------------- binding a project

// fabdName is routewrap.py fabd_name: a NEW enrollment's fabd project name.
func (s *routeState) fabdName(project string) (string, error) {
	sum := sha256.Sum256([]byte(project))
	digest := strings.ToLower(strings.TrimRight(base32.StdEncoding.EncodeToString(sum[:]), "="))
	prefix, err := s.text(namePrefixKey, "")
	if err != nil {
		return "", err
	}
	if !fabdAtom.MatchString(prefix) || !fabdAtom.MatchString(prefix+digest) {
		return "", fmt.Errorf("%s must be an ATOM prefix that leaves room for a full SHA-256 digest", namePrefixKey)
	}
	if fabdAtom.MatchString(project) && !strings.HasPrefix(project, prefix) {
		return project, nil
	}
	return prefix + digest, nil
}

// boxName is routewrap.py box_name: the recorded name, else a new one no sibling record already holds.
func (s *routeState) boxName(project, root string) (string, error) {
	held, err := s.recordedName(project, root)
	if err != nil || held != "" {
		return held, err
	}
	name, err := s.fabdName(project)
	if err != nil {
		return "", err
	}
	others := map[string]bool{}
	for _, mark := range s.projectFiles(routeOnboardedFile) {
		others[filepath.Base(filepath.Dir(mark))] = true
	}
	records, err := s.registered()
	if err != nil {
		return "", err
	}
	for _, rec := range records {
		others[rec.name] = true
	}
	names := make([]string, 0, len(others))
	for other := range others {
		names = append(names, other)
	}
	sort.Strings(names)
	for _, other := range names {
		if other == project {
			continue
		}
		if held, err := s.recordedName(other, root); err != nil {
			return "", err
		} else if held == name {
			return "", fmt.Errorf("fabd project %s is already recorded for %s on this box; %s was not enrolled", name, other, project)
		}
	}
	return name, nil
}

// onboard is routewrap.py onboard: fabd's idempotent project.onboard through the box root, its record written after.
// Each answer as routewrap.py took it: a new onboarding ({"onboarded": true}) and fabd's no-op for a project this caller
// already holds ({"unchanged": "...: already onboarded: ..."}, which fabd.Call returns as *fabd.Unchanged) both admit the
// call and write the record (onboarded false for the no-op, as bool(reply.get("onboarded")) read it); a refusal names
// fabd's reason; any other failure says nothing was sent.
func (s *routeState) onboard(project, root, name string) string {
	binding, err := fabd.Bind(root)
	if err != nil {
		return fmt.Sprintf("the fabd the box root %s binds did not onboard %s (%v); nothing was sent", root, project, err)
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "project.onboard", Fields: map[string]any{"project": name, "repo": name}},
		"", onboardTimeout)
	var refused *fabd.Refused
	var already *fabd.Unchanged
	if errors.As(err, &refused) && refused.Code == "FORBIDDEN" && name == project {
		if said := frontOnboard(project); said != "" {
			return fmt.Sprintf("fabd refused to onboard %s through the box root %s: %v\n%s", project, root, refused, said)
		}
		refused = nil
		reply, err = fabd.Call(binding, proto.Request{Op: "project.onboard", Fields: map[string]any{"project": name, "repo": name}},
			"", onboardTimeout)
	}
	if errors.As(err, &refused) {
		return fmt.Sprintf("fabd refused to onboard %s through the box root %s: %v", project, root, refused)
	}
	if errors.As(err, &already) {
		reply, err = map[string]any{"unchanged": already.Line}, nil
	}
	if err != nil {
		return fmt.Sprintf("the fabd the box root %s binds did not onboard %s (%v); nothing was sent", root, project, err)
	}
	mark := filepath.Join(s.fabHome, project, routeOnboardedFile)
	doc, _ := json.Marshal(map[string]any{"root": realPath(root), "project": name,
		"t": float64(time.Now().UnixNano()) / 1e9, "onboarded": fabd.Truthy(reply["onboarded"])})
	if os.MkdirAll(filepath.Dir(mark), 0o755) == nil {
		if tmp, err := os.CreateTemp(filepath.Dir(mark), ".onboarded-"); err == nil {
			_, werr := tmp.Write(doc)
			cerr := tmp.Close()
			if werr != nil || cerr != nil || os.Rename(tmp.Name(), mark) != nil {
				os.Remove(tmp.Name())
			}
		}
	}
	return ""
}

// resolve is routewrap.py resolve: (root, the binding it is used under, refusal) for a project's call.
func (s *routeState) resolve(project string, onboardProject bool) (string, map[string]string, string, error) {
	return s.resolveBinding(project, onboardProject, onboardProject)
}

// A rung's wait broker needs the same canonical project as its test clients, without onboarding the project or
// opening a separate gateway channel. The clients' regular submit route still owns onboarding.
func (s *routeState) resolveBinding(project string, canonicalName, onboardProject bool) (string, map[string]string, string, error) {
	route, err := s.text(routeKey, project)
	if err != nil {
		return "", nil, "", err
	}
	if !slices.Contains(routeRouted, route) {
		return "", nil, fmt.Sprintf("%s's fabd.route reads %q, which no door serves now: set test or land", project, route), nil
	}
	own, err := s.rootOf(project)
	if err != nil {
		return "", nil, "", err
	}
	if holdsClient(own) {
		return own, nil, "", nil
	}
	box, err := s.boxRoot()
	if err != nil {
		return "", nil, "", err
	}
	if !holdsClient(box) {
		return "", nil, fmt.Sprintf("%s has no fabd client root of its own (%s), and the box root %s holds no %s: initialize a client root "+
			"(`fabd client-init DIR --socket PATH --project P --repo R`), or enroll %s by hand", project, own, box, routeClientFile, project), nil
	}
	if !canonicalName {
		return box, nil, "", nil
	}
	name, err := s.boxName(project, box)
	if err != nil {
		return "", nil, "", err
	}
	if onboardProject {
		if refused := s.onboard(project, box, name); refused != "" {
			return "", nil, refused, nil
		}
	}
	return box, map[string]string{"FABD_PROJECT": name, "FABD_REPO": name}, "", nil
}

// ------------------------------------------------------------------------------------------------ the three call kinds

// computeNative is routewrap.py native for an unbound compute call (execFabc's verbs): never returns.
func computeNative(release string, args []string) {
	s := routeStateOrExit(release)
	refuseUnbound(args)
	if s.readRefusesUnknownProject(args) {
		return
	}
	if job := jobNamed(args); job != "" && (slices.Contains(routeJobReads, args[0]) || args[0] == "job") {
		s.readJob(job, args)
	}
	if slices.Contains(routeJobReads, args[0]) || slices.Contains(routeNodeReads, args[0]) {
		s.nodeRead(args)
	}
	s.dispatch(args)
}

// computeServe is routewrap.py --serve, the call a wraps row gives the hop (a host-first line, a job read): never returns.
func computeServe(release string, args []string) {
	s := routeStateOrExit(release)
	refuseUnbound(args)
	if s.readRefusesUnknownProject(args) {
		return
	}
	// These reports parse their own explicit root. Do not require a second, enrolled
	// box root or resolve a --job filter against a different server first.
	if args[0] == "status" && currentComputeFlagsMatch(args[0], args[1:]) && carriesAny(args[1:], []string{"--client-root"}) {
		s.runClient(args, map[string]string{})
	}
	if slices.Contains(routeJobReads, args[0]) {
		if job := jobNamed(args); job != "" {
			s.readJob(job, args)
		}
	}
	if slices.Contains(routeNodeReads, args[0]) || args[0] == "status" && !namesAJob(args) {
		s.nodeRead(args)
	}
	line := args
	if !slices.Contains(routeDispatchVerbs, args[0]) {
		line = hostForm(args)
	}
	if line == nil && slices.Contains(routeJobReads, args[0]) {
		routeRefuse(2, "fab %s: name a fabd job (job_ and 24 hex); legacy runner jobs are not read here", args[0])
	}
	if line == nil {
		routeRefuse(2, "fab %s: not in fleet 0.1 yet", args[0])
	}
	s.dispatch(line)
}

// computeBind is routewrap.py bind_workflow for an unbound workflow, node or identity verb (bindHops): the project the
// call names (--project), else its checkout's (`fab land`'s --repo), bound through resolve; never returns. A trunk
// declaration is the one form still written by Python, and says so.
func computeBind(release string, args []string) {
	if len(args) > 1 && args[0] == "trunk" && args[1] == "declare" {
		script := filepath.Join(release, bindHopFile)
		fmt.Fprintf(os.Stderr, "fab trunk declare: handled via %s --bind\n", bindHopFile)
		err := syscall.Exec(script, append([]string{script, "--bind", "--"}, args...), os.Environ())
		routeFail("cannot exec %s, which writes the trunk declaration: %v", script, err)
	}
	s := routeStateOrExit(release)
	word := "fab " + args[0]
	if args[0] == "pr" {
		word = "fleet pr"
	}
	project := flagValue(args, "project")
	if project == "" {
		var named []string
		if args[0] == "land" {
			if repo := flagValue(args, "repo"); repo != "" {
				named = []string{"--repo", repo}
			}
		}
		if checkout := repoOf(named); checkout != "" {
			found, err := s.projectOf(checkout)
			if err != nil {
				routeRefuse(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
			}
			project = found
		}
	}
	if project == "" {
		if args[0] == "book" {
			computeBoxBook(s, args)
		}
		cwd, _ := os.Getwd()
		routeRefuse(2, "%s: REFUSED: %s is no registered project's checkout, so no fabd binds this call: run it from the "+
			"project's checkout, or name --project or --client-root", word, cwd)
	}
	// A read of a named project the registry does not know says so and never onboards it.
	// computeBind serves every bindHop verb (fab book, fab gc, fab maint, ...), most of them writes;
	// readRefusesUnknownProject checks args[0] against routeReadForms, so only the reading forms
	// are refused here and a write keeps its path exactly as it was.
	if s.readRefusesUnknownProject(args) {
		return
	}
	canonical := !slices.Contains(routeSelfReads, args[0])
	onboard := canonical && !isConfigRead(args)
	root, bound, refused, err := s.resolveBinding(project, canonical, onboard)
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
	}
	if refused != "" {
		routeRefuse(2, "fab: REFUSED: %s", refused)
	}
	set := map[string]string{"FABD_CLIENT_ROOT": root}
	for name, value := range bound {
		set[name] = value
	}
	binary, label := fabClientBinary(s.tree, args)
	argv0 := "fabc"
	if label != fabcBinary {
		// The pure Go client takes its own name as argv[0]; the compiled one is "fabc".
		argv0 = binary
	}
	err = syscall.Exec(binary, append([]string{argv0}, args...), routeEnv(set))
	routeFail("cannot exec %s: %v", binary, err)
}

// computeBoxBook is the one binding a booking takes: a box, not a project. `fab book` reserves cores on a node, and its
// op reads no project at all (rust/crates/fleetd-fab/src/server.rs op_node_book takes host and params only), so a booking
// belongs to the one fabd of this hub: the box root (fabd.box_client_root, else <fab home>/_global/fabd-client). The pure
// Go client's own routing resolves `fab book` that way already (ResolveBind); this gives the front the same answer, and
// never returns.
func computeBoxBook(s *routeState, args []string) {
	root, err := s.boxRoot()
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this box's fabd client root (%v); nothing was sent", err)
	}
	if !holdsClient(root) {
		routeRefuse(2, "fab book: REFUSED: the box root %s holds no %s: enroll this box once (`python3 -I "+
			"scripts/fabd_enroll.py enroll --fleet-home FLEET_HOME` from the release, with fabd_node.onboard_fleets "+
			"naming its fleet), or bind a root with --client-root", root, routeClientFile)
	}
	set := map[string]string{"FABD_CLIENT_ROOT": root}
	binary, label := fabClientBinary(s.tree, args)
	argv0 := "fabc"
	if label != fabcBinary {
		// The pure Go client takes its own name as argv[0]; the compiled one is "fabc".
		argv0 = binary
	}
	err = syscall.Exec(binary, append([]string{argv0}, args...), routeEnv(set))
	routeFail("cannot exec %s: %v", binary, err)
}

// settingsRoot is the client root `fab whoami` binds here (the checkout's project, else the box), for the fab settings only
// fabd reads; "" when none is found: every other key needs none, so nothing is refused here.
func settingsRoot(release string) string {
	if slices.ContainsFunc(routePartialEnv, func(name string) bool { return os.Getenv(name) != "" }) {
		return ""
	}
	s, err := newRouteState(release)
	if err != nil {
		return ""
	}
	if checkout := repoOf(nil); checkout != "" {
		if project, err := s.projectOf(checkout); err != nil {
			return ""
		} else if project != "" {
			root, _, refused, err := s.resolve(project, false)
			if err != nil || refused != "" {
				return ""
			}
			return root
		}
	}
	if box, err := s.boxRoot(); err == nil && holdsClient(box) {
		return box
	}
	return ""
}

func routeStateOrExit(release string) *routeState {
	s, err := newRouteState(release)
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this call's homes (%v); nothing was sent", err)
	}
	return s
}

// refuseUnbound is routewrap.py native's partial-binding refusal: a binding name with no root or socket.
func refuseUnbound(args []string) {
	if len(args) == 0 {
		os.Exit(2)
	}
	var partial []string
	for _, name := range routePartialEnv {
		if os.Getenv(name) != "" {
			partial = append(partial, name)
		}
	}
	if len(partial) > 0 {
		routeRefuse(2, "fab: REFUSED: %s is set with no FABD_CLIENT_ROOT or FABD_SOCKET; nothing was sent", strings.Join(partial, ", "))
	}
}

func routeRefuse(code int, format string, args ...any) {
	fmt.Fprintf(os.Stderr, format+"\n", args...)
	os.Exit(code)
}

// jobNamed is routewrap.py job_named: the fabd job id the line's words name before any --.
func jobNamed(args []string) string {
	words := args[min(1, len(args)):]
	if at := slices.Index(args, "--"); at >= 0 {
		words = args[min(1, at):at]
	}
	for _, word := range words {
		if fabdJobID.MatchString(word) {
			return word
		}
	}
	return ""
}

// namesAJob is routewrap.py names_a_job: a status line reading one job (--job ID, or a second positional).
func namesAJob(args []string) bool {
	var words []string
	for i := 1; i < len(args); i++ {
		word := args[i]
		if word == "--job" || strings.HasPrefix(word, "--job=") {
			return true
		}
		// fab status --waits --window-min M --until T: each flag's value is no job word.
		if word == "--limit" || word == "--client-root" || word == "--project" || word == "--window-min" || word == "--until" {
			i++
			continue
		}
		if !strings.HasPrefix(word, "-") {
			words = append(words, word)
		}
	}
	return len(words) >= 2
}

// hostForm is routewrap.py host_form: `fab NODE test|build|run ARGS` and `fab NODE [FLAGS] -- CMD` as this client's
// `VERB --host NODE --strict WHY ARGS`; nil for any other line.
func hostForm(args []string) []string {
	if len(args) < 2 || strings.HasPrefix(args[0], "-") || slices.Contains(routeDispatchVerbs, args[0]) ||
		slices.Contains(routeJobReads, args[0]) || slices.Contains(routeNodeReads, args[0]) {
		return nil
	}
	var verb string
	var rest []string
	switch {
	case args[1] == "test" || args[1] == "build" || args[1] == "run":
		verb, rest = args[1], args[2:]
	case args[1] == "--" || strings.HasPrefix(args[1], "-") && slices.Contains(args[2:], "--"):
		verb, rest = "test", args[1:]
	default:
		return nil
	}
	return append(append([]string{verb}, routeNodePin(args[0], rest)...), rest...)
}

// routeNodePin is routewrap.py node_verb_pin (client/cmd/fabc/nodes.go nodeVerbPin says the same words).
func routeNodePin(node string, rest []string) []string {
	flags := rest
	if at := slices.Index(rest, "--"); at >= 0 {
		flags = rest[:at]
	}
	if slices.Contains(flags, "--strict") || slices.Contains(flags, "--fallback") {
		return []string{"--host", node}
	}
	return []string{"--host", node, "--strict", "named node in the verb"}
}

// roleForm is routewrap.py role_form: a --host WORD fabd's node.pin names a role is sent as --role WORD; nil otherwise.
func roleForm(line []string, root string) []string {
	if len(line) == 0 || (line[0] != "test" && line[0] != "build" && line[0] != "run") {
		return nil
	}
	rest := line[1:]
	at := slices.Index(rest, "--host")
	if at < 0 || at+1 >= len(rest) {
		return nil
	}
	word := rest[at+1]
	binding, err := fabd.Bind(root)
	if err != nil {
		return nil
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.pin", Fields: map[string]any{"word": word}}, "", nodePinTimeout)
	if err != nil || fabd.Str(reply["kind"]) != "role" {
		return nil
	}
	var kept []string
	for i, w := range rest {
		if i != at && i != at+1 {
			kept = append(kept, w)
		}
	}
	if s := slices.Index(kept, "--strict"); s >= 0 {
		kept = append(kept[:s:s], kept[min(s+2, len(kept)):]...)
	}
	return append([]string{line[0], "--role", word}, kept...)
}

func (s *routeState) moduleRunner(line []string, project string) ([]string, string, error) {
	cut := slices.Index(line, "--")
	if cut < 0 {
		return line, "", nil
	}
	command := line[cut+1:]
	if len(command) != 3 || command[0] != "bash" || command[1] != "-c" || !strings.Contains(command[2], engineMark) {
		return line, "", nil
	}
	value, err := s.setting(moduleRunnerKey, project)
	if err != nil {
		return nil, "", err
	}
	list, _ := value.([]any)
	var words []string
	for _, w := range list {
		text, _ := w.(string)
		words = append(words, text)
	}
	if len(words) == 0 {
		return line, "", nil
	}
	for _, word := range words {
		if !runnerWord.MatchString(word) {
			return nil, fmt.Sprintf("%s for %s holds %q, which the module step cannot carry unquoted; set words of %s only",
				moduleRunnerKey, project, word, runnerWord.String()), nil
		}
	}
	found := len(engineStep.FindAllStringIndex(command[2], -1))
	if found != 1 || strings.Count(command[2], engineModuleRun) != 1 {
		return nil, fmt.Sprintf("%s is set for %s, and this module job's engine step is not the one shape the hop swaps "+
			"(%d found), so its engine's verdict would stand for the project's tests. Nothing ran. Roll back: drop %s from "+
			"<fab home>/%s/settings.json", moduleRunnerKey, project, found, moduleRunnerKey, project), nil
	}
	runner := strings.Join(words, " ")
	script := engineStep.ReplaceAllStringFunc(command[2], func(hit string) string {
		m := engineStep.FindStringSubmatch(hit)
		return "timeout " + m[1] + " " + m[2] + " " + runner + ` "$1"` + m[3]
	})
	fmt.Fprintf(os.Stderr, "fab: %s for %s: each module runs under `%s`, not the default engine (its LANDFAST-ENGINE line names "+
		"what was shipped and checked, not what ran)\n", moduleRunnerKey, project, runner)
	return append(append(append([]string(nil), line[:cut+1]...), "bash", "-c"), script), "", nil
}

// namedOwnProject is routewrap.py named_own_project: --project P (before --) when P has a client root of its own.
func (s *routeState) namedOwnProject(line []string) string {
	words := line
	if at := slices.Index(line, "--"); at >= 0 {
		words = line[:at]
	}
	named := flagValue(words, "project")
	if named == "" {
		for _, w := range words {
			if v, ok := strings.CutPrefix(w, "--project="); ok {
				named = v
				break
			}
		}
	}
	if named == "" || !fabdAtom.MatchString(named) || slices.Contains(routeNotProjects, named) {
		return ""
	}
	own, err := s.rootOf(named)
	if err != nil || !holdsClient(own) {
		return ""
	}
	return named
}

// dispatch is routewrap.py dispatch: the line's project (its --project with a root of its own, its checkout's, else the
// unregistered project) bound through resolve; never returns.
func (s *routeState) dispatch(line []string) {
	project := s.namedOwnProject(line)
	var err error
	if project == "" {
		if checkout := repoOf(line); checkout != "" {
			project, err = s.projectOf(checkout)
		}
	}
	if err == nil && project == "" {
		project = unregisteredProject
	}
	var root, refused string
	var bound map[string]string
	if err == nil {
		broker := len(line) == 4 && line[0] == "test" && line[1] == "--repo" && line[3] == "--rung-wait-broker"
		root, bound, refused, err = s.resolveBinding(project, true, !broker)
	}
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read this call's project, route or client root (%v); nothing was sent", err)
	}
	if refused == "" {
		if line, refused, err = s.moduleRunner(line, project); err != nil {
			routeRefuse(2, "fab: %s for %s does not read (%v); nothing was sent", moduleRunnerKey, project, err)
		}
	}
	if refused != "" {
		routeRefuse(2, "fab: REFUSED: %s", refused)
	}
	if role := roleForm(line, root); role != nil {
		line = role
	}
	set := map[string]string{"FABD_CLIENT_ROOT": root}
	for name, value := range bound {
		set[name] = value
	}
	s.runClient(line, set)
}

// nodeRead is routewrap.py node_read: capacity, nodes or a bare status through one root that binds a fabd.
func (s *routeState) nodeRead(args []string) {
	project := ""
	var err error
	if checkout := repoOf(args); checkout != "" {
		project, err = s.projectOf(checkout)
	}
	root := ""
	if err == nil {
		root, err = s.readRoot(project)
	}
	if err != nil {
		routeRefuse(2, "fab: REFUSED: the front could not read a fabd client root (%v)", err)
	}
	if root == "" {
		routeRefuse(2, "fab: REFUSED: no fabd client root under this box's fab home binds a fabd, so `fab %s` has nothing to "+
			"read: enroll the box root (%s) or a project", args[0], boxRootKey)
	}
	s.runClient(args, map[string]string{"FABD_CLIENT_ROOT": root})
}

// readRoot is routewrap.py read_root: the project's own root, the box's, then any enrolled root, one per door.
func (s *routeState) readRoot(project string) (string, error) {
	if project != "" {
		own, err := s.rootOf(project)
		if err != nil {
			return "", err
		}
		if holdsClient(own) {
			return own, nil
		}
	}
	box, err := s.boxRoot()
	if err != nil {
		return "", err
	}
	if holdsClient(box) {
		return box, nil
	}
	for _, root := range s.enrolledRoots() {
		if holdsClient(root) {
			return root, nil
		}
	}
	return "", nil
}

// enrolledRoots is routewrap.py enrolled_roots(per_door=True): enrolled client roots, one per fabd door.
func (s *routeState) enrolledRoots() []string {
	paths := s.projectFiles("fabd-client", routeClientFile)
	sort.Strings(paths)
	var out []string
	seen := map[string]bool{}
	for _, path := range paths {
		raw, err := os.ReadFile(path)
		if err != nil {
			continue
		}
		var conf map[string]any
		if json.Unmarshal(raw, &conf) != nil {
			continue
		}
		var where string
		if door, ok := conf["gateway"].(map[string]any); ok {
			where = fmt.Sprintf("gateway\x00%v\x00%v", door["host"], door["port"])
		} else {
			where = fmt.Sprintf("socket\x00%v", conf["socket"])
		}
		if !seen[where] {
			seen[where] = true
			out = append(out, filepath.Dir(path))
		}
	}
	return out
}

// runClient is routewrap.py run_client: the compiled client (or the Python client for what only it serves, said on
// stderr) with the runner dialect and the setting's unknown exit; never returns.
func (s *routeState) runClient(line []string, set map[string]string) {
	unknown, err := computeUnknownExit(s.tree)
	if err != nil {
		routeRefuse(2, "fab: %s does not read: %v; nothing was sent", computeUnknownExitKey, err)
	}
	set["FABD_DIALECT"] = "runner"
	set["FABD_EXIT_UNKNOWN"] = strconv.Itoa(unknown)
	env := routeEnv(set)
	binary, why := computeCompiled(s.tree, line, func(name string) string { v, _ := envLookup(env)(name); return v })
	if binary == "" {
		binary = filepath.Join(s.tree, "bin", "fabc")
		fmt.Fprintf(os.Stderr, "fab: %s runs the Python client (bin/fabc): %s\n", line[0], why)
	}
	err = syscall.Exec(binary, append([]string{binary}, line...), env)
	routeFail("cannot exec %s: %v", binary, err)
}

// routeEnv is the process environment with the names in set laid over it.
func routeEnv(set map[string]string) []string {
	env := make([]string, 0, len(os.Environ())+len(set))
	for _, kv := range os.Environ() {
		if name, _, _ := strings.Cut(kv, "="); set[name] == "" {
			env = append(env, kv)
		}
	}
	names := make([]string, 0, len(set))
	for name := range set {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		if set[name] != "" {
			env = append(env, name+"="+set[name])
		}
	}
	return env
}

// envLookup reads an environment list as os.LookupEnv reads the process's.
func envLookup(environ []string) func(string) (string, bool) {
	vars := make(map[string]string, len(environ))
	for _, kv := range environ {
		if name, value, found := strings.Cut(kv, "="); found {
			if _, seen := vars[name]; !seen {
				vars[name] = value
			}
		}
	}
	return func(name string) (string, bool) {
		v, ok := vars[name]
		return v, ok
	}
}

// ------------------------------------------------------------------------------------------------ a job's own root

// readJob is routewrap.py's job read: the root holding the job, its client bound there; UNKNOWN when none reads it.
func (s *routeState) readJob(job string, args []string) {
	held, bound, notes := s.rootHolding(job)
	if held != "" {
		set := map[string]string{"FABD_CLIENT_ROOT": held}
		for name, value := range bound {
			set[name] = value
		}
		s.runClient(args, set)
	}
	if current, ok := currentFabClientUsable(s.tree); ok {
		err := syscall.Exec(current, append([]string{current}, args...), os.Environ())
		routeFail("cannot exec %s: %v", current, err)
	}
	said := map[string]bool{}
	for _, note := range notes {
		if !said[note] {
			said[note] = true
			fmt.Fprintln(os.Stderr, note)
		}
	}
	fmt.Fprintf(os.Stderr, "fab: UNKNOWN: no enrolled fabd client root could read %s; nothing was sent\n", job)
	unknown, err := computeUnknownExit(s.tree)
	if err != nil {
		os.Exit(2)
	}
	os.Exit(unknown)
}

type rootBinding struct {
	root  string
	bound map[string]string
}

type rootGroup struct {
	root     string
	variants []rootBinding
	lead     *rootBinding
}

const (
	probeHeld = iota
	probeRefused
	probeSilent
)

// ownProject is routewrap.py own_project: the calling checkout's registered project.
func (s *routeState) ownProject() string {
	checkout := repoOf(nil)
	if checkout == "" {
		return ""
	}
	project, err := s.projectOf(checkout)
	if err != nil {
		return ""
	}
	return project
}

// askedProjects is routewrap.py asked_projects: the call's own project, then each with a default root, a settings file
// or an onboarding record, then each registered name, then "" (the host's own setting).
func (s *routeState) askedProjects(own string) []string {
	dirOf := func(paths []string, up int) []string {
		var out []string
		for _, path := range paths {
			dir := path
			for i := 0; i < up; i++ {
				dir = filepath.Dir(dir)
			}
			out = append(out, filepath.Base(dir))
		}
		sort.Strings(out)
		return out
	}
	list := []string{own}
	list = append(list, dirOf(s.projectFiles("fabd-client", routeClientFile), 2)...)
	list = append(list, dirOf(s.projectFiles("settings.json"), 1)...)
	list = append(list, dirOf(s.projectFiles(routeOnboardedFile), 1)...)
	var registered []string
	if records, err := s.registered(); err == nil {
		for _, rec := range records {
			registered = append(registered, rec.name)
		}
	}
	sort.Strings(registered)
	list = append(list, registered...)
	var out []string
	seen := map[string]bool{}
	for _, project := range list {
		if project != "" && !slices.Contains(routeNotProjects, project) && !seen[project] {
			seen[project] = true
			out = append(out, project)
		}
	}
	return append(out, "")
}

// rootHolding is routewrap.py root_holding: the root (and binding) holding the job, asked the cached root first, else the
// caller's own project's, then the rest at once; a root that only went silent is asked again with patience.
func (s *routeState) rootHolding(job string) (string, map[string]string, []string) {
	own := s.ownProject()
	type candidate struct {
		real string
		rootBinding
	}
	var ordered []candidate
	seen := map[[2]string]bool{}
	for _, project := range s.askedProjects(own) {
		root, err := s.rootOf(project)
		if err != nil {
			name := project
			if name == "" {
				name = "the host"
			}
			fmt.Fprintf(os.Stderr, "fab: %s's %s does not read (%v), so its client root is not asked for %s\n", name, clientRootKey, err, job)
			continue
		}
		candidates := []rootBinding{{root, map[string]string{}}}
		if box, err := s.boxRoot(); err == nil {
			if project != "" {
				if name, err := s.recordedName(project, box); err == nil && name != "" {
					candidates = append(candidates, rootBinding{box, map[string]string{"FABD_PROJECT": name, "FABD_REPO": name}})
				}
			} else {
				candidates = append(candidates, rootBinding{box, map[string]string{}})
			}
		}
		for _, c := range candidates {
			if !holdsClient(c.root) {
				continue
			}
			key := [2]string{realPath(c.root), c.bound["FABD_PROJECT"]}
			if seen[key] {
				continue
			}
			seen[key] = true
			ordered = append(ordered, candidate{key[0], c})
		}
	}
	if len(ordered) == 0 {
		return "", nil, nil
	}
	groups := map[string]*rootGroup{}
	var order []string
	for _, c := range ordered {
		g, ok := groups[c.real]
		if !ok {
			g = &rootGroup{root: c.root}
			groups[c.real] = g
			order = append(order, c.real)
		}
		if len(c.bound) > 0 {
			g.variants = append(g.variants, c.rootBinding)
		}
	}
	split := -1
	if cached, ok := readCachedJobRoot(s.fabHome, job); ok {
		if real := realPath(cached.root); cached.root != "" && groups[real] != nil {
			order = append([]string{real}, slices.DeleteFunc(order, func(r string) bool { return r == real })...)
			split = 1
			g := groups[real]
			// Asked as it was recorded: a submit writes fabd's own prj_ id, and the variants carry onboarding names.
			if project := cached.bound["FABD_PROJECT"]; project != "" {
				g.lead = &rootBinding{g.root, cached.bound}
				g.variants = slices.DeleteFunc(g.variants, func(v rootBinding) bool { return v.bound["FABD_PROJECT"] == project })
			}
		}
	}
	if split < 0 && len(order) > 1 && own != "" {
		if root, err := s.rootOf(own); err == nil && order[0] == realPath(root) {
			split = 1
		}
	}
	roots := make([]*rootGroup, 0, len(order))
	for _, real := range order {
		roots = append(roots, groups[real])
	}
	boundMax := s.probeLimit(boundMaxKey, 8, 0)
	batches := [][]*rootGroup{roots}
	if split >= 0 {
		batches = [][]*rootGroup{roots[:split], roots[split:]}
	}
	var hit *rootBinding
	var silent []*rootGroup
	var notes []string
	for _, batch := range batches {
		found, quiet, said := probeOrdered(batch, job, probeFast, probeWorkers, boundMax)
		silent = append(silent, quiet...)
		notes = append(notes, said...)
		if hit = found; hit != nil {
			break
		}
	}
	if hit == nil && len(silent) > 0 {
		found, _, said := probeOrdered(silent, job, probePatience, probeWorkers, boundMax)
		hit = found
		notes = append(notes, said...)
	}
	if hit != nil {
		writeCachedJobRoot(s.fabHome, job, hit.root, hit.bound)
		return hit.root, hit.bound, nil
	}
	return "", nil, notes
}

// probeLimit is routewrap.py _probe_limit: a discovery bound from the fab settings, its default when it does not read.
func (s *routeState) probeLimit(key string, fallback, floor int) int {
	value, err := s.setting(key, "")
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab: %s does not read (%v), so job-root discovery takes %d\n", key, err, fallback)
		return fallback
	}
	n, ok := value.(json.Number)
	if !ok {
		return fallback
	}
	v, err := strconv.Atoi(n.String())
	if err != nil || v < floor {
		return fallback
	}
	return v
}

// probeOrdered is routewrap.py _probe_ordered: each root asked at once (at most workers), the first in order holding the
// job winning; the roots that only went silent and the cap notes come back too.
func probeOrdered(roots []*rootGroup, job string, timeout time.Duration, workers, boundMax int) (*rootBinding, []*rootGroup, []string) {
	type result struct {
		hit     *rootBinding
		verdict int
		note    string
	}
	results := make([]result, len(roots))
	var wg sync.WaitGroup
	slots := make(chan struct{}, max(1, min(workers, len(roots))))
	for i, g := range roots {
		wg.Add(1)
		go func() {
			defer wg.Done()
			slots <- struct{}{}
			defer func() { <-slots }()
			hit, verdict, note := probeRoot(g, job, timeout, boundMax)
			results[i] = result{hit, verdict, note}
		}()
	}
	wg.Wait()
	var silent []*rootGroup
	var notes []string
	for i, r := range results {
		if r.hit != nil {
			return r.hit, silent, notes
		}
		if r.verdict == probeSilent {
			silent = append(silent, roots[i])
		}
		if r.note != "" {
			notes = append(notes, r.note)
		}
	}
	return nil, silent, notes
}

// probeRoot is routewrap.py _probe_root: one distinct root asked once, under its cached binding else unbound; only a root
// that answered and refused is asked under its project bindings, at most boundMax of them.
func probeRoot(g *rootGroup, job string, timeout time.Duration, boundMax int) (*rootBinding, int, string) {
	if g.lead != nil {
		switch probeJobRoot(*g.lead, job, timeout) {
		case probeHeld:
			return g.lead, probeHeld, ""
		case probeSilent:
			return nil, probeSilent, ""
		}
	}
	unbound := rootBinding{g.root, map[string]string{}}
	switch probeJobRoot(unbound, job, timeout) {
	case probeHeld:
		return &unbound, probeHeld, ""
	case probeSilent:
		return nil, probeSilent, ""
	}
	quiet := false
	for _, v := range g.variants[:min(boundMax, len(g.variants))] {
		switch probeJobRoot(v, job, timeout) {
		case probeHeld:
			held := v
			return &held, probeHeld, ""
		case probeSilent:
			quiet = true
		}
	}
	note := ""
	if len(g.variants) > boundMax {
		note = fmt.Sprintf("fab: %s refused %s unbound and under %d of its %d project bindings; the other %d are not asked (%s)",
			g.root, job, boundMax, len(g.variants), len(g.variants)-boundMax, boundMaxKey)
	}
	if quiet {
		return nil, probeSilent, note
	}
	return nil, probeRefused, note
}

// probeJobRoot is routewrap.py _probe_job_root: held when the root answers job.get, silent when it never answers.
func probeJobRoot(b rootBinding, job string, timeout time.Duration) int {
	if !holdsClient(b.root) {
		return probeRefused
	}
	binding, err := fabd.Bind(b.root)
	if err != nil {
		return probeRefused
	}
	if len(b.bound) > 0 {
		binding.Project, binding.Repo = b.bound["FABD_PROJECT"], b.bound["FABD_REPO"]
	}
	_, err = fabd.Call(binding, proto.Request{Op: "job.get", Fields: map[string]any{"project": binding.Project, "job": job}}, "", timeout)
	var unreachable *fabd.Unreachable
	switch {
	case err == nil:
		return probeHeld
	case errors.As(err, &unreachable):
		return probeSilent
	}
	return probeRefused
}

// readCachedJobRoot is routewrap.py _read_cached_job_root (client/cmd/fabc/jobroots.go writes the same file).
func readCachedJobRoot(fabHome, job string) (rootBinding, bool) {
	raw, err := os.ReadFile(filepath.Join(fabHome, envhome.Global, ".state", "job-roots.json"))
	if err != nil {
		return rootBinding{}, false
	}
	var data map[string]json.RawMessage
	if json.Unmarshal(raw, &data) != nil || data[job] == nil {
		return rootBinding{}, false
	}
	var entry struct {
		Root  any `json:"root"`
		Bound any `json:"bound"`
	}
	if json.Unmarshal(data[job], &entry) != nil {
		return rootBinding{}, false
	}
	root, ok := entry.Root.(string)
	if !ok {
		return rootBinding{}, false
	}
	bound := map[string]string{}
	if held, ok := entry.Bound.(map[string]any); ok {
		for name, value := range held {
			if text, ok := value.(string); ok {
				bound[name] = text
			}
		}
	}
	return rootBinding{root, bound}, true
}

// writeCachedJobRoot refreshes the same ordered, locked index as the kept submit client.
func writeCachedJobRoot(fabHome, job, root string, bound map[string]string) {
	_ = jobroot.Write(filepath.Join(fabHome, envhome.Global, ".state", "job-roots.json"), job, root, bound)
}
