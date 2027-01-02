package fabclient

import (
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestRow1FabTestHubPortAndRequireParity(t *testing.T) {
	hubPortEnv(t)
	repoDir, tree := initGitBranchRepo(t, "main")
	// Each --hub-port needs a listener on the caller's loopback and a carrier to the previewed node (hubport_carrier_test.go).
	rig := newHubPortRig(t, 2)
	low, high := strconv.Itoa(rig.ports[0]), strconv.Itoa(rig.ports[1])

	var mu sync.Mutex
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	rcptBytes, _ := json.Marshal(map[string]any{
		"outcome":    "ACCEPTED",
		"receipt_id": "rcpt_hubport_1",
		"commit_seq": 1,
	})
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.preview":
			return map[string]any{"ok": true, "host": "node-a", "transport_host": "node-a"}, true
		case "job.submit":
			mu.Lock()
			submits = append(submits, req)
			mu.Unlock()
			return map[string]any{
				"ok":         true,
				"job":        "job_hubport_1",
				"project_id": "demo",
				"state":      "ACCEPTED",
				"receipt":    string(rcptBytes),
				"replayed":   false,
			}, true
		case "job.wait":
			return map[string]any{
				"ok": true,
				"job": map[string]any{
					"job_id":    "job_hubport_1",
					"state":     "SUCCEEDED",
					"node":      "n001",
					"terminal":  true,
					"exit_code": 0,
					"revision":  2,
				},
			}, true
		case "job.log":
			return map[string]any{
				"ok":     true,
				"text":   "",
				"next":   0,
				"eof":    true,
				"total":  0,
				"stored": 0,
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// Exact console_follow.rs:420-425 attached shape with repeatable --hub-port and --require in both space and = forms.
	code, _, stderr := captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--hub-port", high, "--hub-port=" + low, "--hub-port", high,
		"--require", "browser=chromium_headless_shell-1234", "--require=gpu=nvidia",
		"--isolated-home", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("fab test --hub-port --require exit = %d, want 0; stderr=%q", code, stderr)
	}
	if len(submits) != 1 {
		t.Fatalf("submits = %d, want 1", len(submits))
	}
	gotPorts, ok := submits[0]["hub_ports"].([]any)
	if !ok || len(gotPorts) != 2 || int(fabd.NumInt(gotPorts[0])) != rig.ports[0] || int(fabd.NumInt(gotPorts[1])) != rig.ports[1] {
		t.Fatalf("hub_ports = %#v, want %v", submits[0]["hub_ports"], rig.ports)
	}
	placement, _ := submits[0]["placement"].(map[string]any)
	gotReqs, ok := placement["requires"].([]any)
	if !ok || len(gotReqs) != 2 || gotReqs[0] != "browser=chromium_headless_shell-1234" || gotReqs[1] != "gpu=nvidia" {
		t.Fatalf("placement.requires = %#v, want [browser=chromium_headless_shell-1234 gpu=nvidia]", placement["requires"])
	}
	if placement["host"] != "node-a" {
		t.Fatalf("placement.host = %#v, want node-a: the carrier forwards to the previewed node only", placement["host"])
	}

	// Bad --hub-port values, --hub-port with --detach, and missing --require value must refuse with exit 1 and ZERO submits.
	before := len(submits)
	badCases := [][]string{
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--hub-port", "0", "--", "true"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--hub-port", "65536", "--", "true"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--hub-port", "abc", "--", "true"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--hub-port=", "--", "true"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--hub-port", low, "--detach", "--", "true"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--hub-port", strconv.Itoa(closedPort(t)), "--", "true"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--require"},
		{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--require=", "--", "true"},
	}
	for _, args := range badCases {
		c, _, errOut := captureRun(args)
		if c != 1 || errOut == "" {
			t.Fatalf("args %v: exit=%d err=%q, want exit 1 with error", args, c, errOut)
		}
	}
	if len(submits) != before {
		t.Fatalf("invalid --hub-port/--require cases submitted %d jobs, want 0", len(submits)-before)
	}
}

func TestRow1FabTestCoresMaxParity(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	repoDir, tree := initGitBranchRepo(t, "main")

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
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_cmax_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// 1. Exact pushtests/job.rs:209 shape: --cores 2:8 --cores-max 8.
	code, _, stderr := captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--cores", "2:8", "--cores-max", "8", "--isolated-home", "--cancel-on-exit",
		"--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("cores 2:8 + cores-max 8 exit=%d stderr=%q", code, stderr)
	}
	if _, attached := submits[0]["attached"]; attached {
		t.Fatal("a --detach submit says attached: fabd would end a job nobody meant to follow")
	}
	res0, _ := submits[0]["resources"].(map[string]any)
	if fabd.NumInt(res0["cpu_min_millicores"]) != 2000 || fabd.NumInt(res0["cpu_millicores"]) != 8000 || fabd.NumInt(submits[0]["threads_max"]) != 8 {
		t.Fatalf("case 1 got resources=%v threads_max=%v", res0, submits[0]["threads_max"])
	}

	// 2. --cores-max=4 alone sets both cpu_millicores and threads_max.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--cores-max=4", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("cores-max=4 exit=%d stderr=%q", code, stderr)
	}
	res1, _ := submits[1]["resources"].(map[string]any)
	if fabd.NumInt(res1["cpu_millicores"]) != 4000 || fabd.NumInt(submits[1]["threads_max"]) != 4 {
		t.Fatalf("case 2 got resources=%v threads_max=%v", res1, submits[1]["threads_max"])
	}

	// 3. --cores-max 2:6 range alone sets min, max, and threads_max.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--cores-max", "2:6", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("cores-max 2:6 exit=%d stderr=%q", code, stderr)
	}
	res2, _ := submits[2]["resources"].(map[string]any)
	if fabd.NumInt(res2["cpu_min_millicores"]) != 2000 || fabd.NumInt(res2["cpu_millicores"]) != 6000 || fabd.NumInt(submits[2]["threads_max"]) != 6 {
		t.Fatalf("case 3 got resources=%v threads_max=%v", res2, submits[2]["threads_max"])
	}

	// 4. --cores-exact 6 alias.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--cores-exact", "6", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("cores-exact 6 exit=%d stderr=%q", code, stderr)
	}
	res3, _ := submits[3]["resources"].(map[string]any)
	if fabd.NumInt(res3["cpu_millicores"]) != 6000 || fabd.NumInt(submits[3]["threads_max"]) != 6 {
		t.Fatalf("case 4 got resources=%v threads_max=%v", res3, submits[3]["threads_max"])
	}

	// 5. Invalid --cores-max values fail with exit 1 and send ZERO submits.
	before := len(submits)
	for _, bad := range []string{"0", "-2", "abc"} {
		c, _, errOut := captureRun([]string{
			"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
			"--cores-max", bad, "--detach", "--quiet", "--", "true",
		})
		if c != 1 || errOut == "" {
			t.Fatalf("--cores-max %q: exit=%d err=%q, want exit 1", bad, c, errOut)
		}
	}
	if len(submits) != before {
		t.Fatalf("invalid --cores-max submitted %d jobs, want 0", len(submits)-before)
	}
}

