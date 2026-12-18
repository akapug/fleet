package envhome


import (
	"fmt"
	"os"
	"strings"
)

// realpath runs on BOTH sides of the redirected comparison, so a
// FLEET_HOME spelled as the default through a symlink is the same root,
// not an isolation request.
func (r Resolver) SurfaceOrigin(envName, name, def string, readonly bool) (string, string, error) {
	if explicit, ok := r.Env(envName, ""); ok && explicit != "" {
		return explicit, ArmExplicit, nil
	}
	root, err := r.FleetHome()
	if err != nil {
		return "", "", err
	}
	rp, err := realpath(root)
	if err != nil {
		return "", "", err
	}
	dh, err := r.DefaultHome()
	if err != nil {
		return "", "", err
	}
	rd, err := realpath(dh)
	if err != nil {
		return "", "", err
	}
	ah, err := r.AccountHome()
	if err != nil {
		return "", "", err
	}
	ra, err := realpath(ah)
	if err != nil {
		return "", "", err
	}
	if rp != rd || rd != ra {
		surface := name
		if envName == "CHAT_DIR" {
			surface = ChatSurfaceName
		}
		return join(root, surface), ArmRedirected, nil
	}
	p, err := defaultSurface(def, readonly)
	if err != nil {
		return "", "", err
	}
	return p, ArmDefault, nil
}

// SurfaceOrigin is surface_origin on the process environment.
func SurfaceOrigin(envName, name, def string, readonly bool) (string, string, error) {
	return Process.SurfaceOrigin(envName, name, def, readonly)
}

func (r Resolver) SurfaceDir(envName, name, def string) (string, error) {
	p, _, err := r.SurfaceOrigin(envName, name, def, false)
	return p, err
}

// SurfaceDir is surface_dir() on the process environment.
func SurfaceDir(envName, name, def string) (string, error) {
	return Process.SurfaceDir(envName, name, def)
}

func (r Resolver) ChatDir() (string, error) {
	return r.SurfaceDir("CHAT_DIR", ChatSurfaceName, ChatDefaultDir)
}

// ChatDir is chat_dir() on the process environment.
func ChatDir() (string, error) { return Process.ChatDir() }

func (r Resolver) ChatDirReadonly() (string, error) {
	p, _, err := r.SurfaceOrigin("CHAT_DIR", ChatSurfaceName, ChatDefaultDir, true)
	return p, err
}

// ChatDirReadonly is chat_dir_readonly() on the process environment.
func ChatDirReadonly() (string, error) { return Process.ChatDirReadonly() }

func SurfaceRoot(path string, older ...string) (string, error) {
	var present []string
	for _, root := range append([]string{path}, older...) {
		if _, err := os.Lstat(root); err != nil {
			if os.IsNotExist(err) {
				continue
			}
			return "", err
		}
		present = append(present, root)
	}
	seen := make(map[string]bool, len(present))
	for _, p := range present {
		rp, err := realpath(p)
		if err != nil {
			return "", err
		}
		seen[rp] = true
	}
	if len(seen) > 1 {
		return "", fmt.Errorf("split fleet state roots: %s all exist; authority is UNKNOWN; refusing to merge",
			strings.Join(present, " and "))
	}
	for _, p := range present {
		if p == path {
			return path, nil
		}
	}
	if len(present) == 0 {
		return path, nil
	}
	return present[0], nil
}
