// RESOLUTION MODEL. Python reads os.environ fresh per call; the client does
// the same through Resolver.environ, a func() map snapshot taken per call.
// Process is the production resolver; tests inject a fixed map. There is no
// package-level cache: a per-call env read is what makes a redirected
// FLEET_HOME visible to the next call, exactly as in Python.
package envhome

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
)

// Module constants — the vocabulary fleetroots.py (fab/fleetroots.py) and
// home.py share, embedded here because the Go client cannot read the Python
// tree. These names move with the socket protocol version.
const (
	Global = "_global"
	FleetRoot = ".fleet"
	FabRoot = ".fab"
	FabHomeEnv = "FAB_HOME"

	PrefixFleet = "FLEET_"
	LegacyEnvPrefix = "MELD_"

	InheritedProfileEnv0 = "FLEET_INHERITED_PROFILE"
	InheritedProfileEnv1 = "MELD_AGENT_PROFILE"
	ProfileStamp = "FLEET_CELL_PROFILE"

	ChatDefaultDir = "/dev/shm/fleet-chat"
)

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

func (r Resolver) EnvNames(name string) []string {
	return []string{PrefixFleet + name, LegacyEnvPrefix + name}
}

// EnvNames is env_names() on the process environment.
func EnvNames(name string) []string { return Process.EnvNames(name) }

func (r Resolver) UserHome() (string, error) {
	return userHome(r.env())
}

func userHome(env map[string]string) (string, error) {
	// user_home() IS os.path.expanduser("~") verbatim — delegate so the
	// rstrip/or-sep tails above apply here too (HOME="" answers "/",
	// HOME="/h/" answers "/h"). The error return is vestigial: expanduser
	// never fails, it answers the literal "~".
	return expandUser("~", env), nil
}

func (r Resolver) InstallRoot(base string) string { return join(base, FleetRoot) }

func (r Resolver) DefaultHome() (string, error) {
	home, err := r.UserHome()
	if err != nil {
		return "", err
	}
	return r.InstallRoot(home), nil
}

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

func (r Resolver) FabGlobalDir() (string, error) {
	root, err := r.FabHome()
	if err != nil {
		return "", err
	}
	return join(root, Global), nil
}

func (r Resolver) FabStateDir() (string, error) {
	g, err := r.FabGlobalDir()
	if err != nil {
		return "", err
	}
	return join(g, ".state"), nil
}

// FabStateDir is fab_state_dir() on the process environment.
func FabStateDir() (string, error) { return Process.FabStateDir() }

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