func TestRow1FabTestServesParity(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/row1-serves")

	var mu sync.Mutex
	var submits []map[string]any
	refuseServes := false
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			submits = append(submits, req)
			idx := len(submits)
			shouldRefuse := refuseServes && req["serves"] != nil
			mu.Unlock()
			if shouldRefuse {
				return map[string]any{"ok": false, "error": "UNKNOWN_FIELD", "detail": "serves"}, true
			}
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_serves_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// 1. Repeatable --serves with land_base/land_head folding + env & branch defaults.
	t.Setenv("FLEET_CHAT_NAME", "seat-env")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "sess-env")
	base := strings.Repeat("a", 40)
	head := strings.Repeat("b", 40)
	code, _, stderr := captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--serves", "seat=keeper", "--serves", "pass=keeper-p1", "--serves=sha=" + head,
		"--serves", "land_base=" + base, "--serves", "land_head=" + head,
		"--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("fab test --serves exit=%d stderr=%q", code, stderr)
	}
	gotServes, ok := submits[0]["serves"].(map[string]any)
	wantServes := map[string]any{
		"seat":    "keeper",
		"session": "sess-env",
		"lane":    "feat/row1-serves",
		"pass":    "keeper-p1",
		"sha":     head,
		"land":    map[string]any{"base": base, "head": head},
	}
	if !ok || !reflect.DeepEqual(gotServes, wantServes) {
		t.Fatalf("serves = %#v, want %#v", gotServes, wantServes)
	}

	// 2. Explicit --serves lane=other changes supersede_key from default branch lane.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--serves", "lane=other-lane", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("fab test --serves lane=other-lane exit=%d stderr=%q", code, stderr)
	}
	if fabd.Str(submits[0]["supersede_key"]) == fabd.Str(submits[1]["supersede_key"]) {
		t.Fatalf("expected --serves lane=other-lane to change supersede_key, both got %q", submits[0]["supersede_key"])
	}

	// 3. Malformed --serves words refuse with exit 1 and ZERO submits.
	before := len(submits)
	for _, bad := range []string{"seat", "=x", "seat=", "land_base=" + base, "land_head=" + head} {
		c, _, errOut := captureRun([]string{
			"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
			"--serves", bad, "--detach", "--quiet", "--", "true",
		})
		if c != 1 || errOut == "" {
			t.Fatalf("--serves %q: exit=%d err=%q, want exit 1", bad, c, errOut)
		}
	}
	if len(submits) != before {
		t.Fatalf("malformed --serves submitted %d jobs, want 0", len(submits)-before)
	}

	// 4. Older server refusing UNKNOWN_FIELD "serves" retries once without serves.
	mu.Lock()
	refuseServes = true
	before = len(submits)
	mu.Unlock()
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--serves", "seat=keeper", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("UNKNOWN_FIELD serves fallback exit=%d stderr=%q", code, stderr)
	}
	if len(submits)-before != 2 || submits[before]["serves"] == nil || submits[before+1]["serves"] != nil {
		t.Fatalf("expected 2 submits (first with serves, retry without), got %#v", submits[before:])
	}

	// 5. Detached HEAD with empty env omits serves completely.
	mu.Lock()
	refuseServes = false
	before = len(submits)
	mu.Unlock()
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	cmd := exec.Command("git", "-C", repoDir, "checkout", "-q", "--detach")
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git checkout --detach: %v %s", err, out)
	}
	fabd.ResetBranchCache()
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("detached HEAD submit exit=%d stderr=%q", code, stderr)
	}
	if _, present := submits[before]["serves"]; present {
		t.Fatalf("detached HEAD with empty env should omit serves, got %#v", submits[before]["serves"])
	}
}

