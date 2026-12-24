package main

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

	"github.com/akapug/fleet/go/fabclient"
)

func startFakeServerWithFeatures(
	t *testing.T,
	rootDir, project, repo string,
	features []string,
	handler func(conn net.Conn, req map[string]any) (map[string]any, bool),
) *fakeServer {
	t.Helper()
	sockDir, err := os.MkdirTemp("/tmp", "fab-r1-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(sockDir) })
	sock := filepath.Join(sockDir, "fabd.sock")
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ln.Close() })

	if err := os.MkdirAll(rootDir, 0o700); err != nil {
		t.Fatal(err)
	}
	tokPath := filepath.Join(rootDir, "token")
	if err := os.WriteFile(tokPath, []byte("test-token\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	conf, _ := json.Marshal(map[string]any{
		"socket":     sock,
		"token_file": tokPath,
		"project":    project,
		"repo":       repo,
	})
	if err := os.WriteFile(filepath.Join(rootDir, "fabd-client.json"), conf, 0o600); err != nil {
		t.Fatal(err)
	}
	featCopy := append([]string{}, features...)
	srv := &fakeServer{root: rootDir, sock: sock, ln: ln}
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if err := fabclient.ReadFrame(c, &hello); err != nil || hello["op"] != "hello" {
					return
				}
				if err := fabclient.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "features": featCopy}); err != nil {
					return
				}
				var req map[string]any
				if err := fabclient.ReadFrame(c, &req); err != nil {
					return
				}
				srv.calls.Add(1)
				reply, send := handler(c, req)
				if send && reply != nil {
					_ = fabclient.WriteFrame(c, reply)
				}
			}(conn)
		}
	}()
	return srv
}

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
	if !ok || len(gotPorts) != 2 || int(fabclient.NumInt(gotPorts[0])) != rig.ports[0] || int(fabclient.NumInt(gotPorts[1])) != rig.ports[1] {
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
	if fabclient.NumInt(res0["cpu_min_millicores"]) != 2000 || fabclient.NumInt(res0["cpu_millicores"]) != 8000 || fabclient.NumInt(submits[0]["threads_max"]) != 8 {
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
	if fabclient.NumInt(res1["cpu_millicores"]) != 4000 || fabclient.NumInt(submits[1]["threads_max"]) != 4 {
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
	if fabclient.NumInt(res2["cpu_min_millicores"]) != 2000 || fabclient.NumInt(res2["cpu_millicores"]) != 6000 || fabclient.NumInt(submits[2]["threads_max"]) != 6 {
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
	if fabclient.NumInt(res3["cpu_millicores"]) != 6000 || fabclient.NumInt(submits[3]["threads_max"]) != 6 {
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
	if fabclient.Str(submits[0]["supersede_key"]) == fabclient.Str(submits[1]["supersede_key"]) {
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
	startFakeServerWithFeatures(t, rootWith, "demo", "repo", []string{fabclient.PlacementQuiet}, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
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
	startFakeServerWithFeatures(t, rootWithout, "demo", "repo", []string{}, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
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

func TestRow1FabCapacityJSONObjectAndNodesArrayParity(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var ops []string
	var lastCapReq map[string]any
	meterState := "OK"

	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		op := fabclient.Str(req["op"])
		mu.Lock()
		ops = append(ops, op)
		ms := meterState
		if op == "capacity.read" {
			lastCapReq = req
		}
		mu.Unlock()
		switch op {
		case "capacity.read":
			reply := map[string]any{
				"ok":          true,
				"now":         1796800000,
				"scope":       "all",
				"total_cores": 32,
				"free_cores":  20,
				"nodes": []any{
					map[string]any{
						"host":        "n003",
						"state":       "UP",
						"executor":    "nodes",
						"online_cpus": 32,
						"free":        map[string]any{"cores": 20, "slots": 4},
						"running":     map[string]any{"jobs": 1, "cores": 12},
						"spare_cores": 20,
						"blocked":     nil,
					},
				},
				"queued": []any{
					map[string]any{
						"job_id":    "job_q1",
						"waited_s":  45,
						"cores":     4,
						"placement": map[string]any{"executor": "nodes"},
					},
				},
				"shares": map[string]any{"pool_cores": 32, "projects": []any{}},
			}
			if ms != "" {
				reply["meter"] = map[string]any{"state": ms, "lines": []any{"METER " + ms}}
			}
			return reply, true
		case "node.list":
			return map[string]any{
				"ok": true,
				"nodes": []any{
					map[string]any{"name": "n003", "browsers": []any{"chromium_headless_shell-1234"}},
				},
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}, true
		}
	})

	// 1. Both run() and runRouted() for `fab capacity --json` must call capacity.read and emit a JSON OBJECT
	// matching superfan.rs:551-626 and keeper/pass.rs:80-81.
	for _, via := range []string{"run", "routed"} {
		args := []string{"capacity", "--json", "--client-root", rootDir, "--project=demo", "n003"}
		var code int
		var stdout, stderr string
		if via == "run" {
			code, stdout, stderr = captureRun(args)
		} else {
			code, stdout, stderr = captureRouted(args)
		}
		if code != 0 {
			t.Fatalf("%s capacity --json exit=%d stderr=%q", via, code, stderr)
		}
		trimmed := strings.TrimSpace(stdout)
		if !strings.HasPrefix(trimmed, "{") {
			t.Fatalf("%s capacity --json must emit a JSON object, got %q", via, trimmed)
		}
		var doc map[string]any
		if err := json.Unmarshal([]byte(trimmed), &doc); err != nil {
			t.Fatalf("%s capacity --json invalid JSON object: %v (%q)", via, err, trimmed)
		}
		if _, hasOK := doc["ok"]; hasOK {
			t.Fatalf("%s capacity --json should not leak wire ok key: %v", via, doc)
		}
		if fabclient.NumInt(doc["v"]) != 1 {
			t.Fatalf("%s capacity --json v=%v, want 1", via, doc["v"])
		}
		nodes, ok := doc["nodes"].([]any)
		if !ok || len(nodes) != 1 {
			t.Fatalf("%s capacity --json nodes=%#v, want 1-element array", via, doc["nodes"])
		}
		n0, _ := nodes[0].(map[string]any)
		if fabclient.Str(n0["host"]) != "n003" || fabclient.Str(n0["state"]) != "UP" {
			t.Fatalf("%s capacity --json node[0]=%#v", via, n0)
		}
		if queued, ok := doc["queued"].([]any); !ok || len(queued) != 1 {
			t.Fatalf("%s capacity --json queued=%#v, want 1-element array", via, doc["queued"])
		}
		if fabclient.NumInt(doc["total_cores"]) != 32 {
			t.Fatalf("%s capacity --json lost total_cores field: %#v", via, doc)
		}
		if lastCapReq["project"] != "demo" {
			t.Fatalf("%s capacity.read project=%v, want demo", via, lastCapReq["project"])
		}
		reqHosts, _ := lastCapReq["host"].([]any)
		if len(reqHosts) != 1 || reqHosts[0] != "n003" {
			t.Fatalf("%s capacity.read host=%#v, want [n003]", via, lastCapReq["host"])
		}
	}

	// 2. The text and JSON checks agree, including incomplete and absent readings.
	for _, arm := range []struct {
		state string
		want  int
	}{{"OK", 0}, {"RED", 2}, {"UNKNOWN", 3}, {"", 3}} {
		mu.Lock()
		meterState = arm.state
		mu.Unlock()
		for _, format := range []string{"--json", "--meter"} {
			code, out, errOut := captureRun([]string{"capacity", format, "--check", "--client-root", rootDir})
			if code != arm.want {
				t.Fatalf("capacity %s --check %q exit=%d want %d stderr=%q", format, arm.state, code, arm.want, errOut)
			}
			if format == "--meter" && arm.state != "" && !strings.Contains(out, "METER "+arm.state) {
				t.Fatalf("lost server meter line: %q", out)
			}
		}
	}

	// 3. Plain text `fab capacity` succeeds and prints host/state.
	code, stdout, stderr := captureRun([]string{"capacity", "--client-root", rootDir})
	if code != 0 || !strings.Contains(stdout, "n003") || !strings.Contains(stdout, "UP") {
		t.Fatalf("plain capacity exit=%d out=%q err=%q", code, stdout, stderr)
	}
	// The table shows only figures admission reads: no slot column, even from a server that still sends free.slots
	// (build_slots bounded nothing in placement; a FREE-SLOTS column was a gauge that lied).
	if strings.Contains(stdout, "SLOTS") {
		t.Fatalf("plain capacity prints a slot figure admission never reads: %q", stdout)
	}

	// 4. Regression guard: `fab nodes --json` MUST still call node.list and emit a JSON ARRAY.
	code, stdout, stderr = captureRun([]string{"nodes", "--json", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("nodes --json exit=%d stderr=%q", code, stderr)
	}
	var nodeArr []any
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &nodeArr); err != nil || len(nodeArr) != 1 {
		t.Fatalf("nodes --json must remain a JSON array, got err=%v out=%q", err, stdout)
	}
	mu.Lock()
	sawCap, sawNodes := false, false
	for _, op := range ops {
		if op == "capacity.read" {
			sawCap = true
		}
		if op == "node.list" {
			sawNodes = true
		}
	}
	mu.Unlock()
	if !sawCap || !sawNodes {
		t.Fatalf("expected both capacity.read and node.list ops, saw %v", ops)
	}
}

func TestRow1FabAgreementPublishParity(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var pubReqs []map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "agreement.publish" {
			mu.Lock()
			pubReqs = append(pubReqs, req)
			mu.Unlock()
			return map[string]any{
				"ok":            true,
				"state":         "AGREED",
				"tip":           strings.Repeat("c", 40),
				"agreement_ref": "ag-1",
				"replayed":      false,
			}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
	})

	recordText := `{"v":1,"domain":"meld","agreement_id":"ag-1","state":"AGREED"}`
	sigText := "-----BEGIN SSH SIGNATURE-----\nfake-sig\n-----END SSH SIGNATURE-----"
	payload, _ := json.Marshal(map[string]string{"record": recordText, "signature": sigText})
	agrFile := filepath.Join(t.TempDir(), "signed.json")
	if err := os.WriteFile(agrFile, payload, 0o600); err != nil {
		t.Fatal(err)
	}

	// Exact agreement_pub.rs:213 invocation via runRouted.
	code, stdout, stderr := captureRouted([]string{
		"agreement", "publish", "--client-root", rootDir, "--file", agrFile,
	})
	if code != 0 {
		t.Fatalf("agreement publish exit=%d stderr=%q", code, stderr)
	}
	var outDoc map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &outDoc); err != nil {
		t.Fatalf("agreement publish stdout invalid JSON: %v (%q)", err, stdout)
	}
	if outDoc["state"] != "AGREED" || outDoc["agreement_ref"] != "ag-1" || outDoc["replayed"] != false {
		t.Fatalf("agreement publish stdout = %#v", outDoc)
	}
	if len(pubReqs) != 1 {
		t.Fatalf("agreement.publish calls = %d, want 1", len(pubReqs))
	}
	if pubReqs[0]["project"] != "demo" || pubReqs[0]["repo"] != "repo" || pubReqs[0]["record"] != recordText || pubReqs[0]["signature"] != sigText {
		t.Fatalf("agreement.publish req = %#v", pubReqs[0])
	}

	// Invalid invocations must fail with exit 1 and ZERO RPCs.
	emptySigFile := filepath.Join(t.TempDir(), "empty-sig.json")
	_ = os.WriteFile(emptySigFile, []byte(`{"record":"{}","signature":""}`), 0o600)
	badJSONFile := filepath.Join(t.TempDir(), "bad.json")
	_ = os.WriteFile(badJSONFile, []byte(`not-json`), 0o600)
	before := len(pubReqs)
	for _, args := range [][]string{
		{"agreement"},
		{"agreement", "status"},
		{"agreement", "publish", "--client-root", rootDir},
		{"agreement", "publish", "--client-root", rootDir, "--file", emptySigFile},
		{"agreement", "publish", "--client-root", rootDir, "--file", badJSONFile},
		{"agreement", "publish", "--client-root", rootDir, "--file", filepath.Join(t.TempDir(), "absent.json")},
	} {
		c, _, errOut := captureRun(args)
		if c != 1 || errOut == "" {
			t.Fatalf("bad agreement args %v: exit=%d err=%q, want exit 1", args, c, errOut)
		}
	}
	if len(pubReqs) != before {
		t.Fatalf("bad agreement args sent %d RPCs, want 0", len(pubReqs)-before)
	}
}

func TestRow1FabMirrorParity(t *testing.T) {
	binDir := t.TempDir()
	fakeFabd := filepath.Join(binDir, "fabd")
	script := `#!/bin/sh
if [ -n "$FAKE_FABD_ARGS_OUT" ]; then
  : > "$FAKE_FABD_ARGS_OUT"
  for a in "$@"; do
    printf '%s\n' "$a" >> "$FAKE_FABD_ARGS_OUT"
  done
fi
printf 'fake-fabd-stdout:%s\n' "$*"
printf 'fake-fabd-stderr\n' >&2
exit "${FAKE_FABD_EXIT:-0}"
`
	if err := os.WriteFile(fakeFabd, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	// 1. Exact shipped_fleet.json:1007 shape `fab mirror ensure --all` through runRouted,
	// even with partial FABD_PROJECT env set (mirror never binds a fabd client root).
	argsOut := filepath.Join(t.TempDir(), "args.txt")
	t.Setenv("FABD_BIN", fakeFabd)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_PROJECT", "partial-env-ignored")
	t.Setenv("FAKE_FABD_ARGS_OUT", argsOut)
	t.Setenv("FAKE_FABD_EXIT", "0")

	code, stdout, stderr := captureRouted([]string{"mirror", "ensure", "--all"})
	if code != 0 {
		t.Fatalf("mirror ensure --all exit=%d want 0; out=%q err=%q", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "fake-fabd-stdout:mirror ensure --all") || !strings.Contains(stderr, "fake-fabd-stderr") {
		t.Fatalf("mirror did not forward stdout/stderr: out=%q err=%q", stdout, stderr)
	}
	rawArgs, err := os.ReadFile(argsOut)
	if err != nil {
		t.Fatal(err)
	}
	gotArgs := strings.Split(strings.TrimSuffix(string(rawArgs), "\n"), "\n")
	wantArgs := []string{"mirror", "ensure", "--all"}
	if !reflect.DeepEqual(gotArgs, wantArgs) {
		t.Fatalf("mirror forwarded args = %#v, want %#v", gotArgs, wantArgs)
	}

	// 2. Exact exit code and argument preservation (including spaces) from fabd.
	t.Setenv("FAKE_FABD_EXIT", "7")
	code, _, _ = captureRun([]string{"mirror", "status", "--repo", "my repo", "--json"})
	if code != 7 {
		t.Fatalf("mirror exit code = %d, want 7", code)
	}
	rawArgs, err = os.ReadFile(argsOut)
	if err != nil {
		t.Fatal(err)
	}
	gotArgs = strings.Split(strings.TrimSuffix(string(rawArgs), "\n"), "\n")
	wantArgs = []string{"mirror", "status", "--repo", "my repo", "--json"}
	if !reflect.DeepEqual(gotArgs, wantArgs) {
		t.Fatalf("mirror status forwarded args = %#v, want %#v", gotArgs, wantArgs)
	}

	// 3. Sibling fabd resolution beats PATH, follows symlinked exe, and falls back to PATH.
	sibDir := t.TempDir()
	sibFabd := filepath.Join(sibDir, "fabd")
	sibFab := filepath.Join(sibDir, "fab")
	if err := os.WriteFile(sibFabd, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sibFab, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	pathDir := t.TempDir()
	pathFabd := filepath.Join(pathDir, "fabd")
	if err := os.WriteFile(pathFabd, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", pathDir)

	resolved, err := resolveFabdBinFrom("", sibFab)
	if err != nil || resolved != sibFabd {
		t.Fatalf("resolveFabdBinFrom(sibling) = (%q, %v), want %q", resolved, err, sibFabd)
	}
	linkFab := filepath.Join(t.TempDir(), "fab-link")
	if err := os.Symlink(sibFab, linkFab); err != nil {
		t.Fatal(err)
	}
	resolved, err = resolveFabdBinFrom("", linkFab)
	wantSibFabd := sibFabd
	if realSib, rerr := filepath.EvalSymlinks(sibFabd); rerr == nil && realSib != "" {
		wantSibFabd = realSib
	}
	if err != nil || resolved != wantSibFabd {
		t.Fatalf("resolveFabdBinFrom(symlink) = (%q, %v), want %q", resolved, err, wantSibFabd)
	}
	if err := os.Remove(sibFabd); err != nil {
		t.Fatal(err)
	}
	resolved, err = resolveFabdBinFrom("", sibFab)
	if err != nil || resolved != pathFabd {
		t.Fatalf("resolveFabdBinFrom(PATH fallback) = (%q, %v), want %q", resolved, err, pathFabd)
	}
	t.Setenv("PATH", t.TempDir())
	if got, err := resolveFabdBinFrom("", sibFab); err == nil {
		t.Fatalf("resolveFabdBinFrom(missing) = %q, want error", got)
	}

	// 4. Missing FABD_BIN target exits 1 with stderr diagnostic.
	t.Setenv("FABD_BIN", filepath.Join(t.TempDir(), "absent-fabd"))
	code, _, stderr = captureRun([]string{"mirror", "ensure", "--all"})
	if code != 1 || stderr == "" {
		t.Fatalf("absent FABD_BIN exit=%d err=%q, want exit 1 with stderr", code, stderr)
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
		{"help", "mirror"},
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
		{"nodes", "--help"},
		{"nodes", "-h"},
		{"capacity", "--help"},
		{"capacity", "-h"},
		{"whoami", "--help"},
		{"whoami", "-h"},
		{"tail", "--help"},
		{"tail", "-h"},
		{"logs", "--help"},
		{"status", "--help"},
		{"status", "-h"},
		{"status", "--waits", "--help"},
		{"agreement", "--help"},
		{"agreement", "-h"},
		{"agreement", "publish", "--help"},
		{"mirror", "--help"},
		{"mirror", "-h"},
		{"mirror", "ensure", "--help"},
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
	}{{"with", []string{fabclient.WorkKinds}, "browser"}, {"without", []string{}, nil}} {
		var submit map[string]any
		root := filepath.Join(t.TempDir(), "root-"+tc.name)
		startFakeServerWithFeatures(t, root, "demo", "repo", tc.features, func(_ net.Conn, req map[string]any) (map[string]any, bool) {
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
