package fabd

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestNoMuxNeverDiscoversOrDropsSharedControl(t *testing.T) {
	d := newFakeDoor(t, nil)
	d.binding.Gateway.NoMux = true
	oldBase, oldRoute := controlBase, routeSource
	controlBase = filepath.Join(t.TempDir(), "must-not-be-created")
	routeSource = func(host, port string) string {
		t.Error("a private call probed the shared master's route")
		return "forbidden"
	}
	t.Cleanup(func() { controlBase, routeSource = oldBase, oldRoute })
	if _, err := d.whoami(t, 3*time.Second); err != nil {
		t.Fatalf("private call: %v", err)
	}
	t.Setenv("FAKE_DROP", "1")
	_, err := d.whoami(t, 3*time.Second)
	var lost *Unreachable
	if !errors.As(err, &lost) || !strings.Contains(lost.Error(), "its own connection") {
		t.Fatalf("private cut=%v, want UNKNOWN on its own connection", err)
	}
	if _, err := os.Stat(controlBase); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("private calls touched shared-control storage: %v", err)
	}
	if exits := d.lines(t, "stop"); len(exits) != 0 {
		t.Fatalf("private call retired a shared master: %v", exits)
	}
	dials := d.lines(t, "dial")
	if len(dials) != 2 {
		t.Fatalf("dials=%v, want one clean and one cut", dials)
	}
	for _, dial := range dials {
		if option(dial, "ControlMaster") != "no" || option(dial, "ControlPath") != "none" {
			t.Fatalf("private dial shares control: %s", dial)
		}
	}
}
