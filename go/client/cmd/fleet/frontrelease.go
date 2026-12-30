package main


import (
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/ownkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// refusalRetriedEnv names the release a refused call was handed to: a client of that release refuses for itself. It names
// the release rather than a mere yes, so a process the handed-on call starts on another release is not held by it.
const refusalRetriedEnv = "FLEET_CLIENT_RETRIED_ON"

// runFrontsClient replaces this process with the front release's client, and returns when the caller's refusal stands: this
// client runs from no estate's releases/, it was itself handed the call, its seat is pinned to a release, no front says
// its release, the front is of this release, or that release has no client that can be run.
func runFrontsClient() {
	release, err := ownRelease()
	if err != nil || filepath.Base(filepath.Dir(release)) != "releases" || os.Getenv(refusalRetriedEnv) == filepath.Base(release) {
		return
	}
	root := filepath.Dir(filepath.Dir(release))
	// A pinned seat's client is its pin (followPin): handing it on would only be handed back.
	if seat := ownkey.CurrentSeatEnv(); seat != "" && !strings.ContainsRune(seat, '/') {
		if _, pinned := pinTarget(filepath.Join(root, "front-seats", seat), root); pinned {
			return
		}
	}
	// Not through the route table: its load leads back to the handlers that refuse.
	socket, err := resolveFrontSocketPath(filepath.Join("fleetd-front", "run", "fleetd.sock"))
	if err != nil {
		return
	}
	client, err := sock.Dial(socket, 2*time.Second)
	if err != nil {
		return
	}
	front := client.FrontGeneration()
	client.Close()
	if front == nil || front.Release == filepath.Base(release) || front.Release != filepath.Base(front.Release) || strings.HasPrefix(front.Release, ".") {
		return
	}
	binary := filepath.Join(root, "releases", front.Release, "bin", "fleetc")
	if info, err := os.Stat(binary); err != nil || !info.Mode().IsRegular() || info.Mode()&0o111 == 0 {
		return
	}
	// The words as they were typed, under the name they were typed by: `fleet` and `fab` stay themselves.
	_ = os.Setenv(refusalRetriedEnv, front.Release)
	if syscall.Exec(binary, os.Args, os.Environ()) != nil {
		_ = os.Unsetenv(refusalRetriedEnv)
	}
}
