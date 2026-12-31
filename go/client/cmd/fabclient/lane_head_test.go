package fabclient

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

// A submit says where its lane and main stood, so fabd can tell that a waiting job's commit was moved past; an older
// server that refuses the word gets the submit without it, and --no-supersede says nothing.
func TestSubmitSaysWhereItsLaneAndMainStand(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "lane/x")
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=test", "-c", "user.email=test@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	first := git("rev-parse", "HEAD")
	git("update-ref", "refs/heads/main", first)
	git("commit", "-q", "--allow-empty", "-m", "second")
	head := git("rev-parse", "HEAD")

	var mu sync.Mutex
	var submits []map[string]any
	older := false
	root := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			defer mu.Unlock()
			submits = append(submits, req)
			if older && req["lane_head"] != nil {
				return map[string]any{"ok": false, "error": "UNKNOWN_FIELD", "detail": "lane_head"}, true
			}
			return map[string]any{"ok": true, "job": "job_x", "project_id": "demo", "state": "ACCEPTED"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})
	submit := func(more ...string) any {
		t.Helper()
		args := append([]string{"test", "--client-root", root, "--repo", repo, "--no-snapshot", "--detach", "--quiet"}, more...)
		if code, _, stderr := captureRun(append(args, "--", "true")); code != 0 {
			t.Fatalf("submit %v: exit %d %q", more, code, stderr)
		}
		mu.Lock()
		defer mu.Unlock()
		return submits[len(submits)-1]["lane_head"]
	}

	want := map[string]any{"lane": "lane/x", "head": head, "trunk": first}
	if got := submit(); !reflect.DeepEqual(got, want) {
		t.Fatalf("lane_head = %v, want %v", got, want)
	}
	// --ref names the lane, whatever branch the room has checked out.
	git("update-ref", "refs/heads/lane/y", first)
	git("update-ref", "refs/remotes/origin/lane/z", first)
	// A bare commit is the one branch's whose head it is, never the room's: none where none or several stand.
	only := git("commit-tree", "-p", head, "-m", "only", head+"^{tree}")
	both := git("commit-tree", "-p", head, "-m", "both", head+"^{tree}")
	none := git("commit-tree", "-p", head, "-m", "none", head+"^{tree}")
	for ref, sha := range map[string]string{"heads/lane/w": only, "remotes/origin/lane/w": only, "remotes/origin/lane/r": both, "heads/lane/s": both} {
		git("update-ref", "refs/"+ref, sha)
	}
	for ref, at := range map[string][2]string{"lane/x": {"lane/x", head}, head: {"lane/x", head}, "lane/y": {"lane/y", first},
		"origin/lane/z": {"lane/z", first}, first: {}, "main": {}, only: {"lane/w", only}, both: {}, none: {}} {
		var wantAt, wantLane any
		if at[0] != "" {
			wantAt, wantLane = map[string]any{"lane": at[0], "head": at[1], "trunk": first}, at[0]
		}
		got := submit("--ref", ref)
		serves, _ := submits[len(submits)-1]["serves"].(map[string]any)
		if !reflect.DeepEqual(got, wantAt) || serves["lane"] != wantLane {
			t.Errorf("--ref %s: lane_head %v and serves.lane %v, want %v and %v", ref, got, serves["lane"], wantAt, wantLane)
		}
	}
	git("update-ref", "refs/heads/lane/also", head)
	if got := submit("--ref", head); got != nil {
		t.Fatalf("two branches at the room's own commit: %v", got)
	}
	git("update-ref", "-d", "refs/heads/lane/also")
	git("update-ref", "refs/remotes/origin/main", head)
	// A clone of a lane's checkout: origin/HEAD is that lane, never main.
	git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/lane/z")
	want["trunk"] = head
	if got := submit(); !reflect.DeepEqual(got, want) {
		t.Fatalf("the remote's main: lane_head = %v, want %v", got, want)
	}
	if got := submit("--no-supersede"); got != nil {
		t.Fatalf("--no-supersede said %v", got)
	}
	older = true
	before := len(submits)
	if got := submit(); got != nil || len(submits) != before+2 {
		t.Fatalf("an older server: last lane_head %v after %d submits, want none after 2", got, len(submits)-before)
	}
	git("checkout", "-q", "--detach")
	older = false
	fabd.ResetBranchCache()
	if got := submit(); got != nil {
		t.Fatalf("a detached checkout said %v", got)
	}
}
