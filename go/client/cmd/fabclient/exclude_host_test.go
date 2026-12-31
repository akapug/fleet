package fabclient

import (
	"fmt"
	"net"
	"path/filepath"
	"reflect"
	"sync"
	"testing"
)

// --exclude-host joins FAB_EXCLUDE_HOSTS as placement.exclude_hosts, FAB_AVOID_HOSTS is placement.avoid_hosts, and a flag
// that names no node is refused.
// danger: release: the flag is dropped on its way and the job runs on the node it excludes
func TestExcludeHostFlagAndEnvReachTheSubmit(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FAB_EXCLUDE_HOSTS", "node-c")
	t.Setenv("FAB_AVOID_HOSTS", "node-d")
	repoDir, tree := initGitBranchRepo(t, "feat/exclude-host")
	var mu sync.Mutex
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			defer mu.Unlock()
			submits = append(submits, req)
			return map[string]any{"ok": true, "job": fmt.Sprintf("job_excl_%d", len(submits)), "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})
	base := []string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet"}
	code, _, stderr := captureRun(append(base, "--exclude-host", "node-b,node-a", "--exclude-host", "node-c", "--", "true"))
	mu.Lock()
	defer mu.Unlock()
	if code != 0 || len(submits) != 1 {
		t.Fatalf("exit=%d submits=%d stderr=%q", code, len(submits), stderr)
	}
	placement, _ := submits[0]["placement"].(map[string]any)
	if !reflect.DeepEqual(placement["exclude_hosts"], []any{"node-a", "node-b", "node-c"}) || !reflect.DeepEqual(placement["avoid_hosts"], []any{"node-d"}) {
		t.Fatalf("placement = %v", placement)
	}
}

// danger: refusal: a mistyped exclusion is taken for none
func TestExcludeHostThatNamesNoNodeIsRefused(t *testing.T) {
	repoDir, _ := initGitBranchRepo(t, "feat/exclude-host-empty")
	if code, _, _ := captureRun([]string{"test", "--repo", repoDir, "--no-snapshot", "--exclude-host", ",", "--", "true"}); code == 0 {
		t.Fatal("an --exclude-host that names no node was accepted")
	}
}
