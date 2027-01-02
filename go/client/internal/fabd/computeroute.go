package fabd

// An unbound fab call (no FABD_CLIENT_ROOT, FABD_SOCKET or --client-root) resolves its client root
// in-process with zero Python hops:
//   - dispatch verbs (test, build, job, run, jest, js, vitest) and host-first forms (`NODE test ...`,
//     `NODE [FLAGS] -- CMD`) resolve their project (--project with own root -> checkout/worktree/clone
//     registry match -> unregisteredProject), validate fabd.route, bind own or box root (calling
//     idempotent project.onboard when needed), apply fabd.module_runner and node.pin role rewriting;
//   - job reads (status, tail, kill, artifacts, log, logs, or `job` naming job_<24hex>) locate the
//     client root holding the job (the job-roots index first, bound to the project it recorded, then
//     caller's project root, then bounded parallel probing with fast+patience windows over per-root
//     project variants: the first routewrap.job_root_bound_max of them, and every one past that cap
//     only once a bound probe has shown the job exists on that fabd under another project);
//   - node reads (capacity, nodes, or bare status without a job) pick the project's root, box root,
//     or any enrolled root (one per distinct door);
//   - workflow/identity/node verbs (whoami, book, maint, gc, land, pr, agreement) bind the named --project or
//     registered checkout without runner dialect (and whoami without onboarding).
//
// Every misconfiguration (partial env, invalid setting, corrupt JSON, retired fabd.route=off,
// missing enrolled roots, sibling name collision, bad --client-root) fails closed with nothing sent.

import (
	"crypto/sha256"
	"encoding/base32"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabsettings"
	"github.com/akapug/fleet/client/internal/proto"
)

var (
	RouteDispatchVerbs = []string{"test", "build", "job", "run", "jest", "js", "vitest"}
	RouteJobReads      = []string{"status", "tail", "kill", "artifacts", "log", "logs"}
	RouteNodeReads     = []string{"capacity", "nodes"}
	RouteSelfReads     = []string{"whoami"}
	RouteWorkflowVerbs = []string{"book", "maint", "gc", "input", "land", "pr", "agreement"}

	routeRouted      = []string{"test", "land"}
	routeNotProjects = []string{"_global"}
	fabdJobID        = regexp.MustCompile(`^job_[0-9a-f]{24}$`)
	fabdAtom         = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)
	engineStep       = regexp.MustCompile(`FAB_GATESLICE_LEAKS=fail timeout ([0-9]+) ([A-Za-z0-9_./+-]+) "\$FAB_AUDIT_ENGINE" --serial "\$1"( >"\$2/\$1\.log" 2>&1; rc=\$\?;)`)
	runnerWord       = regexp.MustCompile(`^[A-Za-z0-9_./=:+,-]+$`)
	remoteSCP        = regexp.MustCompile(`^[\w.+-]+@([^:]+):(.+)$`)
	remoteScheme     = regexp.MustCompile(`^(?:https?|ssh|git)://`)
	routePartialEnv  = []string{"FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"}

	RoutePartialEnv = routePartialEnv
)

const (
	routeGlobalDir         = "_global"
	routeClientFile        = "fabd-client.json"
	routeOnboardedFile     = "fabd-onboarded.json"
	routeKey               = "fabd.route"
	clientRootKey          = "fabd.client_root"
	boxRootKey             = "fabd.box_client_root"
	namePrefixKey          = "fabd.reserved_project_prefix"
	moduleRunnerKey        = "fabd.module_runner"
	boundMaxKey            = "routewrap.job_root_bound_max"
	computeUnknownExitCode = 90
	engineMark             = `"$FAB_AUDIT_ENGINE"`
	engineModuleRun        = engineMark + ` --serial "$1"`
	// The project a dispatch from a checkout of no registered project runs as.
	unregisteredProject = "scratch"
	// Roots a job read asks at once while it looks for the one that holds the job.
	probeWorkers   = 4
	projectHops    = 4
	onboardTimeout = 60 * time.Second
	nodePinTimeout = 10 * time.Second
)

// RouteUnknownExitCode is the exit a routed call's UNKNOWN result ends on (computeUnknownExitCode).
const RouteUnknownExitCode = computeUnknownExitCode

// UnregisteredProject is the project a dispatch from a checkout of no registered project runs as.
const UnregisteredProject = unregisteredProject

// OnboardTimeout is the bound project.onboard and the front's own `cli projects onboard` ask run under.
const OnboardTimeout = onboardTimeout

// BoxRootKey is the fabd.box_client_root setting key.
const BoxRootKey = boxRootKey

// ModuleRunnerKey is the fabd.module_runner setting key.
const ModuleRunnerKey = moduleRunnerKey

// IsValidProjectAtom reports whether name is a fabd project atom (a letter or digit, then letters, digits, dot,
// underscore or dash, at most 64 characters).
func IsValidProjectAtom(name string) bool {
	return name != "" && fabdAtom.MatchString(name)
}

// Probe windows are vars so tests can shrink them without waiting 30 s.
var (
	probeFast     = 1500 * time.Millisecond
	probePatience = 30 * time.Second
)

// ----------------------------------------------------------------------------------------------- homes & settings law

func jsonNumPtr(s string) *json.Number {
	n := json.Number(s)
	return &n
}

var shippedRouteLaws = map[string]*fabsettings.Law{
	routeKey:        {Type: "choice", Scope: "project", Default: "test", Choices: []string{"test", "land"}},
	clientRootKey:   {Type: "text", Scope: "project", Default: "", EmptyOK: true},
	boxRootKey:      {Type: "text", Default: "", EmptyOK: true},
	namePrefixKey:   {Type: "text", Default: "fabd-n-"},
	moduleRunnerKey: {Type: "words", Scope: "project", Default: []any{}, EmptyOK: true},
	TestByNameKey: {Type: "words", Scope: "project", Default: []any{}, EmptyOK: true},
	boundMaxKey:   {Type: "int", Default: json.Number("8"), Min: json.Number("0"), Max: jsonNumPtr("1024")},
	// The attached client's hub-port carrier (hubports.go).
	HubPortAllowedKey: {Type: "bool", Default: true},
	// Submission disk cushion (diskcushion.go).
	cushionRefuseKey:  {Type: "int", Default: json.Number("97"), Min: "0", Max: jsonNumPtr("100")},
	cushionRefuseFree: {Type: "int", Default: json.Number("20"), Min: "0", Max: jsonNumPtr("9223372036854775807")},
	// The node gc pass bound `fab gc` waits (status_job_node_ops.go). fleetd-fab node_gc.rs reads it as
	// DEFAULT_GC_TIMEOUT_S 1800, whole seconds, min 0: 0 is no bound.
	nodeGCTimeoutKey: {Type: "int", Default: json.Number("1800"), Min: "0", Max: jsonNumPtr("9223372036854775807")},
}

