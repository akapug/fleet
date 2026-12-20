// RESOLUTION MODEL. Python reads os.environ fresh per call; the client does
// the same through Resolver.environ, a func() map snapshot taken per call.
// Process is the production resolver; tests inject a fixed map. There is no
// package-level cache: a per-call env read is what makes a redirected
// FLEET_HOME visible to the next call, exactly as in Python.
package envhome

import (
	"errors"
	"os"
	"os/user"
	"path/filepath"
	"strconv"
	"strings"
)

// Module constants — the vocabulary fleetroots.py (fab/fleetroots.py) and
// home.py share, embedded here because the Go client cannot read the Python
// tree. These names move with the socket protocol version.
const (
	Global = "_global"
	FleetRoot = ".fleet"
	FabRoot = ".fab"
	RootMarker = ".root-established"
	FabHomeEnv = "FAB_HOME"

	PrefixFleet = "FLEET_"
	LegacyEnvPrefix = "MELD_"

	InheritedProfileEnv0 = "FLEET_INHERITED_PROFILE"
	InheritedProfileEnv1 = "MELD_AGENT_PROFILE"
	ProfileStamp = "FLEET_CELL_PROFILE"

	ArmExplicit   = "EXPLICIT"
	ArmRedirected = "REDIRECTED"
	ArmDefault    = "DEFAULT"

	ChatSurfaceName = "chat"
	ChatDefaultDir  = "/dev/shm/fleet-chat"
	ChatNodeDir     = "/dev/shm/fleet-chat-node"
	ChatFailuresDir = "/dev/shm/fleet-chat-failures"
	RamSurfaceName  = "fleet-ram"
	RamFallbackTmpl = "/tmp/fleet-ram-%d"

	CliNameFab   = "fab"
	CliNameFleet = "fleet"
)

var cliNames = []string{CliNameFab, CliNameFleet}

func CliNames() []string { return append([]string(nil), cliNames...) }

var inherited = map[string]string{
	InheritedProfileEnv0: "CELL_PROFILE",
}

// Resolver carries the environment source every lookup reads. A nil
// Resolver (or a nil environ) means the process environment — the
// production path. environ returns a FRESH snapshot per call, matching
// Python's per-call os.environ read; tests inject a fixed map.
type Resolver struct {
	environ func() map[string]string
}

// Process is the production resolver: os.Environ snapshot per call.
var Process = Resolver{environ: processEnviron}

func processEnviron() map[string]string {
	env := make(map[string]string, 64)
	for _, kv := range os.Environ() {
		if i := strings.IndexByte(kv, '='); i >= 0 {
			env[kv[:i]] = kv[i+1:]
		}
	}
	return env
}

// EnvMap returns a Resolver over a fixed environment map (tests, and any
// caller that already holds a snapshot). The map is read, never mutated.
func EnvMap(env map[string]string) Resolver {
	return Resolver{environ: func() map[string]string {
		out := make(map[string]string, len(env))
		for k, v := range env {
			out[k] = v
		}
		return out
	}}
}

func (r Resolver) env() map[string]string {
	if r.environ == nil {
		return processEnviron()
	}
	return r.environ()
}

func bare(name string) string {
	return strings.TrimPrefix(name, PrefixFleet)
}

// ok reports that a rung SPOKE (an empty-string value still counts, as
// Python's `is not None` does); when no rung speaks the answer is
// (def, false) — Python's `default if v is None else v`.
func (r Resolver) Env(name string, def string) (string, bool) {
	env := r.env()
	b := bare(name)
	if v, ok := env[PrefixFleet+b]; ok {
		return v, true
	}
	for k, ib := range inherited {
		if ib == b {
			if v, ok := env[k]; ok {
				return v, true
			}
		}
	}
	if v, ok := env[LegacyEnvPrefix+name]; ok {
		return v, true
	}
	return def, false
}

func Env(name string, def string) (string, bool) { return Process.Env(name, def) }

func (r Resolver) EnvNames(name string) []string {
	return []string{PrefixFleet + name, LegacyEnvPrefix + name}
}

// EnvNames is env_names() on the process environment.
func EnvNames(name string) []string { return Process.EnvNames(name) }

