// Package envhome is the Go port of the CLIENT-SAFE half of fleet/home.py —
// environment access and path/root resolution — for the compiled fleet
// client. Every exported function names the Python source line it mirrors;
// the fleetd-side halves (settings reads, /proc ancestry, write-on-read
// establishment) are deliberately absent.
//
// RESOLUTION MODEL. Python reads os.environ fresh per call; the client does
// the same through Resolver.environ, a func() map snapshot taken per call.
// Process is the production resolver; tests inject a fixed map. There is no
// package-level cache: a per-call env read is what makes a redirected
// FLEET_HOME visible to the next call, exactly as in Python.
//
// PANE-ENV CONTAGION HAZARD (fleet/home.py:109-121, owner-declared P0): an
// exported FLEET_CHAT_NAME outlives the pane that set it. Env returns the raw
// environment faithfully — identity binding is fleetd's job (roster
// disagreement refusal), NOT this package's. A client that trusts Env on a
// chat name inherits the hazard.
package envhome

import (
	"os"
	"os/user"
	"strconv"
	"strings"
)

// Module constants — the vocabulary fleetroots.py (fab/fleetroots.py) and
// home.py share, embedded here because the Go client cannot read the Python
// tree. These names move with the socket protocol version.
const (
	// Global is home.py:165 GLOBAL — the runtime/operator subtree name.
	Global = "_global"
	// FleetRoot is home.py:482 FLEET_ROOT (fleetroots.FLEET_ROOT) — the
	// install root directory name under a home.
	FleetRoot = ".fleet"
	// FabRoot is home.py:483 FAB_ROOT — fab's product root under a home.
	FabRoot = ".fab"
	// RootMarker is home.py:479 ROOT_MARKER (fleetroots.ROOT_MARKER) — the
	// file whose presence ESTABLISHES a product root; a bare directory
	// never does.
	RootMarker = ".root-established"
	// FabHomeEnv is home.py:485 FAB_HOME_ENV — the environment variable that
	// pins fab's root outright; otherwise the root comes from HOME or FabRoot.
	FabHomeEnv = "FAB_HOME"

	// PrefixFleet is envname.PREFIX (fleet/envname.py:20) — the one prefix
	// fleet reads, scrubs and lists overrides under.
	PrefixFleet = "FLEET_"
	// LegacyEnvPrefix is home.py:169 LEGACY_ENV_PREFIX — the oldest rung
	// env/env_pair read after the FLEET_ spelling.
	LegacyEnvPrefix = "MELD_"

	// InheritedProfileEnv mirrors envname.INHERITED_PROFILE_ENV
	// (fleet/envname.py:69): the inherited spellings of the signing-profile
	// claim no seat launch env keeps.
	InheritedProfileEnv0 = "FLEET_INHERITED_PROFILE"
	InheritedProfileEnv1 = "MELD_AGENT_PROFILE"
	// ProfileStamp is envname.PROFILE_STAMP (fleet/envname.py:78) — the
	// seat's own signing-profile stamp every launch-env writer sets.
	ProfileStamp = "FLEET_CELL_PROFILE"

	// Surface arm names — home.py:820-822 EXPLICIT/REDIRECTED/DEFAULT, the
	// trust-order labels surface_origin returns.
	ArmExplicit   = "EXPLICIT"
	ArmRedirected = "REDIRECTED"
	ArmDefault    = "DEFAULT"

	// Chat surface vocabulary (fleetroots.py:146-157 via home.py:824-829):
	// the shared chat bus name under a redirected root, its default tmpfs
	// path, and the chat node's tmpfs dirs.
	ChatSurfaceName = "chat"
	ChatDefaultDir  = "/dev/shm/fleet-chat"
	ChatNodeDir     = "/dev/shm/fleet-chat-node"
	ChatFailuresDir = "/dev/shm/fleet-chat-failures"
	RamSurfaceName  = "fleet-ram"
	RamFallbackTmpl = "/tmp/fleet-ram-%d"

	// CLI_NAMES vocabulary (home.py:192 = fleetroots COMMAND_COMPAT +
	// COMMAND_LIVE): every CLI name one checkout answers to, oldest
	// spelling first.
	CliNameFab   = "fab"
	CliNameFleet = "fleet"
)