func newRouteSettings(tree, fabHome string) *fabsettings.Reader {
	r := fabsettings.New(tree, fabHome)
	r.Shipped = shippedRouteLaws
	return r
}

func readJSONFile(path string, dst any) error {
	raw, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	if err := json.Unmarshal(raw, dst); err != nil {
		return fmt.Errorf("%s: %v", path, err)
	}
	return nil
}

// RouteUnknownExit returns the built-in UNKNOWN exit code (90).
func RouteUnknownExit(_ string) (int, error) {
	return computeUnknownExitCode, nil
}

func routeRegistryPath() (string, error) {
	home, err := envhome.FleetHome()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, routeGlobalDir, "registry.json"), nil
}

// -------------------------------------------------------------------------------------- RouteState & resolution state

// RouteState holds one resolution's homes, registry path, optional release tree, and cached fab settings.
type RouteState struct {
	Tree               string
	FabHome            string
	Registry           string
	Stderr             io.Writer
	settings           *fabsettings.Reader
	deferSubmitOnboard bool
	OnboardViaFront func(project string) string
}

func NewRouteState(release string) (*RouteState, error) {
	tree := ""
	if release != "" {
		resolved, err := filepath.EvalSymlinks(release)
		if err != nil {
			return nil, fmt.Errorf("this release (%s) does not resolve: %v", release, err)
		}
		tree = resolved
	}
	fab, err := envhome.FabHome()
	if err != nil {
		return nil, err
	}
	registry, err := routeRegistryPath()
	if err != nil {
		return nil, err
	}
	return &RouteState{Tree: tree, FabHome: fab, Registry: registry, Stderr: os.Stderr, settings: newRouteSettings(tree, fab)}, nil
}

func (s *RouteState) stderr() io.Writer {
	if s.Stderr != nil {
		return s.Stderr
	}
	return os.Stderr
}

// Setting reads one fab setting through the catalog-validated reader. The reader is built on first use so a
// RouteState constructed as a literal (by a test, or a caller that holds no release tree) is never half-nil.
func (s *RouteState) Setting(key, project string) (any, error) {
	if s.settings == nil {
		s.settings = newRouteSettings(s.Tree, s.FabHome)
	}
	return s.settings.Setting(key, project)
}

func (s *RouteState) text(key, project string) (string, error) {
	value, err := s.Setting(key, project)
	if err != nil {
		return "", err
	}
	text, _ := value.(string)
	return text, nil
}

const TestByNameKey = "test.by_name"

// TestByNameWords reads test.by_name for project through the one Go fab settings reader (newRouteSettings: the release
// catalog's law, the embedded shippedRouteLaws, then <fab home>/_global/settings.json and <fab home>/<project>/
// settings.json), as its words. Each word is "ENDING=COMMAND": the ending of a file asked and the command that runs it,
// {files} standing for the files of that ending asked and {sha} for the commit this job ships. A project's own layer is
// a list-delta over the host's (ResolveWordsDelta), so its words stand beside the host's.
//
// Empty is no answer: a home that does not resolve, a file that does not read, or a value the law refuses all answer
// nil, and the built-in guess (internal/byname) stands as it always has.
func TestByNameWords(project string) []string {
	state, err := NewRouteState("")
	if err != nil {
		return nil
	}
	value, err := state.Setting(TestByNameKey, project)
	if err != nil {
		return nil
	}
	list, _ := value.([]any)
	words := make([]string, 0, len(list))
	for _, w := range list {
		if word, ok := w.(string); ok && strings.TrimSpace(word) != "" {
			words = append(words, word)
		}
	}
	return words
}

// ---------------------------------------------------------------------------------------- projects, roots and records

func (s *RouteState) rootSetting(key, project, fallbackDir string) (string, error) {
	named, err := s.text(key, project)
	if err != nil || named != "" {
		return envhome.ExpandUser(named), err
	}
	if fallbackDir == "" {
		return "", nil
	}
	return filepath.Join(s.FabHome, fallbackDir, "fabd-client"), nil
}

// RootOf returns the project's fabd.client_root setting, else <fab home>/<project>/fabd-client; "" for empty project and no host setting.
func (s *RouteState) RootOf(project string) (string, error) {
	return s.rootSetting(clientRootKey, project, project)
}

// BoxRoot returns fabd.box_client_root, else <fab home>/_global/fabd-client.
func (s *RouteState) BoxRoot() (string, error) {
	return s.rootSetting(boxRootKey, "", routeGlobalDir)
}

// HoldsClient reports whether root holds a regular fabd-client.json file.
func HoldsClient(root string) bool {
	if root == "" {
		return false
	}
	info, err := os.Stat(filepath.Join(root, routeClientFile))
	return err == nil && info.Mode().IsRegular()
}

func BoxBookRefusal(root string) string {
	return fmt.Sprintf("fab book: REFUSED: the box root %s holds no %s: enroll this box once (`fabd client-init "+
		"DIR --socket PATH --project P --repo R` for its client root, `fabd admin` for its login, with "+
		"fabd_node.onboard_fleets naming its fleet), or bind a root with --client-root", root, routeClientFile)
}

// RecordedName returns the fabd project name the box root onboarded project as, or "" when none matches root.
func (s *RouteState) RecordedName(project, root string) (string, error) {
	raw, err := os.ReadFile(filepath.Join(s.FabHome, project, routeOnboardedFile))
	if errors.Is(err, os.ErrNotExist) {
		return "", nil
	}
	var held map[string]any
	if err == nil {
		err = json.Unmarshal(raw, &held)
	}
	if err != nil {
		return "", fmt.Errorf("onboarding record for %s does not read (%v)", project, err)
	}
	if held == nil {
		return "", fmt.Errorf("onboarding record for %s must be an object", project)
	}
	if at, _ := held["root"].(string); at != RealPath(root) {
		return "", nil
	}
	name, _ := held["project"].(string)
	if !fabdAtom.MatchString(name) {
		return "", fmt.Errorf("onboarding record for %s holds no valid fabd project", project)
	}
	return name, nil
}

