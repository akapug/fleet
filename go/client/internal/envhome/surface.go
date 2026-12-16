package envhome

// Surface resolution — the client-safe port of home.py:900-988
// (default_surface, surface_origin, _surface_origin, surface_dir) plus
// fleetroots.surface_root (fab/fleetroots.py:165-185, re-exported
// home.py:834). This is the arm law that decides where the chat surface
// lives: an explicit FLEET_CHAT_DIR, a redirected FLEET_HOME pulling the
// whole surface under the root, or the /dev/shm RAM default.
//
// NOT ported: resolved_once/once (home.py:1004-1031, the thread-local
// per-build memo — a per-call cost the compiled client does not need to
// amortize), chat_dir's FLEET_CHAT_DIR consumers beyond SurfaceDir, and
// every write-side establisher (ram_root's hardened block, ensure_chat_dir,
// adopt_flat_layout — all category C).

import (
	"fmt"
	"os"
	"strings"
)

// SurfaceOrigin mirrors home.py:918-969 surface_origin +
// _surface_origin (972-988): (path, WHICH ARM CHOSE IT). Three arms, in
// trust order:
//
//	explicit   FLEET_<envName> (env(), so MELD_<envName> is the legacy
//	           rung) — the operator chose.
//	redirected FLEET_HOME points off the live roots — the surface follows
//	           as <root>/<name>; for envName "CHAT_DIR" the name is
//	           ChatSurfaceName ("chat"), as home.py:984-985 does.
//	default    the shared machine bus — defaultSurface's answer.
//
// realpath runs on BOTH sides of the redirected comparison, so a
// FLEET_HOME spelled as the default through a symlink is the same root,
// not an isolation request.
//
// readonly mirrors chat_dir_readonly's arm (home.py:553): on a host
// whose default needs establishment the read-only spelling REFUSES
// rather than creating — and since establishment is category C, BOTH
// spellings refuse here; the client never establishes a RAM root.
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
	// A root off the live spellings is a sandbox: off ~/.fleet
	// (FLEET_HOME redirected) or off the account's own root ($HOME
	// redirected). home.py:981 compares SETS, not membership:
	//   {root} != {realpath(default_home()), realpath(account_home())}
	// {root} has one element; the right side has one element only when
	// default_home and account_home realpath to the SAME root (i.e. $HOME
	// is not redirected off the passwd home). The sets are equal — and the
	// DEFAULT arm reachable — only when rd == ra AND rp == rd. A $HOME
	// redirected off the account's passwd home makes rd != ra, so the
	// condition is vacuously true and the surface is REDIRECTED even when
	// fleet_home still spells the default root — the "HOME=<tmp> alone
	// left an empty estate on the live bus" clause (home.py:930-932).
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

// SurfaceDir mirrors home.py:1034-1036 surface_dir(): the resolved
// surface path — surface_origin's first return.
func (r Resolver) SurfaceDir(envName, name, def string) (string, error) {
	p, _, err := r.SurfaceOrigin(envName, name, def, false)
	return p, err
}

// SurfaceDir is surface_dir() on the process environment.
func SurfaceDir(envName, name, def string) (string, error) {
	return Process.SurfaceDir(envName, name, def)
}

// ChatDir mirrors home.py:1529-1536 chat_dir(): FLEET_CHAT_DIR else the
// RAM room dir — derived via surface_dir("CHAT_DIR", "chat",
// "/dev/shm/fleet-chat"). A redirected FLEET_HOME pulls the WHOLE chat
// surface under itself.
func (r Resolver) ChatDir() (string, error) {
	return r.SurfaceDir("CHAT_DIR", ChatSurfaceName, ChatDefaultDir)
}

// ChatDir is chat_dir() on the process environment.
func ChatDir() (string, error) { return Process.ChatDir() }

// ChatDirReadonly mirrors home.py:1539-1553 chat_dir_readonly(): the
// canonical chat surface without RAM establishment — the readonly arm of
// surface_origin. A default needing establishment is UNKNOWN; this
// returns an error rather than create or chmod it (task/11134).
func (r Resolver) ChatDirReadonly() (string, error) {
	p, _, err := r.SurfaceOrigin("CHAT_DIR", ChatSurfaceName, ChatDefaultDir, true)
	return p, err
}

// ChatDirReadonly is chat_dir_readonly() on the process environment.
func ChatDirReadonly() (string, error) { return Process.ChatDirReadonly() }

// SurfaceRoot mirrors fleetroots.surface_root (fab/fleetroots.py:165-185,
// re-exported home.py:834): select ONE whole identity domain among `path`
// (canonical) and its `older` spellings, refusing two distinct
// established roots. A spelling that is a symlink to another present
// spelling is the same estate. The canonical path answers when present or
// when no spelling is; else the first present older spelling. lstat
// errors other than absence propagate — an unstatable root is UNKNOWN,
// never silently fresh.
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
