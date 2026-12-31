package fabclient

import (
	"fmt"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestNativeSubmitCushionAtFlagEntry(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FAB_HOME", home)
	t.Setenv("FLEET_HOME", home)
	for _, key := range []string{"FABD_CLIENT_ROOT", "FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO", "FAB_DISK_CUSHION"} {
		t.Setenv(key, "")
	}
	repo, tree := initGitBranchRepo(t, "cushion")
	box := filepath.Join(home, "_global", "fabd-client")
	ops := make(chan string, 32)
	srv := startFakeServer(t, box, "box", "box", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		op := fmt.Sprint(req["op"])
		ops <- op
		switch op {
		case "project.onboard":
			return map[string]any{"ok": true, "onboarded": true}, true
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			return map[string]any{"ok": true, "job": "job_cushion", "project_id": "scratch", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "INVALID", "detail": op}, true
		}
	})
	settings := filepath.Join(home, "_global", "settings.json")
	writeStubFile(t, settings, `{"disk.cushion.refuse_pct":0,"disk.cushion.refuse_min_free_gb":9223372036854775807}`)
	args := []string{"test", "--repo", repo, "--min-core-speed=0.5", "--no-snapshot", "--detach", "--quiet", "--json"}
	with := func(extra ...string) []string {
		out := append(append([]string(nil), args...), extra...)
		return append(out, "--", "true")
	}
	for _, tc := range []struct {
		name string
		argv []string
		code int
		want string
	}{
		{"bound gate flags", with("--client-root", box), fabd.ExitRefused, "REFUSED this new job"},
		{"unbound before onboarding", with(), fabd.ExitRefused, "REFUSED this new job"},
		{"before patch read", with("--patch", filepath.Join(repo, "absent.diff")), fabd.ExitRefused, "REFUSED this new job"},
		{"plan", with("--plan"), 1, "no-write preview"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			code, _, stderr := captureRouted(tc.argv)
			if code != tc.code || !strings.Contains(stderr, tc.want) || srv.calls.Load() != 0 {
				t.Fatalf("exit=%d ops=%d stderr=%q; want exit=%d, no ops, %q", code, srv.calls.Load(), stderr, tc.code, tc.want)
			}
			if tc.name == "plan" && strings.Contains(stderr, "disk cushion") {
				t.Fatalf("a read-only plan was judged: %s", stderr)
			}
		})
	}
	if _, err := os.Stat(filepath.Join(home, "scratch", "fabd-onboarded.json")); !os.IsNotExist(err) {
		t.Fatalf("refused call left an onboarding mark: %v", err)
	}
	t.Cleanup(fabd.SetCushionVolumeForTest(func(string) (string, int64, int64, uint64, error) {
		const gib = int64(1) << 30
		return "/disk", 600 * gib, 50 * gib, 1, nil
	}))
	writeStubFile(t, settings, `{"disk.cushion.refuse_pct":100}`)
	code, stdout, stderr := captureRouted(with())
	var got []string
	for len(ops) > 0 {
		got = append(got, <-ops)
	}
	if code != 0 || !strings.Contains(stdout, "job_cushion") || strings.Count(stderr, "disk cushion:") != 1 ||
		!reflect.DeepEqual(got, []string{"project.onboard", "source.check", "job.submit"}) {
		t.Fatalf("warn-only call: exit=%d out=%q stderr=%q ops=%v", code, stdout, stderr, got)
	}
}