// ProjectFiles returns existing <fab home>/*/tail and <fab home>/.*/tail paths.
func (s *RouteState) ProjectFiles(tail ...string) []string {
	var out []string
	for _, pattern := range []string{"*", ".*"} {
		hits, _ := filepath.Glob(filepath.Join(append([]string{s.FabHome, pattern}, tail...)...))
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

// RegistryRecord is one live git project entry from registry.json.
type RegistryRecord struct {
	Key, Name, Path string
}

// Registered reads live git projects from registry.json in sorted key order; a missing registry returns nil, nil.
func (s *RouteState) Registered() ([]RegistryRecord, error) {
	raw, err := os.ReadFile(s.Registry)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	var doc struct {
		Projects map[string]any `json:"projects"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, fmt.Errorf("%s does not read: %v", s.Registry, err)
	}
	var out []RegistryRecord
	for _, key := range slices.Sorted(maps.Keys(doc.Projects)) {
		rec, ok := doc.Projects[key].(map[string]any)
		if !ok || rec["kind"] != "git" || Truthy(rec["retired"]) {
			continue
		}
		name, _ := rec["name"].(string)
		if name == "" {
			name = key
		}
		path, _ := rec["path"].(string)
		out = append(out, RegistryRecord{Key: key, Name: name, Path: path})
	}
	return out, nil
}

// ProjectOf is MatchProject over the registry; "" when none matches.
func (s *RouteState) ProjectOf(root string) (string, error) {
	records, err := s.Registered()
	if err != nil {
		return "", err
	}
	name, _ := MatchProject(records, root)
	return name, nil
}

// CommonGitDir returns the real path of the shared .git directory for root, resolving linked worktrees.
func CommonGitDir(root string) string {
	dot := filepath.Join(RealPath(root), ".git")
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
	raw, err := routeReadHead(dot, 4096)
	if err != nil || !strings.HasPrefix(raw, "gitdir: ") {
		return ""
	}
	gitdir := strings.TrimSpace(strings.SplitN(strings.TrimPrefix(raw, "gitdir: "), "\n", 2)[0])
	if !filepath.IsAbs(gitdir) {
		gitdir = filepath.Join(filepath.Dir(dot), gitdir)
	}
	gitdir = RealPath(gitdir)
	if rel, err := routeReadHead(filepath.Join(gitdir, "commondir"), 4096); err == nil {
		return RealPath(filepath.Join(gitdir, strings.TrimSpace(rel)))
	}
	return gitdir
}

func routeReadHead(path string, n int) (string, error) {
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

// NormalizeRemote normalizes git remote URLs (https/http/ssh/git, SCP user@host:path, local paths).
func NormalizeRemote(url string) string {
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
		u = RealPath(envhome.ExpandUser(u))
	}
	u = strings.TrimRight(u, "/")
	u = strings.TrimSuffix(u, ".git")
	return strings.ToLower(u)
}

// RealPath resolves symlinks where path exists, returning the absolute path otherwise.
func RealPath(path string) string {
	abs, err := filepath.Abs(path)
	if err != nil {
		return path
	}
	if real, err := filepath.EvalSymlinks(abs); err == nil {
		return real
	}
	return abs
}

// GitOverrideEnv names the git environment variables that move the toplevel git itself would read (a worktree or
// GIT_DIR override): the fast path falls back to git whenever any of them is set.
var GitOverrideEnv = []string{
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

// GitTopLevel resolves `git -C dir rev-parse --show-toplevel` in-process for ordinary checkouts and linked
// worktrees, returning ok=false to fall back to git on overrides, symlinks, bare repos, or mount crossings.
func GitTopLevel(dir string) (string, bool) {
	if dir == "" {
		return "", false
	}
	for _, name := range GitOverrideEnv {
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
				raw, rerr := routeReadHead(dot, 4096)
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

// RepoOf returns the git toplevel of --repo (before --), else the working directory; "" outside a git repo.
func RepoOf(args []string) string {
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
	if top, ok := GitTopLevel(here); ok {
		return top
	}
	cmd := exec.Command("git", "-C", here, "rev-parse", "--show-toplevel")
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	out, err := cmd.Output()
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(out))
}

// FlagValue returns the word after --name (or the value of --name=value) in args before any --.
func FlagValue(args []string, name string) string {
	prefix := "--" + name
	for i, word := range args {
		if word == "--" {
			break
		}
		if word == prefix && i+1 < len(args) {
			return args[i+1]
		}
		if v, ok := strings.CutPrefix(word, prefix+"="); ok {
			return v
		}
	}
	return ""
}

// ------------------------------------------------------------------------------------------------- binding a project

// FabdName computes the canonical fabd project name for a new box-root enrollment.
func (s *RouteState) FabdName(project string) (string, error) {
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

// BoxName returns the recorded fabd project name for project on root, else a new FabdName after
// checking that no sibling project on this box already recorded that same fabd name.
func (s *RouteState) BoxName(project, root string) (string, error) {
	held, err := s.RecordedName(project, root)
	if err != nil || held != "" {
		return held, err
	}
	name, err := s.FabdName(project)
	if err != nil {
		return "", err
	}
	others := map[string]bool{}
	for _, mark := range s.ProjectFiles(routeOnboardedFile) {
		others[filepath.Base(filepath.Dir(mark))] = true
	}
	records, err := s.Registered()
	if err != nil {
		return "", err
	}
	for _, rec := range records {
		others[rec.Name] = true
	}
	for _, other := range slices.Sorted(maps.Keys(others)) {
		if other == project {
			continue
		}
		if held, err := s.RecordedName(other, root); err != nil {
			return "", err
		} else if held == name {
			return "", fmt.Errorf("fabd project %s is already recorded for %s on this box; %s was not enrolled", name, other, project)
		}
	}
	return name, nil
}

func writeFileAtomic(path, tmpPrefix string, dirMode os.FileMode, data []byte) {
	dir := filepath.Dir(path)
	if os.MkdirAll(dir, dirMode) != nil {
		return
	}
	tmp, err := os.CreateTemp(dir, tmpPrefix)
	if err != nil {
		return
	}
	_, werr := tmp.Write(data)
	if cerr := tmp.Close(); werr != nil || cerr != nil || os.Rename(tmp.Name(), path) != nil {
		os.Remove(tmp.Name())
	}
}

// Onboard calls fabd's idempotent project.onboard through root and writes fabd-onboarded.json on success.
// Returns a non-empty refusal message on failure.
func (s *RouteState) Onboard(project, root, name string) string {
	binding, err := Bind(root)
	if err != nil {
		return fmt.Sprintf("the fabd the box root %s binds did not onboard %s (%v); nothing was sent", root, project, err)
	}
	reply, err := Call(binding, proto.Request{Op: "project.onboard", Fields: map[string]any{"project": name, "repo": name}},
		"", onboardTimeout)
	var refused *Refused
	var already *Unchanged
	if errors.As(err, &refused) && refused.Code == "FORBIDDEN" && name == project && s.OnboardViaFront != nil {
		if said := s.OnboardViaFront(project); said != "" {
			return fmt.Sprintf("fabd refused to onboard %s through the box root %s: %v\n%s", project, root, refused, said)
		}
		refused = nil
		reply, err = Call(binding, proto.Request{Op: "project.onboard", Fields: map[string]any{"project": name, "repo": name}},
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
	mark := filepath.Join(s.FabHome, project, routeOnboardedFile)
	doc, _ := json.Marshal(map[string]any{
		"root":      RealPath(root),
		"project":   name,
		"t":         float64(time.Now().UnixNano()) / 1e9,
		"onboarded": Truthy(reply["onboarded"]),
	})
	writeFileAtomic(mark, ".onboarded-", 0o755, doc)
	return ""
}

// Resolve resolves (root, bound env, refusal, error) for project, onboarding through box root when onboardProject is true.
func (s *RouteState) Resolve(project string, onboardProject bool) (string, map[string]string, string, error) {
	return s.ResolveBinding(project, onboardProject, onboardProject)
}

// ResolveBinding resolves (root, bound env, refusal, error) for project. canonicalName computes FABD_PROJECT/FABD_REPO
// for a box root; onboardProject additionally calls project.onboard.
func (s *RouteState) ResolveBinding(project string, canonicalName, onboardProject bool) (string, map[string]string, string, error) {
	route, err := s.text(routeKey, project)
	if err != nil {
		return "", nil, "", err
	}
	if !slices.Contains(routeRouted, route) {
		return "", nil, fmt.Sprintf("%s's fabd.route reads %q, which no door serves now: set test or land", project, route), nil
	}
	own, err := s.RootOf(project)
	if err != nil {
		return "", nil, "", err
	}
	if HoldsClient(own) {
		return own, nil, "", nil
	}
	box, err := s.BoxRoot()
	if err != nil {
		return "", nil, "", err
	}
	if !HoldsClient(box) {
		return "", nil, fmt.Sprintf("%s has no fabd client root of its own (%s), and the box root %s holds no %s: initialize a client root "+
			"(`fabd client-init DIR --socket PATH --project P --repo R`), or enroll %s by hand", project, own, box, routeClientFile, project), nil
	}
	if !canonicalName {
		return box, nil, "", nil
	}
	name, err := s.BoxName(project, box)
	if err != nil {
		return "", nil, "", err
	}
	if onboardProject {
		if refused := s.Onboard(project, box, name); refused != "" {
			return "", nil, refused, nil
		}
	}
	return box, map[string]string{"FABD_PROJECT": name, "FABD_REPO": name}, "", nil
}

// --------------------------------------------------------------------------------------- call rewrites & classifiers

// CheckPartialEnv returns a refusal message if FABD_TOKEN_FILE, FABD_PROJECT or FABD_REPO is set with no root or socket.
func CheckPartialEnv(lookup func(string) string) string {
	var partial []string
	for _, name := range routePartialEnv {
		if lookup(name) != "" {
			partial = append(partial, name)
		}
	}
	if len(partial) > 0 {
		return fmt.Sprintf("fab: REFUSED: %s is set with no FABD_CLIENT_ROOT or FABD_SOCKET; nothing was sent", strings.Join(partial, ", "))
	}
	return ""
}

func beforeDash(args []string) []string {
	if at := slices.Index(args, "--"); at >= 0 {
		return args[:at]
	}
	return args
}

// JobNamed returns the first fabd job id (job_<24hex>) in args[1:] before any --.
func JobNamed(args []string) string {
	words := beforeDash(args)
	for _, word := range words[min(1, len(words)):] {
		if fabdJobID.MatchString(word) {
			return word
		}
	}
	return ""
}

// NamesAJob reports whether a status command names one job (--job ID, or a second positional word).
func NamesAJob(args []string) bool {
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

// HostForm rewrites `NODE test|build|run ARGS` and `NODE [FLAGS] -- CMD` to `VERB --host NODE [--strict WHY] ...`.
// Returns nil for any other argument line.
func HostForm(args []string) []string {
	if len(args) < 2 || strings.HasPrefix(args[0], "-") || slices.Contains(RouteDispatchVerbs, args[0]) ||
		slices.Contains(RouteJobReads, args[0]) || slices.Contains(RouteNodeReads, args[0]) ||
		slices.Contains(RouteSelfReads, args[0]) || slices.Contains(RouteWorkflowVerbs, args[0]) {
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
	return append(append([]string{verb}, RouteNodePin(args[0], rest)...), rest...)
}

// RouteNodePin returns the --host pin flags for a host-first verb, adding --strict unless --strict or --fallback is present.
func RouteNodePin(node string, rest []string) []string {
	flags := beforeDash(rest)
	if slices.Contains(flags, "--strict") || slices.Contains(flags, "--fallback") {
		return []string{"--host", node}
	}
	return []string{"--host", node, "--strict", "named node in the verb"}
}

// RoleForm asks fabd's node.pin whether --host WORD (before --) is a role; if so, replaces --host WORD (and --strict WHY before --) with --role WORD.
func RoleForm(line []string, root string) []string {
	if len(line) == 0 || (line[0] != "test" && line[0] != "build" && line[0] != "run") {
		return nil
	}
	rest := line[1:]
	beforeDash, tail := rest, []string(nil)
	if cut := slices.Index(rest, "--"); cut >= 0 {
		beforeDash, tail = rest[:cut], rest[cut:]
	}
	at := slices.Index(beforeDash, "--host")
	if at < 0 || at+1 >= len(beforeDash) {
		return nil
	}
	word := beforeDash[at+1]
	binding, err := Bind(root)
	if err != nil {
		return nil
	}
	reply, err := Call(binding, proto.Request{Op: "node.pin", Fields: map[string]any{"word": word}}, "", nodePinTimeout)
	if err != nil || Str(reply["kind"]) != "role" {
		return nil
	}
	kept := append(append([]string(nil), beforeDash[:at]...), beforeDash[at+2:]...)
	if s := slices.Index(kept, "--strict"); s >= 0 {
		kept = append(kept[:s:s], kept[min(s+2, len(kept)):]...)
	}
	out := append([]string{line[0], "--role", word}, kept...)
	return append(out, tail...)
}

func (s *RouteState) ModuleRunner(line []string, project string) ([]string, string, error) {
	cut := slices.Index(line, "--")
	if cut < 0 {
		return line, "", nil
	}
	command := line[cut+1:]
	if len(command) != 3 || command[0] != "bash" || command[1] != "-c" || !strings.Contains(command[2], engineMark) {
		return line, "", nil
	}
	value, err := s.Setting(moduleRunnerKey, project)
	if err != nil {
		return nil, "", err
	}
	list, _ := value.([]any)
	if len(list) == 0 {
		return line, "", nil
	}
	words := make([]string, 0, len(list))
	for _, w := range list {
		word, _ := w.(string)
		if !runnerWord.MatchString(word) {
			return nil, fmt.Sprintf("%s for %s holds %q, which early's module step cannot carry unquoted; set words of %s only",
				moduleRunnerKey, project, word, runnerWord.String()), nil
		}
		words = append(words, word)
	}
	found := len(engineStep.FindAllStringIndex(command[2], -1))
	if found != 1 || strings.Count(command[2], engineModuleRun) != 1 {
		return nil, fmt.Sprintf("%s is set for %s, and this early module job's engine step is not the one shape the hop swaps "+
			"(%d found), so its engine's verdict would stand for the project's tests. Nothing ran. Roll back: drop %s from "+
			"<fab home>/%s/settings.json", moduleRunnerKey, project, found, moduleRunnerKey, project), nil
	}
	runner := strings.Join(words, " ")
	script := engineStep.ReplaceAllStringFunc(command[2], func(hit string) string {
		m := engineStep.FindStringSubmatch(hit)
		return "timeout " + m[1] + " " + m[2] + " " + runner + ` "$1"` + m[3]
	})
	fmt.Fprintf(s.stderr(), "fab: %s for %s: each module runs under `%s`, not early's engine (its LANDFAST-ENGINE line names "+
		"what was shipped and checked, not what ran)\n", moduleRunnerKey, project, runner)
	return append(append(append([]string(nil), line[:cut+1]...), "bash", "-c"), script), "", nil
}

// NamedOwnProject returns --project P (before --) when P is a valid project ATOM (not _global) holding its own client root.
func (s *RouteState) NamedOwnProject(line []string) string {
	named := FlagValue(line, "project")
	if named == "" || !fabdAtom.MatchString(named) || slices.Contains(routeNotProjects, named) {
		return ""
	}
	own, err := s.RootOf(named)
	if err != nil || !HoldsClient(own) {
		return ""
	}
	return named
}

// --------------------------------------------------------------------------------------- root discovery & job probing

// ReadRoot returns the first enrolled root for node-wide reads: project's own root, box root, then any enrolled door.
func (s *RouteState) ReadRoot(project string) (string, error) {
	var roots []string
	if project != "" {
		own, err := s.RootOf(project)
		if err != nil {
			return "", err
		}
		roots = append(roots, own)
	}
	box, err := s.BoxRoot()
	if err != nil {
		return "", err
	}
	roots = append(append(roots, box), s.EnrolledRoots()...)
	if i := slices.IndexFunc(roots, HoldsClient); i >= 0 {
		return roots[i], nil
	}
	return "", nil
}

// EnrolledRoots returns enrolled client roots under FabHome, deduplicated to one root per distinct fabd door.
func (s *RouteState) EnrolledRoots() []string {
	paths := s.ProjectFiles("fabd-client", routeClientFile)
	slices.Sort(paths)
	var out []string
	seen := map[string]bool{}
	for _, path := range paths {
		var conf map[string]any
		if readJSONFile(path, &conf) != nil {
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

// OwnProject returns the calling working directory's registered project, or "".
func (s *RouteState) OwnProject() string {
	if checkout := RepoOf(nil); checkout != "" {
		if project, err := s.ProjectOf(checkout); err == nil {
			return project
		}
	}
	return ""
}

// AskedProjects returns candidate projects in discovery order: own, projects with default roots,
// settings files or onboarding records, registered projects, and "" (host default).
func (s *RouteState) AskedProjects(own string) []string {
	dirOf := func(paths []string, up int) []string {
		var out []string
		for _, path := range paths {
			dir := path
			for i := 0; i < up; i++ {
				dir = filepath.Dir(dir)
			}
			out = append(out, filepath.Base(dir))
		}
		slices.Sort(out)
		return out
	}
	list := []string{own}
	list = append(list, dirOf(s.ProjectFiles("fabd-client", routeClientFile), 2)...)
	list = append(list, dirOf(s.ProjectFiles("settings.json"), 1)...)
	list = append(list, dirOf(s.ProjectFiles(routeOnboardedFile), 1)...)
	var registered []string
	if records, err := s.Registered(); err == nil {
		for _, rec := range records {
			registered = append(registered, rec.Name)
		}
	}
	slices.Sort(registered)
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

// JobRootBinding is one candidate (root, FABD_PROJECT/FABD_REPO env overlay) for job-root discovery.
type JobRootBinding struct {
	Root  string
	Bound map[string]string
}

type routeRootGroup struct {
	root     string
	variants []JobRootBinding
	lead     *JobRootBinding
}

const (
	probeHeld = iota
	probeRefused
	probeSilent
	probeAbsent
	probeNotFound
)

// IndexedRoot is the binding the job-roots index records for job, with nothing asked of any fabd. False where the
// record is missing or old, its root holds no client, or the caller names another project: RootHolding then asks.
func (s *RouteState) IndexedRoot(job, named string) (string, map[string]string, bool) {
	rec, ok, fresh := lookupJobRootFreshAt(jobIndexAt(s.FabHome), job)
	if !ok || !fresh || named != "" && named != rec.Project || !HoldsClient(rec.Root) {
		return "", nil, false
	}
	bound := map[string]string{}
	if rec.Project != "" {
		bound = map[string]string{"FABD_PROJECT": rec.Project, "FABD_REPO": firstNonEmpty(rec.Repo, rec.Project)}
	}
	return rec.Root, bound, true
}

// RootHolding finds the enrolled client root (and optional box-root project binding) holding job.
// Asks named's own root first under its own name (the call's --project; "" asks the calling checkout's project), then
// the job-roots index's root and project, then bounded parallel probes over remaining distinct roots (retrying silent
// roots with patience), recording each hit in the index on return.
func (s *RouteState) RootHolding(job, named string) (string, map[string]string) {
	own := named
	if own == "" {
		own = s.OwnProject()
	}
	type candidate struct {
		real string
		JobRootBinding
	}
	var ordered []candidate
	seen := map[[2]string]bool{}
	for _, project := range s.AskedProjects(own) {
		root, err := s.RootOf(project)
		if err != nil {
			name := project
			if name == "" {
				name = "the host"
			}
			fmt.Fprintf(s.stderr(), "fab: %s's %s does not read (%v), so its client root is not asked for %s\n", name, clientRootKey, err, job)
			continue
		}
		candidates := []JobRootBinding{{Root: root, Bound: map[string]string{}}}
		if box, err := s.BoxRoot(); err == nil {
			if project == "" {
				candidates = append(candidates, JobRootBinding{Root: box, Bound: map[string]string{}})
			} else if name, err := s.RecordedName(project, box); err == nil && name != "" {
				candidates = append(candidates, JobRootBinding{Root: box, Bound: map[string]string{"FABD_PROJECT": name, "FABD_REPO": name}})
			}
		}
		for _, c := range candidates {
			if !HoldsClient(c.Root) {
				continue
			}
			key := [2]string{RealPath(c.Root), c.Bound["FABD_PROJECT"]}
			if seen[key] {
				continue
			}
			seen[key] = true
			ordered = append(ordered, candidate{key[0], c})
		}
	}
	if len(ordered) == 0 {
		return "", nil
	}
	groups := map[string]*routeRootGroup{}
	var order []string
	for _, c := range ordered {
		g, ok := groups[c.real]
		if !ok {
			g = &routeRootGroup{root: c.Root}
			groups[c.real] = g
			order = append(order, c.real)
		}
		if len(c.Bound) > 0 {
			g.variants = append(g.variants, c.JobRootBinding)
		}
	}
	split := -1
	index := jobIndexAt(s.FabHome)
	cachedRec, cachedOK, cachedFresh := lookupJobRootFreshAt(index, job)
	if cachedOK {
		rec := cachedRec
		if real := RealPath(rec.Root); groups[real] != nil {
			order = append([]string{real}, slices.DeleteFunc(order, func(r string) bool { return r == real })...)
			split = 1
			// The index's project is asked as it was recorded, whether or not a discovered variant spells it the same:
			// the submit path records fabd's canonical prj_ id, the variants carry onboarding names, and fabd reads both.
			if g := groups[real]; rec.Project != "" {
				g.lead = &JobRootBinding{Root: g.root, Bound: map[string]string{"FABD_PROJECT": rec.Project, "FABD_REPO": firstNonEmpty(rec.Repo, rec.Project)}}
				g.variants = slices.DeleteFunc(g.variants, func(v JobRootBinding) bool { return v.Bound["FABD_PROJECT"] == rec.Project })
			}
		}
	}
	if split < 0 && len(order) > 1 && own != "" {
		if root, err := s.RootOf(own); err == nil && order[0] == RealPath(root) {
			split = 1
		}
	}
	if named != "" {
		ownReal := ""
		if root, err := s.RootOf(named); err == nil && HoldsClient(root) {
			ownReal = RealPath(root)
			g := groups[ownReal]
			if g == nil {
				g = &routeRootGroup{root: root}
				groups[ownReal] = g
			}
			namedBinding := JobRootBinding{Root: root, Bound: map[string]string{"FABD_PROJECT": named, "FABD_REPO": named}}
			if g.lead != nil {
				if g.lead.Bound["FABD_PROJECT"] != named {
					g.variants = append(g.variants, namedBinding)
				}
			} else {
				g.lead = &namedBinding
			}
		}
		if box, err := s.BoxRoot(); err == nil {
			boxReal := RealPath(box)
			if g := groups[boxReal]; g != nil && boxReal != ownReal {
				if name, err := s.RecordedName(named, box); err == nil && name != "" {
					if i := slices.IndexFunc(g.variants, func(v JobRootBinding) bool { return v.Bound["FABD_PROJECT"] == name }); i >= 0 {
						lead := g.variants[i]
						lead.Root = box
						if g.lead == nil || g.lead.Bound["FABD_PROJECT"] != name {
							g.lead = &lead
							g.variants = slices.Delete(g.variants, i, i+1)
						}
						order = append([]string{boxReal}, slices.DeleteFunc(order, func(r string) bool { return r == boxReal })...)
						split = 1
					}
				}
			}
		}
		if ownReal != "" {
			order = append([]string{ownReal}, slices.DeleteFunc(order, func(r string) bool { return r == ownReal })...)
			split = 1
		}
	}
	roots := make([]*routeRootGroup, 0, len(order))
	for _, real := range order {
		roots = append(roots, groups[real])
	}
	boundMax := s.probeLimit(boundMaxKey, 8, 0)
	batches := [][]*routeRootGroup{roots}
	if split >= 0 {
		batches = [][]*routeRootGroup{roots[:split], roots[split:]}
	}
	var hit *JobRootBinding
	var silent []*routeRootGroup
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
		hitAbs, absErr := filepath.Abs(hit.Root)
		if !(cachedOK && cachedFresh && absErr == nil && jobRecordMatches(cachedRec, hitAbs, hit.Bound["FABD_PROJECT"], hit.Bound["FABD_REPO"])) {
			if err := recordJobRootAt(index, job, hit.Root, hit.Bound["FABD_PROJECT"], hit.Bound["FABD_REPO"]); err != nil {
				fmt.Fprintf(s.stderr(), "fab: %s found under %s, but the job-roots index did not take it (%v)\n", job, hit.Root, err)
			}
		}
		return hit.Root, hit.Bound
	}
	said := map[string]bool{}
	for _, note := range notes {
		if !said[note] {
			said[note] = true
			fmt.Fprintln(s.stderr(), note)
		}
	}
	return "", nil
}

func (s *RouteState) probeLimit(key string, fallback, floor int) int {
	value, err := s.Setting(key, "")
	if err != nil {
		fmt.Fprintf(s.stderr(), "fab: %s does not read (%v), so job-root discovery takes %d\n", key, err, fallback)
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

func probeOrdered(roots []*routeRootGroup, job string, timeout time.Duration, workers, boundMax int) (*JobRootBinding, []*routeRootGroup, []string) {
	type result struct {
		hit     *JobRootBinding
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
			hit, verdict, note := probeRoot(g, job, timeout, workers, boundMax)
			results[i] = result{hit, verdict, note}
		}()
	}
	wg.Wait()
	var silent []*routeRootGroup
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

func probeRoot(g *routeRootGroup, job string, timeout time.Duration, workers, boundMax int) (*JobRootBinding, int, string) {
	// missing: every binding asked so far answered NOT_FOUND, so the note says not found, never refused.
	quiet, elsewhere, missing := false, false, true
	if g.lead != nil {
		verdict := probeJobRoot(*g.lead, job, timeout)
		switch verdict {
		case probeHeld:
			return g.lead, probeHeld, ""
		case probeSilent:
			return nil, probeSilent, ""
		case probeRefused:
			elsewhere = true
		}
		missing = missing && verdict == probeNotFound
		// An indexed binding still counts toward the per-root budget on a miss: a responsive root is asked at most
		// 1 + routewrap.job_root_bound_max times a pass before any sweep (a silent root's patience pass asks again).
		boundMax = max(0, boundMax-1)
	}
	unbound := JobRootBinding{Root: g.root, Bound: map[string]string{}}
	verdict := probeJobRoot(unbound, job, timeout)
	missing = missing && verdict == probeNotFound
	switch verdict {
	case probeHeld:
		return &unbound, probeHeld, ""
	case probeSilent:
		return nil, probeSilent, ""
	}
	asked := g.variants[:min(boundMax, len(g.variants))]
	for _, v := range asked {
		verdict := probeJobRoot(v, job, timeout)
		missing = missing && verdict == probeNotFound
		switch verdict {
		case probeHeld:
			held := v
			return &held, probeHeld, ""
		case probeSilent:
			quiet = true
		case probeRefused:
			elsewhere = true
		}
	}
	rest := g.variants[len(asked):]
	note := ""
	switch {
	case len(rest) > 0 && elsewhere:
		// fabd said the job exists under a project none of the first boundMax bindings names: ask the rest.
		hit, silent := sweepVariants(rest, job, timeout, workers)
		if hit != nil {
			return hit, probeHeld, ""
		}
		quiet = quiet || silent
		note = fmt.Sprintf("fab: %s holds %s under a project none of its %d project bindings can read", g.root, job, len(g.variants))
	case len(rest) > 0 && missing:
		note = fmt.Sprintf("fab: %s: %s not found under %d of its %d project bindings; the other %d are not asked (%s)",
			g.root, job, len(asked), len(g.variants), len(rest), boundMaxKey)
	case len(rest) > 0:
		note = fmt.Sprintf("fab: %s refused %s unbound and under %d of its %d project bindings; the other %d are not asked (%s)",
			g.root, job, boundMax, len(g.variants), len(rest), boundMaxKey)
	}
	if quiet {
		return nil, probeSilent, note
	}
	return nil, probeRefused, note
}

// sweepVariants asks every variant, workers at a time, and stops at the first that holds the job.
func sweepVariants(variants []JobRootBinding, job string, timeout time.Duration, workers int) (*JobRootBinding, bool) {
	var next atomic.Int64
	var found atomic.Pointer[JobRootBinding]
	var silent atomic.Bool
	var wg sync.WaitGroup
	for range max(1, min(workers, len(variants))) {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for found.Load() == nil {
				i := int(next.Add(1)) - 1
				if i >= len(variants) {
					return
				}
				switch probeJobRoot(variants[i], job, timeout) {
				case probeHeld:
					held := variants[i]
					found.CompareAndSwap(nil, &held)
				case probeSilent:
					silent.Store(true)
				}
			}
		}()
	}
	wg.Wait()
	return found.Load(), silent.Load()
}

func probeJobRoot(b JobRootBinding, job string, timeout time.Duration) int {
	if !HoldsClient(b.Root) {
		return probeAbsent
	}
	binding, err := Bind(b.Root)
	if err != nil {
		return probeAbsent
	}
	if len(b.Bound) > 0 {
		binding.Project, binding.Repo = b.Bound["FABD_PROJECT"], b.Bound["FABD_REPO"]
	}
	_, err = Call(binding, proto.Request{Op: "job.get", Fields: map[string]any{"project": binding.Project, "job": job}}, "", timeout)
	var unreachable *Unreachable
	var refused *Refused
	switch {
	case err == nil:
		return probeHeld
	case errors.As(err, &unreachable):
		return probeSilent
	case binding.Project != "" && errors.As(err, &refused) && refused.Code == "FORBIDDEN" && refused.Detail == "DENIED":
		return probeRefused
	case binding.Project != "" && errors.As(err, &refused) && refused.Code == "NOT_FOUND":
		return probeNotFound
	}
	return probeAbsent
}

// --------------------------------------------------------------------------------------- unified routing decision API

type RouteOptions struct {
	ReleaseTree string
	LookupEnv   func(string) string
	Stderr      io.Writer
	// DeferSubmitOnboard lets the native submission parser refuse before onboarding a box project.
	DeferSubmitOnboard bool
}

// RouteDecision is the outcome of front routing for one fab invocation.
// If ExitCode != 0, nothing should be dispatched: print Refusal to stderr and exit ExitCode.
// Otherwise Line is the (possibly host/role/module-runner rewritten) argument list and Env holds
// the environment overlays (FABD_CLIENT_ROOT, optional FABD_PROJECT/FABD_REPO, FABD_DIALECT, FABD_EXIT_UNKNOWN).
type RouteDecision struct {
	Line     []string
	Root     string
	Bound    map[string]string
	Env      map[string]string
	ExitCode int
	Refusal  string
	// Onboard is non-nil when a native submit must onboard after its local admission checks.
	Onboard func() string
}

func routeRefusal(code int, format string, args ...any) *RouteDecision {
	return &RouteDecision{ExitCode: code, Refusal: fmt.Sprintf(format, args...)}
}

func routeAsksHelp(words []string) bool {
	head := beforeDash(words)
	return (len(words) > 0 && words[0] == "help") || slices.Contains(head, "--help") || slices.Contains(head, "-h")
}

func (s *RouteState) clientDecision(line []string, root string, bound map[string]string, runnerDialect bool) *RouteDecision {
	env := map[string]string{}
	if root != "" {
		env["FABD_CLIENT_ROOT"] = root
	}
	for name, value := range bound {
		if value != "" {
			env[name] = value
		}
	}
	if runnerDialect {
		env["FABD_DIALECT"] = "runner"
		env["FABD_EXIT_UNKNOWN"] = strconv.Itoa(computeUnknownExitCode)
	}
	return &RouteDecision{Line: line, Root: root, Bound: bound, Env: env}
}

func (s *RouteState) resolveDispatch(line []string) *RouteDecision {
	project := s.NamedOwnProject(line)
	var err error
	if project == "" {
		var why *NoProject
		checkout := RepoOf(line)
		if checkout != "" {
			var records []RegistryRecord
			if records, err = s.Registered(); err == nil {
				project, why = MatchProject(records, checkout)
			}
		}
		if err == nil && project == "" {
			project = unregisteredProject
			if why != nil && FlagValue(line, "project") == "" {
				why.SayOnce(s.stderr(), s.FabHome, checkout)
			}
		}
	}
	var root, refused string
	var bound map[string]string
	deferOnboard := s.deferSubmitOnboard && slices.Contains([]string{"test", "build", "run"}, line[0])
	if err == nil {
		broker := len(line) == 4 && line[0] == "test" && line[1] == "--repo" && line[3] == "--rung-wait-broker"
		root, bound, refused, err = s.ResolveBinding(project, true, !broker && !deferOnboard)
		deferOnboard = deferOnboard && !broker
	}
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read this call's project, route or client root (%v); nothing was sent", err)
	}
	if refused == "" {
		if line, refused, err = s.ModuleRunner(line, project); err != nil {
			return routeRefusal(2, "fab: %s for %s does not read (%v); nothing was sent", moduleRunnerKey, project, err)
		}
	}
	if refused != "" {
		return routeRefusal(2, "fab: REFUSED: %s", refused)
	}
	if role := RoleForm(line, root); role != nil {
		line = role
	}
	decision := s.clientDecision(line, root, bound, true)
	if decision.ExitCode == 0 && deferOnboard && bound != nil {
		decision.Onboard = func() string { return s.Onboard(project, root, bound["FABD_PROJECT"]) }
	}
	return decision
}

func (s *RouteState) resolveNodeRead(args []string) *RouteDecision {
	project := ""
	var err error
	if checkout := RepoOf(args); checkout != "" {
		project, err = s.ProjectOf(checkout)
	}
	root := ""
	if err == nil {
		root, err = s.ReadRoot(project)
	}
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read a fabd client root (%v)", err)
	}
	if root == "" {
		return routeRefusal(2, "fab: REFUSED: no fabd client root under this box's fab home binds a fabd, so `fab %s` has nothing to "+
			"read: enroll the box root (%s) or a project", args[0], boxRootKey)
	}
	return s.clientDecision(args, root, nil, true)
}

func (s *RouteState) resolveReadJob(job string, args []string) *RouteDecision {
	named := FlagValue(args, "project")
	if !fabdAtom.MatchString(named) || slices.Contains(routeNotProjects, named) {
		named = ""
	}
	held, bound := s.RootHolding(job, named)
	if held != "" {
		return s.clientDecision(args, held, bound, true)
	}
	unknown, err := RouteUnknownExit(s.Tree)
	if err != nil {
		unknown = 2
	}
	return routeRefusal(unknown, "fab: UNKNOWN: no enrolled fabd client root could read %s; nothing was sent", job)
}

// CheckRouteStart is routewrap.py native's partial-binding refusal: a binding name with no root or socket.
func CheckRouteStart(args []string, lookup func(string) string) *RouteDecision {
	if len(args) == 0 {
		return &RouteDecision{ExitCode: 2}
	}
	if lookup == nil {
		lookup = os.Getenv
	}
	if msg := CheckPartialEnv(lookup); msg != "" {
		return &RouteDecision{ExitCode: 2, Refusal: msg}
	}
	return nil
}

// checkRouteStart is the internal spelling ResolveCall and the resolvers use.
func checkRouteStart(args []string, lookup func(string) string) *RouteDecision {
	return CheckRouteStart(args, lookup)
}

func (s *RouteState) resolveJobRead(args []string) *RouteDecision {
	if job := JobNamed(args); job != "" {
		return s.resolveReadJob(job, args)
	}
	if args[0] == "status" && !NamesAJob(args) {
		return s.resolveNodeRead(args)
	}
	return routeRefusal(2, "fab %s: name a fabd job (job_ and 24 hex); a early runner's job is not read in fleet 0.1", args[0])
}

func (s *RouteState) ResolveServe(args []string, lookup func(string) string) *RouteDecision {
	if stop := checkRouteStart(args, lookup); stop != nil {
		return stop
	}
	if slices.Contains(RouteJobReads, args[0]) {
		return s.resolveJobRead(args)
	}
	if slices.Contains(RouteNodeReads, args[0]) {
		return s.resolveNodeRead(args)
	}
	line := args
	if !slices.Contains(RouteDispatchVerbs, args[0]) {
		if line = HostForm(args); line == nil {
			return routeRefusal(2, "fab %s: not in fleet 0.1 yet", args[0])
		}
	}
	return s.resolveDispatch(line)
}

func (s *RouteState) ResolveBind(args []string, lookup func(string) string) *RouteDecision {
	if stop := checkRouteStart(args, lookup); stop != nil {
		return stop
	}
	word := "fab " + args[0]
	if args[0] == "pr" {
		word = "fleet pr"
	}
	project := FlagValue(args, "project")
	if project == "" {
		var named []string
		if args[0] == "land" {
			if repo := FlagValue(args, "repo"); repo != "" {
				named = []string{"--repo", repo}
			}
		}
		if checkout := RepoOf(named); checkout != "" {
			found, err := s.ProjectOf(checkout)
			if err != nil {
				return routeRefusal(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
			}
			project = found
		}
	}
	if project == "" {
		if args[0] == "book" {
			root, err := s.BoxRoot()
			if err != nil {
				return routeRefusal(2, "fab: REFUSED: the front could not read this box's fabd client root (%v); nothing was sent", err)
			}
			if !HoldsClient(root) {
				return routeRefusal(2, "%s", BoxBookRefusal(root))
			}
			return s.clientDecision(args, root, nil, false)
		}
		cwd, _ := os.Getwd()
		return routeRefusal(2, "%s: REFUSED: %s is no registered project's checkout, so no fabd binds this call: run it from the "+
			"project's checkout, or name --project or --client-root", word, cwd)
	}
	if !validProjectSegment(project) || slices.Contains(routeNotProjects, project) {
		return routeRefusal(2, "%s: REFUSED: invalid project name %q; nothing was sent", word, project)
	}
	root, bound, refused, err := s.Resolve(project, !slices.Contains(RouteSelfReads, args[0]))
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read this call's project or client root (%v); nothing was sent", err)
	}
	if refused != "" {
		return routeRefusal(2, "fab: REFUSED: %s", refused)
	}
	return s.clientDecision(args, root, bound, false)
}

func ResolveCall(args []string, opts RouteOptions) *RouteDecision {
	if len(args) == 0 || routeAsksHelp(args[1:]) {
		return &RouteDecision{Line: args, Env: map[string]string{}}
	}
	lookup := opts.LookupEnv
	if lookup == nil {
		lookup = os.Getenv
	}
	root, explicit := lookup("FABD_CLIENT_ROOT"), false
	for i := 1; i < len(args) && args[i] != "--"; i++ {
		if args[i] == "--client-root" {
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "--") {
				return routeRefusal(2, "fab: --client-root needs a directory; nothing was sent")
			}
			root, explicit = args[i+1], true
			i++
		} else if v, ok := strings.CutPrefix(args[i], "--client-root="); ok {
			if v == "" || strings.HasPrefix(v, "--") {
				return routeRefusal(2, "fab: --client-root needs a directory; nothing was sent")
			}
			root, explicit = v, true
		}
	}
	if explicit || root != "" || lookup("FABD_SOCKET") != "" {
		line := args
		if hf := HostForm(args); hf != nil {
			line = hf
			if root != "" {
				if rf := RoleForm(line, root); rf != nil {
					line = rf
				}
			}
		}
		env := map[string]string{}
		if explicit {
			env["FABD_CLIENT_ROOT"] = root
		}
		return &RouteDecision{Line: line, Root: root, Env: env}
	}
	if msg := CheckPartialEnv(lookup); msg != "" {
		return &RouteDecision{ExitCode: 2, Refusal: msg}
	}
	s, err := NewRouteState(opts.ReleaseTree)
	if err != nil {
		return routeRefusal(2, "fab: REFUSED: the front could not read this call's homes (%v); nothing was sent", err)
	}
	if opts.Stderr != nil {
		s.Stderr = opts.Stderr
	}
	s.deferSubmitOnboard = opts.DeferSubmitOnboard
	verb := args[0]
	switch {
	case slices.Contains(RouteSelfReads, verb) || slices.Contains(RouteWorkflowVerbs, verb):
		return s.ResolveBind(args, lookup)
	case slices.Contains(RouteNodeReads, verb):
		return s.resolveNodeRead(args)
	case slices.Contains(RouteJobReads, verb):
		return s.resolveJobRead(args)
	case verb == "job":
		if job := JobNamed(args); job != "" {
			return s.resolveReadJob(job, args)
		}
		return s.resolveDispatch(args)
	case slices.Contains(RouteDispatchVerbs, verb):
		return s.resolveDispatch(args)
	default:
		if hf := HostForm(args); hf != nil {
			return s.resolveDispatch(hf)
		}
		return &RouteDecision{Line: args, Env: map[string]string{}}
	}
}
