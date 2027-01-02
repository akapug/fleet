package fabclient

import (
	"net"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestCmdInputDropCallsInputDropOp(t *testing.T) {
	sha := strings.Repeat("a", 64)
	var gotReq map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "input.drop" {
			gotReq = req
			return map[string]any{
				"ok":                 true,
				"project":            "demo",
				"sha256":             sha,
				"found":              true,
				"hub":                map[string]any{"manifest_removed": true, "blobs_removed": 2, "tar_removed": false, "shared_blobs_kept": 1},
				"nodes":              map[string]any{"node-a": map[string]any{"status": "ok", "blobs_removed": 2, "tars_removed": 0}},
				"node_blobs_removed": 2,
				"node_tars_removed":  0,
			}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fabd.Str(req["op"])}, true
	})

	rc := run([]string{"input", "drop", sha, "--client-root", rootDir})
	if rc != 0 {
		t.Fatalf("fab input drop exited %d, want 0", rc)
	}
	if gotReq == nil || gotReq["op"] != "input.drop" || gotReq["sha256"] != sha || gotReq["project"] != "demo" {
		t.Fatalf("unexpected input.drop request: %#v", gotReq)
	}
	gotReq = nil
	code, _, stderr := captureRun([]string{"input", "drop", sha, "--repo", "/home/op/demo", "--client-root", rootDir})
	if code != 1 || gotReq != nil || !strings.Contains(stderr, "--repo takes a repository's id, not the folder /home/op/demo") {
		t.Fatalf("a folder is no repository id: exit %d, sent %#v, said %q", code, gotReq, stderr)
	}
	if rc := run([]string{"input", "drop", "not-a-sha", "--client-root", rootDir}); rc == 0 {
		t.Fatalf("malformed sha must fail")
	}

	// Incomplete drop (e.g. asleep node, hub kept for retry) must exit non-zero so caller knows retry is owed.
	incDir := filepath.Join(t.TempDir(), "client-root-inc")
	startFakeServer(t, incDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		return map[string]any{
			"ok":                 true,
			"complete":           false,
			"hub_kept_for_retry": true,
			"project":            "demo",
			"sha256":             sha,
			"found":              true,
			"hub":                map[string]any{"manifest_removed": false, "blobs_removed": 0, "tar_removed": false, "shared_blobs_kept": 0, "kept_for_retry": true},
			"nodes":              map[string]any{"node-a": map[string]any{"status": "asleep", "blobs_removed": 0, "tars_removed": 0}},
			"node_blobs_removed": 0,
			"node_tars_removed":  0,
		}, true
	})
	if rc := run([]string{"input", "drop", sha, "--client-root", incDir}); rc == 0 {
		t.Fatalf("incomplete input drop with hub_kept_for_retry must exit non-zero")
	}

	// Host-scoped drop that succeeds on the requested host keeps the hub copy and exits 0.
	hostDir := filepath.Join(t.TempDir(), "client-root-host")
	startFakeServer(t, hostDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		return map[string]any{
			"ok":                   true,
			"complete":             true,
			"hub_kept_for_retry":   false,
			"hub_kept_host_scoped": true,
			"project":              "demo",
			"sha256":               sha,
			"found":                true,
			"hub":                  map[string]any{"manifest_removed": false, "blobs_removed": 0, "tar_removed": false, "shared_blobs_kept": 0, "kept_for_retry": false, "kept_host_scoped": true},
			"nodes":                map[string]any{"node-a": map[string]any{"status": "ok", "blobs_removed": 1, "tars_removed": 0}},
			"node_blobs_removed":   1,
			"node_tars_removed":    0,
		}, true
	})
	if rc := run([]string{"input", "drop", sha, "--host", "node-a", "--client-root", hostDir}); rc != 0 {
		t.Fatalf("successful host-scoped input drop must exit 0, got %d", rc)
	}
}