// Returns (value, companion, ok): ok reports that AT LEAST ONE of the two
// legs resolved in the winning namespace — Python returns the pair
// unconditionally, so a set companion beside an unset value still answers
// ("", companion, true).
func (r Resolver) EnvPair(name, companion string) (string, string, bool) {
	env := r.env()
	// envname.PREFIXES is ("FLEET_",) — one rung today. env_pair iterates
	// the tuple rather than calling envname.get precisely so the INHERITED
	// rung does NOT apply here — kept asymmetric on purpose.
	if v, ok := env[PrefixFleet+name]; ok {
		c, _ := env[PrefixFleet+companion]
		return v, c, true
	}
	v, vok := env[LegacyEnvPrefix+name]
	c, cok := env[LegacyEnvPrefix+companion]
	return v, c, vok || cok
}

// EnvPair is env_pair() on the process environment.
func EnvPair(name, companion string) (string, string, bool) {
	return Process.EnvPair(name, companion)
}

func (r Resolver) UserHome() (string, error) {
	return userHome(r.env())
}

// UserHome is user_home() on the process environment.
func UserHome() (string, error) { return Process.UserHome() }

func userHome(env map[string]string) (string, error) {
	// user_home() IS os.path.expanduser("~") verbatim — delegate so the
	// rstrip/or-sep tails above apply here too (HOME="" answers "/",
	// HOME="/h/" answers "/h"). The error return is vestigial: expanduser
	// never fails, it answers the literal "~".
	return expandUser("~", env), nil
}

func (r Resolver) AccountHome() (string, error) {
	if u, err := user.Current(); err == nil && u.HomeDir != "" {
		return r.InstallRoot(u.HomeDir), nil
	}
	return r.DefaultHome()
}

// AccountHome is account_home() on the process environment.
func AccountHome() (string, error) { return Process.AccountHome() }

func (r Resolver) InstallRoot(base string) string { return join(base, FleetRoot) }

// InstallRoot is install_root on any resolver (it reads no env).
func InstallRoot(base string) string { return Process.InstallRoot(base) }

func (r Resolver) EstablishedRoot(base, name string) string {
	return join(base, name)
}

// EstablishedRoot is established_root on any resolver.
func EstablishedRoot(base, name string) string { return Process.EstablishedRoot(base, name) }

func (r Resolver) DefaultHome() (string, error) {
	home, err := r.UserHome()
	if err != nil {
		return "", err
	}
	return r.InstallRoot(home), nil
}

// DefaultHome is default_home() on the process environment.
func DefaultHome() (string, error) { return Process.DefaultHome() }

func (r Resolver) FleetRootLookup() (string, error) {
	if v, ok := r.Env("HOME", ""); ok && v != "" {
		abs, err := abspath(expandUser(v, r.env()))
		if err != nil {
			return "", err
		}
		return abs, nil
	}
	return r.DefaultHome()
}

// FleetHome mirrors home.py fleet_home()'s environment/root resolution.
func (r Resolver) FleetHome() (string, error) { return r.FleetRootLookup() }

// FleetHome is fleet_home() on the process environment.
func FleetHome() (string, error) { return Process.FleetHome() }

// FabHome follows fleetd-infra's fabhome::fab_home_in. Only the default
// fleet uses its sibling .fab; a sandbox keeps its own spelling.
func (r Resolver) FabHome() (string, error) {
	env := r.env()
	home := env["HOME"]
	absolute := func(path string) (string, error) {
		if home != "" && (path == "~" || strings.HasPrefix(path, "~/")) {
			path = filepath.Join(home, path[1:])
		}
		return filepath.Abs(path)
	}
	if pin := env[FabHomeEnv]; pin != "" {
		return absolute(pin)
	}
	named, _ := r.Env("HOME", "")
	if named != "" {
		fleet, err := absolute(named)
		if err != nil || home == "" {
			return fleet, err
		}
		root, err := filepath.Abs(filepath.Join(home, FleetRoot))
		if err != nil {
			return "", err
		}
		if fleet != root {
			a, ea := filepath.EvalSymlinks(fleet)
			b, eb := filepath.EvalSymlinks(root)
			if ea != nil || eb != nil || a != b {
				return fleet, nil
			}
		}
	}
	if home == "" {
		return "", errors.New("no fab home: set FAB_HOME, FLEET_HOME, MELD_HOME or HOME")
	}
	return filepath.Abs(filepath.Join(home, FabRoot))
}

