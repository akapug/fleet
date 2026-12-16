package main

import (
	"fmt"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
)

// Lane B of the gen3 fab submit parity (journal 2026-12-10 18:53 UTC): --exact, --focus, --independent-of-key, --p0,
// --research, --slots and --suite, each against gen3 release d343085b0f08 client/cmd/fabc/main.go and fabd/client.py.
func TestSelectorResourcePreviewFlagsMatchGen3(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	for _, name := range []string{"FAB_MIN_CORE_SPEED", "FAB_EXCLUDE_HOSTS"} {
		t.Setenv(name, "") // restored after the test
		_ = os.Unsetenv(name)
	}
	repoDir, tree := initGitBranchRepo(t, "feat/selector-parity")
	var mu sync.Mutex
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			idx := len(submits) + 1
			submits = append(submits, req)
			mu.Unlock()
			return map[string]any{"ok": true, "job": fmt.Sprintf("job_sel_%d", idx), "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})
	submit := func(words ...string) (int, string, map[string]any) {
		t.Helper()
		mu.Lock()
		before := len(submits)
		mu.Unlock()
		args := []string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet", "--no-supersede", "--key", "k1"}
		code, _, stderr := captureRun(append(args, words...))
		mu.Lock()
		defer mu.Unlock()
		if len(submits) == before {
			return code, stderr, nil
		}
		return code, stderr, submits[len(submits)-1]
	}
	strip := func(req map[string]any) map[string]any {
		out := map[string]any{}
		for k, v := range req {
			if k != "id" && k != "request_id" && k != "nonce" && k != "ts" {
				out[k] = v
			}
		}
		return out
	}

	t.Run("exact", func(t *testing.T) {
		code, stderr, req := submit("--cores", "8", "--exact", "the bench measures 8 threads", "--", "true")
		if code != 0 || req == nil || req["cores_exact"] != "the bench measures 8 threads" {
			t.Fatalf("--exact: exit=%d req=%v stderr=%q, want cores_exact carried", code, req, stderr)
		}
		res, _ := req["resources"].(map[string]any)
		if _, has := res["cpu_min_millicores"]; has {
			t.Fatalf("--exact sent a least: %v", res)
		}
		for _, bad := range [][]string{{"--exact", "why"}, {"--cores", "2:8", "--exact", "why"}, {"--cores", "all", "--exact", "why"}} {
			code, stderr, req = submit(append(bad, "--", "true")...)
			if code == 0 || req != nil || !strings.Contains(stderr, "fab: --exact WHY needs --cores N (one number, no MIN:MAX)") {
				t.Fatalf("%v: exit=%d req=%v stderr=%q, want gen3's --exact refusal", bad, code, req, stderr)
			}
		}
	})

	t.Run("p0 research priority", func(t *testing.T) {
		for flag, want := range map[string]string{"--p0": "p0", "--research": "research"} {
			code, stderr, req := submit(flag, "--", "true")
			if code != 0 || req == nil || req["priority"] != want {
				t.Fatalf("%s: exit=%d req=%v stderr=%q, want priority %q", flag, code, req, stderr, want)
			}
		}
		for _, pair := range [][]string{{"--p0", "--research"}, {"--p0", "--priority", "normal"}, {"--research", "--priority=p0"}} {
			code, stderr, req := submit(append(pair, "--", "true")...)
			if code == 0 || req != nil || !strings.Contains(stderr, "fab: --p0, --research and --priority are one option; name only one") {
				t.Fatalf("%v: exit=%d req=%v stderr=%q, want gen3's one-option refusal", pair, code, req, stderr)
			}
		}
	})

	t.Run("slots and independent-of-key are accepted no-ops", func(t *testing.T) {
		_, _, plain := submit("--", "true")
		code, stderr, req := submit("--slots", "4", "--independent-of-key", "--", "true")
		if code != 0 || req == nil || !reflect.DeepEqual(strip(req), strip(plain)) {
			t.Fatalf("--slots/--independent-of-key: exit=%d stderr=%q\n got %v\nwant %v", code, stderr, req, plain)
		}
		if code, stderr, _ := submit("--independent-of-key=yes", "--", "true"); code == 0 || !strings.Contains(stderr, "unknown flag") {
			t.Fatalf("--independent-of-key=yes: exit=%d stderr=%q, want refusal of a value on a bare flag", code, stderr)
		}
	})

	t.Run("suite", func(t *testing.T) {
		code, stderr, req := submit("--suite", "smoke", "--", "true")
		if code != 0 || req == nil || req["suite"] != "smoke" || req["kind"] != "TEST" {
			t.Fatalf("--suite with a command: exit=%d req=%v stderr=%q", code, req, stderr)
		}
		code, stderr, req = submit("--suite", "smoke")
		if code != 0 || req == nil || req["suite"] != "smoke" {
			t.Fatalf("bare --suite: exit=%d req=%v stderr=%q, want a submit naming the suite", code, req, stderr)
		}
		if _, has := req["argv"]; has {
			t.Fatalf("bare --suite sent argv %v: fabd takes the suite's", req["argv"])
		}
		if _, has := req["kind"]; has {
			t.Fatalf("bare --suite sent kind %v: fabd takes the suite's", req["kind"])
		}
		if code, stderr, req = submit(); code == 0 || req != nil {
			t.Fatalf("no command and no suite: exit=%d req=%v stderr=%q, want a refusal", code, req, stderr)
		}
	})

	t.Run("focus refuses before any submit", func(t *testing.T) {
		code, stderr, req := submit("--focus", "--", "python3", "-m", "unittest", "tests.test_x")
		if code == 0 || req != nil || !strings.Contains(stderr, "--focus") || !strings.Contains(stderr, "Nothing was submitted") {
			t.Fatalf("--focus: exit=%d req=%v stderr=%q, want a refusal before submit", code, req, stderr)
		}
	})
}