func TestRow1FabTestQuietNodeParity(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	repoDir, tree := initGitBranchRepo(t, "main")

	// 1. Server advertising placement-quiet/1 receives placement.quiet=true.
	var withQuietSubmit map[string]any
	rootWith := filepath.Join(t.TempDir(), "root-with-quiet")
	startFakeServerFeatures(t, rootWith, "demo", "repo", []string{fabd.PlacementQuiet}, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			withQuietSubmit = req
			return map[string]any{"ok": true, "job": "job_quiet_1", "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
	})
	code, _, stderr := captureRun([]string{
		"test", "--client-root", rootWith, "--repo", repoDir, "--no-snapshot",
		"--quiet-node", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("--quiet-node with feature exit=%d stderr=%q", code, stderr)
	}
	placement, _ := withQuietSubmit["placement"].(map[string]any)
	if placement["quiet"] != true {
		t.Fatalf("placement.quiet = %#v, want true (placement=%#v)", placement["quiet"], placement)
	}

	// 2. Older server without placement-quiet/1 still succeeds and fitted() strips placement.quiet.
	var withoutQuietSubmit map[string]any
	rootWithout := filepath.Join(t.TempDir(), "root-without-quiet")
	startFakeServerFeatures(t, rootWithout, "demo", "repo", []string{}, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			withoutQuietSubmit = req
			return map[string]any{"ok": true, "job": "job_quiet_2", "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
	})
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootWithout, "--repo", repoDir, "--no-snapshot",
		"--quiet-node", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("--quiet-node without feature exit=%d stderr=%q", code, stderr)
	}
	placement2, _ := withoutQuietSubmit["placement"].(map[string]any)
	if _, present := placement2["quiet"]; present {
		t.Fatalf("expected fitted() to drop placement.quiet when feature absent, got %#v", placement2)
	}

	// 3. --quiet-node=true rejected as invalid boolean flag form.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootWith, "--repo", repoDir, "--no-snapshot",
		"--quiet-node=true", "--detach", "--quiet", "--", "true",
	})
	if code != 1 || stderr == "" {
		t.Fatalf("--quiet-node=true exit=%d stderr=%q, want exit 1", code, stderr)
	}
}