// cliNames is home.py:192 CLI_NAMES — COMMAND_COMPAT + COMMAND_LIVE.
var cliNames = []string{CliNameFab, CliNameFleet}

// CliNames returns home.py:192 CLI_NAMES: the CLI names one checkout answers
// to ("fab", "fleet"), oldest spelling first.
func CliNames() []string { return append([]string(nil), cliNames...) }

// inherited maps each INHERITED_PROFILE_ENV name onto the bare name it
// stands in for — envname.py:75 INHERITED. The label fills
// FLEET_CELL_PROFILE only when no stamp is set.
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

// bare mirrors envname._bare (fleet/envname.py:111-112): strip the FLEET_
// prefix when present; the name may be bare or carry the prefix.
func bare(name string) string {
	return strings.TrimPrefix(name, PrefixFleet)
}

// Env mirrors home.py:172-177 env() over envname.get
// (fleet/envname.py:115-124). Rank order, exactly:
//
//  1. FLEET_<bare(name)>
//  2. the INHERITED rung — FLEET_INHERITED_PROFILE stands in for
//     CELL_PROFILE only (envname.py:71-78)
//  3. legacy MELD_<name> — home.py's own LEGACY_ENV_PREFIX rung
//
// `name` may be bare or carry the FLEET_ prefix, and the rungs disagree
// about it exactly as Python's do: envname.get strips the prefix for
// rungs 1-2, but home.py:176 concatenates LEGACY_ENV_PREFIX onto the
// ORIGINAL argument — so env("FLEET_HOME") reads MELD_FLEET_HOME, a name
// no launcher sets; the legacy rung effectively fires for bare names
// only. Kept verbatim; do not "fix" it to bare().
//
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

// Env is env() on the process environment (home.py:172).
func Env(name string, def string) (string, bool) { return Process.Env(name, def) }

// EnvNames mirrors home.py:180-184 env_names(): the environment NAMES
// env(name) reads, in rank order — ["FLEET_<name>", "MELD_<name>"]. The
// INHERITED rung is envname.get's, not env_names' list.
func (r Resolver) EnvNames(name string) []string {
	return []string{PrefixFleet + name, LegacyEnvPrefix + name}
}

// EnvNames is env_names() on the process environment.
func EnvNames(name string) []string { return Process.EnvNames(name) }

// EnvPair mirrors home.py:232-240 env_pair(): a value plus metadata
// selected atomically from ONE env namespace, so a preferred FLEET_ value
// never inherits stale MELD_ provenance. Rank order: every name in
// envname.PREFIXES (today the single "FLEET_" rung — NOTE: env_pair does
// NOT apply envname.get's INHERITED rung; that asymmetry is Python's, kept
// deliberately), then the legacy MELD_ pair.
//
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

// UserHome mirrors home.py:676-680 user_home(): os.path.expanduser("~") —
// $HOME first (a sandbox that sets HOME reads its own tree), then the
// account database, "~" literal when neither answers.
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

// AccountHome mirrors home.py:760-777 account_home(): the live root the
// ACCOUNT owns — <passwd home>/.fleet — so a process started with a
// redirected HOME still finds the real estate. Go's user.Current() is the
// getpwuid equivalent; when the account database cannot answer it falls
// back to default_home(), as Python's ImportError/KeyError arm does.
func (r Resolver) AccountHome() (string, error) {
	if u, err := user.Current(); err == nil && u.HomeDir != "" {
		return r.InstallRoot(u.HomeDir), nil
	}
	return r.DefaultHome()
}

// AccountHome is account_home() on the process environment.
func AccountHome() (string, error) { return Process.AccountHome() }

