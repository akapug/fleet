package fabclient

import (
	"os"
	"os/exec"
	"testing"
)

// The fab and shadow-hook programs build for macOS on both chips (12-16: one Linux-only field had stopped them). Nothing is
// run or linked against a Mac's libraries: they are pure Go.
func TestTheClientsBuildForMacOS(t *testing.T) {
	for _, arch := range []string{"arm64", "amd64"} {
		cmd := exec.Command("go", "build", "-o", t.TempDir(), "./cmd/...")
		cmd.Dir = ".."
		cmd.Env = append(os.Environ(), "CGO_ENABLED=0", "GOOS=darwin", "GOARCH="+arch)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Errorf("darwin/%s: %v\n%s", arch, err, out)
		}
	}
}