func TestRow1FabHelpParity(t *testing.T) {
	emptyHome := t.TempDir()
	t.Setenv("HOME", emptyHome)
	t.Setenv("FLEET_HOME", emptyHome)
	t.Setenv("FAB_HOME", "")
	t.Setenv("MELD_HOME", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	t.Setenv("FABD_REPO", "")
	// Partial env must never block -h / --help.
	t.Setenv("FABD_PROJECT", "partial-env")

	helpCases := [][]string{
		{"--help"},
		{"-h"},
		{"help"},
		{"help", "test"},
		{"help", "run"},
		{"test", "--help"},
		{"test", "-h"},
		{"test", "--cores", "4", "--help"},
		{"run", "--help"},
		{"run", "-h"},
		{"build", "--help"},
		{"job", "--help"},
		{"job", "-h"},
		{"job", "get", "--help"},
		{"job", "list", "-h"},
		{"job", "tail", "--help"},
		{"job", "resize", "--help"},
		{"job", "reconcile", "-h"},
	}
	for _, args := range helpCases {
		code, stdout, stderr := captureRouted(args)
		if code != 0 || !strings.Contains(stdout, "usage:") || stderr != "" {
			t.Fatalf("help %v: exit=%d stdout=%q stderr=%q, want exit 0 with usage on stdout", args, code, stdout, stderr)
		}
	}

	// Confirm `fab test -- cmd --help` and `fab run -- cmd -h` forward --help/-h to the
	// user's command rather than triggering fabclient's own help output.
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	repoDir, tree := initGitBranchRepo(t, "main")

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
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_help_pass_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	for idx, tc := range []struct {
		verb string
		flag string
	}{
		{"test", "--help"},
		{"run", "-h"},
	} {
		code, stdout, stderr := captureRouted([]string{
			tc.verb, "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
			"--detach", "--quiet", "--", "cmd", tc.flag,
		})
		if code != 0 || stdout != "" || stderr != "" {
			t.Fatalf("%s -- cmd %s: exit=%d stdout=%q stderr=%q, want submit without help output", tc.verb, tc.flag, code, stdout, stderr)
		}
		if len(submits) != idx+1 {
			t.Fatalf("%s -- cmd %s: submits=%d, want %d", tc.verb, tc.flag, len(submits), idx+1)
		}
		argv, _ := submits[idx]["argv"].([]any)
		if len(argv) != 2 || argv[0] != "cmd" || argv[1] != tc.flag {
			t.Fatalf("%s -- cmd %s: submitted argv=%#v, want [cmd %s]", tc.verb, tc.flag, submits[idx]["argv"], tc.flag)
		}
	}
}

// `fab test --work-kind KIND` names the job's row of job.kinds, and a fabd without the table gets the job without the word.
func TestWorkKindReachesOnlyAFabdWithTheTable(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	repoDir, tree := initGitBranchRepo(t, "main")
	for _, tc := range []struct {
		name     string
		features []string
		want     any
	}{{"with", []string{fabd.WorkKinds}, "browser"}, {"without", []string{}, nil}} {
		var submit map[string]any
		root := filepath.Join(t.TempDir(), "root-"+tc.name)
		startFakeServerFeatures(t, root, "demo", "repo", tc.features, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
			switch req["op"] {
			case "source.check":
				return map[string]any{"ok": true, "held": true, "tree": tree}, true
			case "job.submit":
				submit = req
				return map[string]any{"ok": true, "job": "job_kind_1", "project_id": "demo", "state": "ACCEPTED"}, true
			default:
				return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
			}
		})
		code, _, stderr := captureRun([]string{
			"test", "--client-root", root, "--repo", repoDir, "--no-snapshot",
			"--work-kind", "browser", "--detach", "--quiet", "--", "true",
		})
		if code != 0 {
			t.Fatalf("%s: exit=%d stderr=%q", tc.name, code, stderr)
		}
		placement, _ := submit["placement"].(map[string]any)
		if placement["work_kind"] != tc.want {
			t.Fatalf("%s: placement.work_kind = %#v, want %#v", tc.name, placement["work_kind"], tc.want)
		}
	}
}