// InstallRoot mirrors fleetroots.install_root (fab/fleetroots.py:60-63,
// re-exported home.py:493-495): <base>/.fleet. Never creates anything.
func (r Resolver) InstallRoot(base string) string { return join(base, FleetRoot) }

// InstallRoot is install_root on any resolver (it reads no env).
func InstallRoot(base string) string { return Process.InstallRoot(base) }

// EstablishedRoot mirrors fleetroots.established_root
// (fab/fleetroots.py:66-69, re-exported home.py:488-490): <base>/<name> —
// the install root for FleetRoot, the product root for any other name.
func (r Resolver) EstablishedRoot(base, name string) string {
	return join(base, name)
}

// EstablishedRoot is established_root on any resolver.
func EstablishedRoot(base, name string) string { return Process.EstablishedRoot(base, name) }

// DefaultHome mirrors home.py:753-757 default_home(): what fleet_home()
// answers when NO env speaks — install_root(user_home()), i.e. ~/.fleet.
// (Python's docstring describes the pre-split ~/.fleet transition; the
// code is install_root unconditionally.)
func (r Resolver) DefaultHome() (string, error) {
	home, err := r.UserHome()
	if err != nil {
		return "", err
	}
	return r.InstallRoot(home), nil
}

// DefaultHome is default_home() on the process environment.
func DefaultHome() (string, error) { return Process.DefaultHome() }

// FleetRootLookup mirrors home.py:600-607 _fleet_root(): fleet_home()'s
// lookup WITHOUT the retired-root guard — env("HOME") (FLEET_HOME, then
// MELD_HOME) expanded+abspath'd, else default_home(). Exported under this
// name because FleetHome is the guarded spelling in Python; the client has
// no settings to run the guard, so this IS the client's fleet_home()
// resolution and callers that need "the raw lookup" and "the answer" get
// the same value. The retired-root refusal is fleetd's (category B).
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

// FabHome resolves the environment first, keeps an explicitly sandboxed HOME
// inside fleet's estate, and otherwise uses the ordinary .fab root.
func (r Resolver) FabHome() (string, error) {
	env := r.env()
	if pinned := env[FabHomeEnv]; pinned != "" {
		return abspath(expandUser(pinned, env))
	}
	if v, ok := r.Env("HOME", ""); ok && v != "" {
		return r.FleetHome()
	}
	return join(expandUser("~", env), FabRoot), nil
}

// FabHome is fab_home() on the process environment.
func FabHome() (string, error) { return Process.FabHome() }

// GlobalDir mirrors home.py:1309-1310 global_dir(): <fleet_home>/_global.
func (r Resolver) GlobalDir() (string, error) {
	root, err := r.FleetHome()
	if err != nil {
		return "", err
	}
	return join(root, Global), nil
}

// GlobalDir is global_dir() on the process environment.
func GlobalDir() (string, error) { return Process.GlobalDir() }

// StateDir mirrors home.py:1313-1318 state_dir(): fleet's OWN runtime
// state, <global dir>/.state — never fab's .state (fab_state_dir).
func (r Resolver) StateDir() (string, error) {
	g, err := r.GlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, ".state"), nil
}

// StateDir is state_dir() on the process environment.
func StateDir() (string, error) { return Process.StateDir() }

// FabGlobalDir mirrors home.py:808-812 fab_global_dir(): <fab_home>/_global
// — where fab-OWNED shared state lives.
func (r Resolver) FabGlobalDir() (string, error) {
	root, err := r.FabHome()
	if err != nil {
		return "", err
	}
	return join(root, Global), nil
}

// FabGlobalDir is fab_global_dir() on the process environment.
func FabGlobalDir() (string, error) { return Process.FabGlobalDir() }

// FabStateDir mirrors home.py:815-817 fab_state_dir(): <fab global
// dir>/.state — fab-owned runtime state.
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

// ProjectDir mirrors home.py:1429-1430 project_dir(): <fleet_home>/<name>.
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

// FabProjectDir mirrors home.py:1433-1438 fab_project_dir(): a project's
// dir under FAB's root, where its fab-owned subentries live.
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