// FabHome is fab_home() on the process environment.
func FabHome() (string, error) { return Process.FabHome() }

func (r Resolver) GlobalDir() (string, error) {
	root, err := r.FleetHome()
	if err != nil {
		return "", err
	}
	return join(root, Global), nil
}

// GlobalDir is global_dir() on the process environment.
func GlobalDir() (string, error) { return Process.GlobalDir() }

func (r Resolver) StateDir() (string, error) {
	g, err := r.GlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, ".state"), nil
}

// StateDir is state_dir() on the process environment.
func StateDir() (string, error) { return Process.StateDir() }

func (r Resolver) FabGlobalDir() (string, error) {
	root, err := r.FabHome()
	if err != nil {
		return "", err
	}
	return join(root, Global), nil
}

// FabGlobalDir is fab_global_dir() on the process environment.
func FabGlobalDir() (string, error) { return Process.FabGlobalDir() }

func (r Resolver) FabStateDir() (string, error) {
	g, err := r.FabGlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, ".state"), nil
}

// FabStateDir is fab_state_dir() on the process environment.
func FabStateDir() (string, error) { return Process.FabStateDir() }

// validatePathSegment rejects empty segments, path separators, and dot traversals
// so caller-supplied project names or entry components cannot escape their root.
func validatePathSegment(name string) error {
	if name == "" || name == "." || name == ".." || strings.ContainsAny(name, `/\`) {
		return &InvalidNameError{Name: name}
	}
	return nil
}

// InvalidNameError reports a project or entry segment containing traversal characters.
type InvalidNameError struct{ Name string }

func (e *InvalidNameError) Error() string {
	return "envhome: invalid project path segment " + strconv.Quote(e.Name)
}

func (r Resolver) ProjectDir(name string) (string, error) {
	if err := validatePathSegment(name); err != nil {
		return "", err
	}
	root, err := r.FleetHome()
	if err != nil {
		return "", err
	}
	return join(root, name), nil
}

// ProjectDir is project_dir() on the process environment.
func ProjectDir(name string) (string, error) { return Process.ProjectDir(name) }

func (r Resolver) FabProjectDir(name string) (string, error) {
	if err := validatePathSegment(name); err != nil {
		return "", err
	}
	root, err := r.FabHome()
	if err != nil {
		return "", err
	}
	return join(root, name), nil
}

// FabProjectDir is fab_project_dir() on the process environment.
func FabProjectDir(name string) (string, error) { return Process.FabProjectDir(name) }

func (r Resolver) ProjectEntry(project string, owner string, parts ...string) (string, error) {
	if err := validatePathSegment(project); err != nil {
		return "", err
	}
	for _, part := range parts {
		if err := validatePathSegment(part); err != nil {
			return "", err
		}
	}
	var root string
	var err error
	switch owner {
	case "fleet":
		root, err = r.FleetHome()
	case "fab":
		root, err = r.FabHome()
	default:
		return "", &UnknownOwnerError{Owner: owner}
	}
	if err != nil {
		return "", err
	}
	return join(append([]string{root, project}, parts...)...), nil
}

// ProjectEntry is project_entry() on the process environment.
func ProjectEntry(project, owner string, parts ...string) (string, error) {
	return Process.ProjectEntry(project, owner, parts...)
}

func (r Resolver) HistoryEntry(project, owner string, parts ...string) (string, error) {
	return r.ProjectEntry(project, owner, parts...)
}

// HistoryEntry is history_entry() on the process environment.
func HistoryEntry(project, owner string, parts ...string) (string, error) {
	return Process.HistoryEntry(project, owner, parts...)
}

// UnknownOwnerError is project_entry's KeyError equivalent.
type UnknownOwnerError struct{ Owner string }

func (e *UnknownOwnerError) Error() string {
	return "envhome: unknown project owner " + strconv.Quote(e.Owner)
}

func (r Resolver) RuntimePath(domain string, root *string) (string, error) {
	base := ""
	if root == nil {
		var err error
		base, err = r.FleetHome()
		if err != nil {
			return "", err
		}
	} else {
		base = *root
	}
	return join(base, Global, domain), nil
}

// RuntimePath is runtime_path() on the process environment.
func RuntimePath(domain string, root *string) (string, error) {
	return Process.RuntimePath(domain, root)
}

func (r Resolver) RuntimeEntry(domain string, parts ...string) (string, error) {
	p, err := r.RuntimePath(domain, nil)
	if err != nil {
		return "", err
	}
	return join(append([]string{p}, parts...)...), nil
}

// RuntimeEntry is runtime_entry() on the process environment.
func RuntimeEntry(domain string, parts ...string) (string, error) {
	return Process.RuntimeEntry(domain, parts...)
}

func (r Resolver) RuntimeHistoryEntry(domain string, parts ...string) (string, error) {
	return r.RuntimeEntry(domain, parts...)
}

// RuntimeHistoryEntry is runtime_history_entry() on the process environment.
func RuntimeHistoryEntry(domain string, parts ...string) (string, error) {
	return Process.RuntimeHistoryEntry(domain, parts...)
}

func (r Resolver) RegistryPath() (string, error) {
	g, err := r.GlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, "registry.json"), nil
}

// RegistryPath is registry_path() on the process environment.
func RegistryPath() (string, error) { return Process.RegistryPath() }

func (r Resolver) AuthoredPath() (string, error) {
	g, err := r.FabGlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, "registry-authored.json"), nil
}

// AuthoredPath is authored_path() on the process environment.
func AuthoredPath() (string, error) { return Process.AuthoredPath() }

func (r Resolver) ScanRoots() ([]string, error) {
	env := r.env()
	raw := env["FLEET_SCAN_ROOTS"]
	var roots []string
	if raw != "" {
		roots = strings.Split(raw, ":")
	} else {
		home, err := userHome(env)
		if err != nil {
			return nil, err
		}
		roots = []string{join(home, "dev")}
	}
	out := make([]string, 0, len(roots))
	for _, p := range roots {
		if p == "" {
			continue
		}
		out = append(out, expandUser(p, env))
	}
	return out, nil
}

// ScanRoots is scan_roots() on the process environment.
func ScanRoots() ([]string, error) { return Process.ScanRoots() }

func (r Resolver) ConfigDir() (string, error) {
	home, err := r.UserHome()
	if err != nil {
		return "", err
	}
	return join(home, ".config", "fleet"), nil
}

// ConfigDir is config_dir()'s path resolution on the process environment.
func ConfigDir() (string, error) { return Process.ConfigDir() }

func (r Resolver) CacheDir() (string, error) {
	if v, ok := r.Env("CACHE_DIR", ""); ok && v != "" {
		return v, nil
	}
	home, err := r.UserHome()
	if err != nil {
		return "", err
	}
	return join(home, ".cache", "fleet"), nil
}

// CacheDir is cache_dir()'s path resolution on the process environment.
func CacheDir() (string, error) { return Process.CacheDir() }

// claudeSlug mirrors re.sub(r"[^A-Za-z0-9-]", "-", s) RUNE-wise: Python's
// pattern matches per character, so one multi-byte rune becomes ONE "-",
// never one per byte. "/" needs no special case — it is outside the
// allowed class, so the replace("/", "-") pre-pass and the sub agree.
func claudeSlug(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for _, r := range s {
		if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') ||
			(r >= '0' && r <= '9') || r == '-' {
			b.WriteRune(r)
		} else {
			b.WriteByte('-')
		}
	}
	return b.String()
}

func (r Resolver) AdoptedMemoryDir() (string, error) {
	home, err := userHome(r.env())
	if err != nil {
		return "", err
	}
	slugged := claudeSlug(strings.ReplaceAll(home, "/", "-"))
	return join(home, ".claude", "projects", slugged, "memory"), nil
}

// AdoptedMemoryDir is adopted_memory_dir() on the process environment.
func AdoptedMemoryDir() (string, error) { return Process.AdoptedMemoryDir() }

func (r Resolver) ClaudeMemoryDirFor(path string) (string, error) {
	home, err := userHome(r.env())
	if err != nil {
		return "", err
	}
	slugged := claudeSlug(strings.ReplaceAll(path, "/", "-"))
	return join(home, ".claude", "projects", slugged, "memory"), nil
}

// ClaudeMemoryDirFor is claude_memory_dir_for() on the process environment.
func ClaudeMemoryDirFor(path string) (string, error) {
	return Process.ClaudeMemoryDirFor(path)
}
