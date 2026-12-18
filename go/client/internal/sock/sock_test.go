package sock

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func dataObject(t *testing.T, resp proto.Response) map[string]any {
	t.Helper()
	if !resp.OK {
		t.Fatalf("op refused: %s", resp.Error)
	}
	var m map[string]any
	if err := json.Unmarshal(resp.Data, &m); err != nil {
		t.Fatalf("data not an object: %v (%s)", err, resp.Data)
	}
	return m
}

func TestResolveFailsClosed(t *testing.T) {
	home := t.TempDir()
	cases := []struct {
		name string
		env  map[string]string
		want string
	}{
		{"socket override wins", map[string]string{"FLEETD_SOCK": "/x/s.sock", "FLEET_HOME": "/y"}, "/x/s.sock"},
		{"fleet home is the only root", map[string]string{"FLEET_HOME": "/y"}, "/y/_global/run/fleetd.sock"},
		{"legacy rung", map[string]string{"MELD_HOME": "/old"}, "/old/_global/run/fleetd.sock"},
		{"new name over legacy", map[string]string{"FLEET_HOME": "/new", "MELD_HOME": "/old"}, "/new/_global/run/fleetd.sock"},
		{"the tilde expands as fleet_home does", map[string]string{"FLEET_HOME": "~/state"}, filepath.Join(home, "state/_global/run/fleetd.sock")},
		{"no selection is the install root", map[string]string{}, filepath.Join(home, ".fleet/_global/run/fleetd.sock")},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			for _, name := range []string{"FLEETD_SOCK", "FLEET_HOME", "MELD_HOME"} {
				t.Setenv(name, "") // restores it after the case
				os.Unsetenv(name)
			}
			t.Setenv("HOME", home)
			for name, value := range c.env {
				t.Setenv(name, value)
			}
			if got := Resolve(); got != c.want {
				t.Fatalf("Resolve() = %q, want %q", got, c.want)
			}
		})
	}
}