// ProjectEntry mirrors home.py:1445-1452 project_entry(): <project>/<parts>
// under its OWNER's root — "fleet" -> fleet_home, "fab" -> fab_home (the
// PRODUCT_ROOTS table, home.py:1442). Python raises KeyError on an unknown
// owner; Go returns an error. The retired-root policy on the resolved root
// is category B and not applied.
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

// HistoryEntry mirrors home.py:1455-1457 history_entry(): project_entry
// for a history reader — the owner's path, nothing more.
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

// RuntimePath mirrors home.py:859-864 runtime_path(): one named runtime
// domain under the runtime project — <base>/_global/<domain>. root nil
// means fleet_home(); a non-nil root (even "") is used as given, matching
// Python's `root is None` test.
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

// RuntimeEntry mirrors home.py:891-892 runtime_entry():
// <runtime_path(domain)>/<parts...>.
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

// RuntimeHistoryEntry mirrors home.py:895-897 runtime_history_entry():
// runtime_entry for a history reader.
func (r Resolver) RuntimeHistoryEntry(domain string, parts ...string) (string, error) {
	return r.RuntimeEntry(domain, parts...)
}

// RuntimeHistoryEntry is runtime_history_entry() on the process environment.
func RuntimeHistoryEntry(domain string, parts ...string) (string, error) {
	return Process.RuntimeHistoryEntry(domain, parts...)
}

// RegistryPath mirrors home.py:1460-1463 registry_path(): the master
// project list, <global dir>/registry.json.
func (r Resolver) RegistryPath() (string, error) {
	g, err := r.GlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, "registry.json"), nil
}

// RegistryPath is registry_path() on the process environment.
func RegistryPath() (string, error) { return Process.RegistryPath() }

// AuthoredPath mirrors home.py:1466-1471 authored_path(): the AUTHORED
// registry layer under fab's root — <fab global dir>/registry-authored.json.
func (r Resolver) AuthoredPath() (string, error) {
	g, err := r.FabGlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, "registry-authored.json"), nil
}

// AuthoredPath is authored_path() on the process environment.
func AuthoredPath() (string, error) { return Process.AuthoredPath() }

// ScanRoots mirrors home.py:1414-1426 scan_roots(): FLEET_SCAN_ROOTS env
// (colon-separated), else ~/dev. Python reads os.environ directly — NOT
// env() — so the MELD_ rung does not apply; only the literal
// FLEET_SCAN_ROOTS name. `raw.split(":") if raw else [~/dev]` is a
// TRUTHINESS test: unset AND set-but-empty both answer ~/dev. Each root
// passes through expanduser; empties are dropped.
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

// ConfigDir resolves home.py:639-641 config_dir()'s PATH ONLY:
// _default_root((".config", "fleet")) — but WITHOUT the os.rename
// migration, which is category C (write-on-read). Returns
// <user_home>/.config/fleet.
func (r Resolver) ConfigDir() (string, error) {
	home, err := r.UserHome()
	if err != nil {
		return "", err
	}
	return join(home, ".config", "fleet"), nil
}

// ConfigDir is config_dir()'s path resolution on the process environment.
func ConfigDir() (string, error) { return Process.ConfigDir() }

// CacheDir resolves home.py:650-652 cache_dir()'s PATH ONLY:
// env("CACHE_DIR") else <user_home>/.cache/fleet — WITHOUT the
// _default_root rename migration (category C). Python's `or` treats an
// empty CACHE_DIR as unset.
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

// AdoptedMemoryDir mirrors home.py:1474-1482 adopted_memory_dir(): the
// already-live personal-knowledge store this user's agents write today —
// ~/.claude/projects/<slug-of-home>/memory. fleet ADOPTS it in place.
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

// ClaudeMemoryDirFor mirrors home.py:1485-1490
// claude_memory_dir_for(path): the claude per-project memory dir for an
// arbitrary project path — the slug is of the ARGUMENT, but the dir always
// hangs under ~ (exists only if claude sessions ran there).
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
