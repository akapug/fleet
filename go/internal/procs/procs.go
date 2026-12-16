// Package procs caps the Go runtime's processor count in the compiled clients, fleetc and fabc. Each main package
// imports it for effect, so its init runs before the main package's own: as early as a program's code can run.
//
// WHY. Every hook call, `fab` and `fleet` verb is a fresh, short process, and the runtime sizes itself for a long one:
// GOMAXPROCS Ps from the CPU count (24 on the hub, or the cgroup's cpu.max), and each goroutine made runnable while a P
// sits idle wakes a spinning OS thread for it. Measured 12-04 on the hub (strace -f -e clone,clone3 over a fake front,
// go1.27.1 `fleetc hook`): 6-8 thread births per call at the default against 4-5 at one P, with no GC cycle in a hook
// call to need a second one. The hub's task-births bar (< 150/s) pays for each of them; these clients forward a call and
// wait on a socket, and parallel CPU is not what they are for.
//
// SETTING. FLEET_CLIENT_GOMAXPROCS (Default 1) is read from the environment like the client's other FLEET_HOOK_*
// settings, because it must be known before anything else runs; 0 leaves the runtime's own choice (the rollback). A
// GOMAXPROCS the caller exported wins over both: the runtime already applied it, and this package leaves it alone.
// The cap is this process's own: it is not exported, so a child the client starts sizes itself.
package procs

import (
	"os"
	"runtime"
	"strconv"
)

const (
	// Env names the setting.
	Env = "FLEET_CLIENT_GOMAXPROCS"
	// Default is the cap when Env is unset or unreadable.
	Default = 1
)

func init() {
	if n := Cap(os.Getenv); n > 0 {
		runtime.GOMAXPROCS(n)
	}
}

// Cap is the processor count the environment asks for, 0 for the runtime's own choice.
func Cap(getenv func(string) string) int {
	if getenv("GOMAXPROCS") != "" {
		return 0
	}
	raw := getenv(Env)
	if raw == "" {
		return Default
	}
	n, err := strconv.Atoi(raw)
	if err != nil || n < 0 {
		return Default
	}
	return n
}
