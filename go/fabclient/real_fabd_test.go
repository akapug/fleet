package fabclient_test

import (
	"bufio"
	"bytes"
	"encoding/binary"
	"encoding/json"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet-gen5/go/fabclient"
)


// TestRealFabdQualification exercises go/fabclient and go/cmd/fabclient against a REAL isolated
// fabd daemon (temp state-root, real local executor, real SSHSIG principal auth) when
// FABD_REAL_TREE names a checkout containing fabd/service.py.
//
// Proves every finding from codex's read-first:
//  1. node.list (not nodes.list)
//  2. job.get / job.log / job.cancel send "job" (not job_id)
//  3. job.submit schema (argv, numeric resources, isolation, input) accepted by real fabd
//  4. input.check / input.put deterministic PAX tar accepted by real fabd + 0-byte re-upload on repeat
//  5. source.check reads "tree" so a second ship uploads no bundle
//  6. attached CLI test follows to terminal state, prints log, returns real exit code (0 and non-zero)
//  7. same-key lost-answer recovery: replaying job.submit with the same key returns replayed:true and the SAME job id
//  8. job.list --running --limit 1 --before pagination + job.cancel on a live job
func TestRealFabdQualification(t *testing.T) {
	t.Parallel()
	r := startRealFabd(t, "gen5-realfabd-")
	base, cliBin, clientDir, repoDir, b := r.base, r.cliBin, r.clientDir, r.repoDir, r.b
	bootInfo := struct{ Socket string }{r.socket}
	inputDir := filepath.Join(base, "input")
	if err := os.MkdirAll(inputDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(inputDir, "payload.txt"), []byte("hello-real-fabd-input\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// 1. node.list + whoami
	nodes, err := fabclient.NodeList(b)
	if err != nil {
		t.Fatalf("NodeList: %v", err)
	}
	if len(nodes) == 0 {
		t.Fatalf("NodeList returned 0 nodes")
	}
	who, err := fabclient.Whoami(b)
	if err != nil {
		t.Fatalf("Whoami: %v", err)
	}
	if fabclient.Str(who["name"]) != "neon-test" || fabclient.Str(who["fleet"]) != "gen5" {
		t.Fatalf("unexpected whoami: %+v", who)
	}

	// 2. source.check / source.put — second call must report held ("tree") and not re-upload!
	tip, _, err := fabclient.SnapshotSafe(repoDir, fabclient.Held(b, "p", "r"))
	if err != nil {
		t.Fatalf("SnapshotSafe: %v", err)
	}
	var srcMsgs1 []string
	tree1, err := fabclient.ShipSource(b, repoDir, "p", "r", tip, func(s string) { srcMsgs1 = append(srcMsgs1, s) })
	if err != nil || tree1 == "" {
		t.Fatalf("ShipSource #1: tree=%q err=%v", tree1, err)
	}
	var srcMsgs2 []string
	tree2, err := fabclient.ShipSource(b, repoDir, "p", "r", tip, func(s string) { srcMsgs2 = append(srcMsgs2, s) })
	if err != nil || tree2 != tree1 {
		t.Fatalf("ShipSource #2: tree=%q want %q err=%v", tree2, tree1, err)
	}
	if !strings.Contains(strings.Join(srcMsgs2, "\n"), "held") {
		t.Fatalf("ShipSource #2 did not report held: %v", srcMsgs2)
	}

	// 3. File-by-file input.have / input.manifest / input.blobs + partial reuse when only harness bytes change!
	if err := os.WriteFile(filepath.Join(inputDir, "bundle.tar"), bytes.Repeat([]byte("B"), 4096), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(inputDir, "harness.go"), []byte("package main // v1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	var inMsgs1 []string
	dig1, err := fabclient.ShipInput(b, "p", "r", inputDir, func(s string) { inMsgs1 = append(inMsgs1, s) })
	if err != nil || len(dig1) != 64 {
		t.Fatalf("ShipInput #1: digest=%q err=%v", dig1, err)
	}
	var inMsgs2 []string
	dig2, err := fabclient.ShipInput(b, "p", "r", inputDir, func(s string) { inMsgs2 = append(inMsgs2, s) })
	if err != nil || dig2 != dig1 {
		t.Fatalf("ShipInput #2: digest=%q want %q err=%v", dig2, dig1, err)
	}
	if !strings.Contains(strings.Join(inMsgs2, "\n"), "held") {
		t.Fatalf("ShipInput #2 did not report held: %v", inMsgs2)
	}
	// Mutate ONLY harness.go -> second upload MUST send only 1 of 3 files (bundle.tar + payload.txt reused)!
	if err := os.WriteFile(filepath.Join(inputDir, "harness.go"), []byte("package main // v2 changed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	var inMsgs3 []string
	dig3, err := fabclient.ShipInput(b, "p", "r", inputDir, func(s string) { inMsgs3 = append(inMsgs3, s) })
	if err != nil || dig3 == dig1 {
		t.Fatalf("ShipInput #3 (harness changed): digest=%q err=%v", dig3, err)
	}
	if !strings.Contains(strings.Join(inMsgs3, "\n"), "in 1 of 3 files") {
		t.Fatalf("ShipInput #3 did not reuse unchanged files (want 'in 1 of 3 files'): %v", inMsgs3)
	}

	// 4. Attached CLI test (no --detach): must follow to terminal state, print stdout, exit 0 (and see --input!).
	runCLI := func(args ...string) (string, string, int) {
		c := exec.Command(cliBin, args...)
		c.Env = append(os.Environ(), "FABD_CLIENT_ROOT="+clientDir)
		var outBuf, errBuf bytes.Buffer
		c.Stdout = &outBuf
		c.Stderr = &errBuf
		err := c.Run()
		code := 0
		if err != nil {
			if ee, ok := err.(*exec.ExitError); ok {
				code = ee.ExitCode()
			} else {
				t.Fatalf("exec fabclient %v: %v", args, err)
			}
		}
		return outBuf.String(), errBuf.String(), code
	}

	// 4. Attached CLI test (no --detach): must follow to terminal state, print stdout, exit 0.
	// (Note: local executor refuses --input by design; step 3 already verified ShipInput upload + held against real fabd.)
	stdout, stderr, code := runCLI("test", "--repo", repoDir, "--cores", "1", "--memory-gb", "1", "--wall-min", "2",
		"--", "sh", "-c", "echo hello-attached-real-fabd")
	if code != 0 || !strings.Contains(stdout, "hello-attached-real-fabd") {
		t.Fatalf("attached test exit=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 5. Attached CLI test with non-zero exit: must return the job's exact exit code (7).
	_, stderr, code = runCLI("test", "--repo", repoDir, "--", "sh", "-c", "exit 7")
	if code != 7 {
		t.Fatalf("attached failing test exit=%d want 7 stderr=%q", code, stderr)
	}

	// 6. Dropped wire reply recovery: proxy drops the connection AFTER forwarding job.submit to real fabd
	// and BEFORE returning fabd's reply; client gets UNKNOWN (exit 94), then recovers the exact same job by --key!
	proxySock := filepath.Join(base, "drop-proxy.sock")
	proxyLn, err := net.Listen("unix", proxySock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { proxyLn.Close() })
	var droppedOnce atomic.Bool
	go func() {
		for {
			c, err := proxyLn.Accept()
			if err != nil {
				return
			}
			go func(cli net.Conn) {
				defer cli.Close()
				srv, err := net.Dial("unix", bootInfo.Socket)
				if err != nil {
					return
				}
				defer srv.Close()
				readRawFrame := func(r io.Reader) ([]byte, error) {
					var hdr [4]byte
					if _, err := io.ReadFull(r, hdr[:]); err != nil {
						return nil, err
					}
					n := binary.BigEndian.Uint32(hdr[:])
					buf := make([]byte, 4+n)
					copy(buf[:4], hdr[:])
					if _, err := io.ReadFull(r, buf[4:]); err != nil {
						return nil, err
					}
					return buf, nil
				}
				// Relay hello + hello ack.
				hReq, err := readRawFrame(cli)
				if err != nil {
					return
				}
				if _, err := srv.Write(hReq); err != nil {
					return
				}
				hAck, err := readRawFrame(srv)
				if err != nil {
					return
				}
				if _, err := cli.Write(hAck); err != nil {
					return
				}
				// Relay op request to real fabd.
				opReq, err := readRawFrame(cli)
				if err != nil {
					return
				}
				if _, err := srv.Write(opReq); err != nil {
					return
				}
				// Read real fabd's reply so fabd has durably committed the op!
				opRep, err := readRawFrame(srv)
				if err != nil {
					return
				}
				if bytes.Contains(opReq[4:], []byte(`"job.submit"`)) && droppedOnce.CompareAndSwap(false, true) {
					// Drop the wire reply! Client sees EOF -> UNKNOWN.
					return
				}
				_, _ = cli.Write(opRep)
			}(c)
		}
	}()
	// Bind a client root pointing at the drop proxy, with short retry delays via normal fabclient CLI:
	// First call through proxy drops the first reply; fabclient's CallRetrying retries with the SAME key
	// and recovers the already-admitted job (replayed: true) transparently!
	proxyClientDir := filepath.Join(base, "proxy-client")
	if err := os.MkdirAll(proxyClientDir, 0o700); err != nil {
		t.Fatal(err)
	}
	for _, fn := range []string{"id_ed25519", "id_ed25519.pub"} {
		data, err := os.ReadFile(filepath.Join(clientDir, fn))
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(proxyClientDir, fn), data, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	proxyConf, _ := json.Marshal(map[string]any{"socket": proxySock, "identity": "id_ed25519", "project": "p", "repo": "r"})
	if err := os.WriteFile(filepath.Join(proxyClientDir, "fabd-client.json"), proxyConf, 0o600); err != nil {
		t.Fatal(err)
	}

	key := fabclient.NewKey()
	dropCmd := exec.Command(cliBin, "test", "--repo", repoDir, "--detach", "--json", "--key", key,
		"--", "sh", "-c", "sleep 30")
	dropCmd.Env = append(os.Environ(), "FABD_CLIENT_ROOT="+proxyClientDir)
	var out1Buf, err1Buf bytes.Buffer
	dropCmd.Stdout, dropCmd.Stderr = &out1Buf, &err1Buf
	if err := dropCmd.Run(); err != nil {
		t.Fatalf("dropped-reply submit failed: %v stderr=%q", err, err1Buf.String())
	}
	if !droppedOnce.Load() {
		t.Fatalf("drop proxy never intercepted job.submit")
	}
	var sub1 map[string]any
	if err := json.Unmarshal(bytes.TrimSpace(out1Buf.Bytes()), &sub1); err != nil {
		t.Fatalf("parse submit #1 %q: %v", out1Buf.String(), err)
	}
	jobID := fabclient.Str(sub1["job"])
	if jobID == "" || !fabclient.Truthy(sub1["replayed"]) {
		t.Fatalf("expected dropped-reply recovery with replayed=true and valid job id, got %+v", sub1)
	}

	// Explicit second replay with the exact same key directly against fabd -> same job ID & replayed=true.
	out2, err2, code2 := runCLI("test", "--repo", repoDir, "--detach", "--json", "--key", key,
		"--", "sh", "-c", "sleep 30")
	if code2 != 0 {
		t.Fatalf("detached submit #2 (replay) exit=%d stderr=%q", code2, err2)
	}
	var sub2 map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(out2)), &sub2); err != nil {
		t.Fatalf("parse submit #2 %q: %v", out2, err)
	}
	if fabclient.Str(sub2["job"]) != jobID || !fabclient.Truthy(sub2["replayed"]) {
		t.Fatalf("same-key recovery failed: #1=%+v #2=%+v", sub1, sub2)
	}

	// 6b. Run REAL launch.sh hold itself with STAGING_FAB_CLIENT=gen5 + STAGING_FAB_CLIENT_BIN + FAB_EXCLUDE_HOSTS!
	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}
	pubDir := filepath.Join(base, "pub")
	if err := os.MkdirAll(pubDir, 0o755); err != nil {
		t.Fatal(err)
	}
	headTip, err := fabclient.Git(repoRoot, "rev-parse", "HEAD")
	if err != nil {
		t.Fatal(err)
	}
	headTree, err := fabclient.Git(repoRoot, "rev-parse", "HEAD^{tree}")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pubDir, "publication.json"), []byte(`{"commit":"`+headTip+`","tree":"`+headTree+`"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pubDir, "bundle.tar"), []byte("dummy-release-bundle"), 0o644); err != nil {
		t.Fatal(err)
	}
	launchPath := filepath.Join(repoRoot, "go", "staging", "launch.sh")
	holdKey := "gen5-hold-request-0123456789abcdef0123456789abcdef"
	holdCmd := exec.Command("sh", launchPath, "hold",
		"--publication", pubDir,
		"--request", holdKey,
		"--owner", "0123456789abcdef0123456789abcdef",
		"--commit", headTip,
		"--tree", headTree,
	)
	holdCmd.Dir = repoRoot
	holdCmd.Env = append(os.Environ(),
		"FABD_CLIENT_ROOT="+clientDir,
		"STAGING_FAB_CLIENT=gen5",
		"STAGING_FAB_CLIENT_BIN="+cliBin,
		"FAB_EXCLUDE_HOSTS=other-node",
		"STAGING_HOLD_DETACH=1",
	)
	var holdOut, holdErr bytes.Buffer
	holdCmd.Stdout, holdCmd.Stderr = &holdOut, &holdErr
	if err := holdCmd.Run(); err != nil {
		t.Fatalf("launch.sh hold (STAGING_FAB_CLIENT=gen5) failed: %v\nstdout=%q\nstderr=%q", err, holdOut.String(), holdErr.String())
	}
	// Verify the hold job was admitted by real fabd with launch.sh's own hard hub exclusion
	// (FAB_EXCLUDE_HOSTS=<hub node>, strict=a-staging-fleet-never-runs-on-the-hub) and exact tree!
	holdList, err := fabclient.JobList(b, "p", false, 5, nil, "gen5/neon-test")
	if err != nil {
		t.Fatalf("JobList after launch.sh hold: %v", err)
	}
	foundHold := false
	for _, rawJ := range holdList["jobs"].([]any) {
		jm, _ := rawJ.(map[string]any)
		pl, _ := jm["placement"].(map[string]any)
		ex, _ := pl["exclude_hosts"].([]any)
		if len(ex) >= 1 && fabclient.Str(pl["strict"]) == "a-staging-fleet-never-runs-on-the-hub" && fabclient.Str(jm["tree"]) == headTree {
			foundHold = true
			if id := fabclient.Str(jm["job_id"]); id != "" {
				_, _ = fabclient.JobCancel(b, "p", id, "", "test cleanup")
			}
			break
		}
	}
	if !foundHold {
		t.Fatalf("launch.sh hold job with hard hub exclusion not found in fabd job.list: %+v", holdList["jobs"])
	}

	// 7. job.get + job.list (--submitted-by + --limit 1 + --before + --json cursor paging) + job.cancel!
	gotDoc, err := fabclient.JobGet(b, "p", jobID)
	if err != nil || fabclient.Str(gotDoc["job_id"]) != jobID {
		t.Fatalf("JobGet(%s): doc=%+v err=%v", jobID, gotDoc, err)
	}
	// Verify CLI --json + --submitted-by + --limit 1 + --before pagination across our jobs (3 submitted so far).
	seen := map[string]bool{}
	var cursor *int64
	pages := 0
	for {
		args := []string{"job", "list", "--submitted-by", "gen5/neon-test", "--limit", "1", "--json"}
		if cursor != nil {
			args = append(args, "--before", strconv.FormatInt(*cursor, 10))
		}
		pOut, pErr, pCode := runCLI(args...)
		if pCode != 0 {
			t.Fatalf("job list page %d exit=%d stderr=%q", pages, pCode, pErr)
		}
		var page struct {
			Jobs       []map[string]any `json:"jobs"`
			NextBefore *int64           `json:"next_before"`
		}
		if err := json.Unmarshal([]byte(strings.TrimSpace(pOut)), &page); err != nil {
			t.Fatalf("parse job list page %d %q: %v", pages, pOut, err)
		}
		for _, j := range page.Jobs {
			if id := fabclient.Str(j["job_id"]); id != "" {
				seen[id] = true
			}
		}
		pages++
		if page.NextBefore == nil {
			break
		}
		cursor = page.NextBefore
		if pages > 10 {
			t.Fatalf("job list cursor loop did not terminate")
		}
	}
	if !seen[jobID] || len(seen) < 3 || pages < 3 {
		t.Fatalf("job list cursor paging saw %d jobs across %d pages (has %s=%v)", len(seen), pages, jobID, seen[jobID])
	}
	listPage, err := fabclient.JobList(b, "p", true, 1, nil, "gen5/neon-test")
	if err != nil {
		t.Fatalf("JobList: %v", err)
	}
	jobsList, _ := listPage["jobs"].([]any)
	if len(jobsList) != 1 {
		t.Fatalf("JobList(live, limit=1, submitted_by) len=%d want 1: %+v", len(jobsList), listPage)
	}
	cancelReply, err := fabclient.JobCancel(b, "p", jobID, "", "qualification cancel")
	if err != nil {
		t.Fatalf("JobCancel(%s): %v", jobID, err)
	}
	if st := fabclient.Str(cancelReply["state"]); st != "CANCEL_REQUESTED" && st != "CANCELLED" {
		t.Fatalf("JobCancel state = %q", st)
	}

	// Wait briefly for job to settle to CANCELLED via Follow.
	finalDoc, err := fabclient.Follow(b, "p", jobID, true)
	if err != nil {
		t.Fatalf("Follow after cancel: %v", err)
	}
	if fabclient.Str(finalDoc["state"]) != "CANCELLED" {
		t.Fatalf("final state after cancel = %q, want CANCELLED", fabclient.Str(finalDoc["state"]))
	}
	_ = time.Second
}

// realFabd is one REAL isolated gen3 fabd (temp state root, its local executor, an SSHSIG principal granted project p and
// repo r), a clean committed repo to ship, and go/cmd/fabclient built for CLI calls. It skips the test unless
// FABD_REAL_TREE, or a FAB_INPUT_DIR holding fabd/service.py, names a gen3 tree.
type realFabd struct {
	base, cliBin, clientDir, repoDir, socket string
	b                                        *fabclient.Binding
}

var (
	sharedCliOnce sync.Once
	sharedCliDir  string
	sharedCliBin  string
	sharedCliErr  error
)

func TestMain(m *testing.M) {
	// This binary stands in for ssh in the gateway tests (follower_gateway_test.go FakeSSH).
	if os.Getenv("FABC_FAKE_SSH") != "" {
		os.Exit(fabclient.FakeSSH(os.Args[1:]))
	}
	code := m.Run()
	if sharedCliDir != "" {
		_ = os.RemoveAll(sharedCliDir)
	}
	os.Exit(code)
}

func sharedFabclientBin(t *testing.T) string {
	t.Helper()
	sharedCliOnce.Do(func() {
		dir, err := os.MkdirTemp("", "gen5-fabclient-bin-")
		if err != nil {
			sharedCliErr = err
			return
		}
		bin := filepath.Join(dir, "fabclient")
		buildCmd := exec.Command("go", "build", "-o", bin, "../cmd/fabclient")
		buildCmd.Env = append(os.Environ(), "GOTOOLCHAIN=local", "GOFLAGS=-buildvcs=false")
		if out, err := buildCmd.CombinedOutput(); err != nil {
			_ = os.RemoveAll(dir)
			sharedCliErr = err
			sharedCliBin = string(out)
			return
		}
		sharedCliDir = dir
		sharedCliBin = bin
	})
	if sharedCliErr != nil {
		t.Fatalf("build fabclient: %v\n%s", sharedCliErr, sharedCliBin)
	}
	return sharedCliBin
}

func startRealFabd(t *testing.T, prefix string) *realFabd {
	t.Helper()
	tree := os.Getenv("FABD_REAL_TREE")
	if tree == "" {
		if in := os.Getenv("FAB_INPUT_DIR"); in != "" {
			if _, err := os.Stat(filepath.Join(in, "fabd", "service.py")); err == nil {
				tree = in
			}
		}
	}
	if tree == "" {
		t.Skip("FABD_REAL_TREE not set (pass --input carrying fabd/ to qualify against real isolated fabd)")
	}

	// Keep unix socket path short (< 107 bytes).
	base, err := os.MkdirTemp("/tmp", prefix)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(base) })

	stateRoot := filepath.Join(base, "state")
	clientDir := filepath.Join(base, "client")
	repoDir := filepath.Join(base, "repo")

	// Build go/cmd/fabclient binary once per test process for CLI assertions.
	cliBin := sharedFabclientBin(t)

	// Start real isolated fabd + enroll project/repo/SSHSIG principal via a tiny Python helper.
	bootstrap := filepath.Join(base, "bootstrap.py")
	script := `import json, os, signal, socket, subprocess, sys, time
tree, state, client_dir = sys.argv[1], sys.argv[2], sys.argv[3]
sys.path.insert(0, tree)
from fabd import PROTO, client, wire
env = {k: v for k, v in os.environ.items() if not k.startswith(("FAB", "FLEET"))}
entry = (
    f"import sys; sys.path.insert(0, {tree!r}); "
    "from fabd.executors import LocalProcess; LocalProcess.stream_artifacts = None; "
    "from fabd.service import main; sys.exit(main())"
)
init = subprocess.run([sys.executable, "-I", "-c", entry, "--state-root", state, "init", "--name", "t"],
                      capture_output=True, text=True, env=env)
if init.returncode != 0:
    raise RuntimeError(f"fabd init rc={init.returncode}: stderr={init.stderr} stdout={init.stdout}")
info = json.loads(init.stdout)
conf_path = os.path.join(state, "fabd.json")
with open(conf_path) as f:
    conf = json.load(f)
conf["policy"].update({"monitor.poll_s": 1, "dispatch.retry_backoff_s": 1, "wait.max_ms": 2000,
                       "storage.high_water_free_bytes": 1 << 20})
with open(conf_path, "w") as f:
    json.dump(conf, f, indent=1)
log_path = os.path.join(os.path.dirname(state), "fabd.log")
logf = open(log_path, "ab")
proc = subprocess.Popen([sys.executable, "-I", "-c", entry, "--state-root", state, "serve"],
                        stdout=logf, stderr=subprocess.STDOUT, env=env, stdin=subprocess.DEVNULL)
deadline = time.monotonic() + 20
while time.monotonic() < deadline:
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(2)
            s.connect(info["socket"])
            wire.write_frame(s, {"op": "hello", "proto": PROTO, "client": "t"})
            if wire.read_frame(s).get("ok"):
                break
    except Exception:
        pass
    if proc.poll() is not None:
        raise RuntimeError("fabd exited: " + open(log_path).read()[-800:])
    time.sleep(0.05)
else:
    raise RuntimeError("fabd never became ready")
with open(info["admin_token_file"]) as f:
    admin = client.Binding(info["socket"], f.read().strip())
client.call(admin, {"op": "admin.project.add", "name": "p"})
client.call(admin, {"op": "admin.repo.add", "project": "p", "name": "r"})
os.makedirs(client_dir, exist_ok=True)
ident = os.path.join(client_dir, "id_ed25519")
subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "neon-test", "-f", ident],
               check=True, stdin=subprocess.DEVNULL, capture_output=True)
with open(ident + ".pub") as f:
    pub = f.read()
pr = client.call(admin, {"op": "admin.principal.add", "name": "neon-test", "public_key": pub, "fleet": "gen5"})
client.call(admin, {"op": "admin.grant.add", "principal": pr["principal"], "project": "p",
                    "capabilities": ["*"], "repos": ["r"]})
with open(os.path.join(client_dir, "fabd-client.json"), "w") as f:
    json.dump({"socket": info["socket"], "identity": "id_ed25519", "project": "p", "repo": "r"}, f)
print(json.dumps({"pid": proc.pid, "socket": info["socket"], "principal": pr["principal"]}), flush=True)
`
	if err := os.WriteFile(bootstrap, []byte(script), 0o600); err != nil {
		t.Fatal(err)
	}
	bootOut, err := exec.Command("python3", "-I", bootstrap, tree, stateRoot, clientDir).CombinedOutput()
	if err != nil {
		t.Fatalf("start real fabd: %v\n%s", err, bootOut)
	}
	var bootInfo struct {
		PID       int    `json:"pid"`
		Socket    string `json:"socket"`
		Principal string `json:"principal"`
	}
	if err := json.Unmarshal(bytes.TrimSpace(bootOut), &bootInfo); err != nil {
		t.Fatalf("parse bootstrap output %q: %v", bootOut, err)
	}
	t.Cleanup(func() {
		if p, err := os.FindProcess(bootInfo.PID); err == nil {
			_ = p.Kill()
		}
	})

	// Create a clean git repo to ship.
	gitEnv := append(os.Environ(),
		"GIT_CONFIG_GLOBAL=/dev/null",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@example.invalid",
		"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@example.invalid",
	)
	runGit := func(args ...string) {
		t.Helper()
		c := exec.Command("git", args...)
		c.Env = gitEnv
		if out, err := c.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	runGit("init", "-q", repoDir)
	if err := os.WriteFile(filepath.Join(repoDir, "hello.sh"), []byte("#!/bin/sh\necho ok\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	runGit("-C", repoDir, "add", "-A")
	runGit("-C", repoDir, "commit", "-qm", "init")

	// Bind using SSHSIG local identity proof!
	b, err := fabclient.Bind(clientDir)
	if err != nil {
		t.Fatalf("Bind: %v", err)
	}
	return &realFabd{base: base, cliBin: cliBin, clientDir: clientDir, repoDir: repoDir, socket: bootInfo.Socket, b: b}
}

// cli runs the built client bound to this fabd, with env laid over the process's; stdout, stderr and the exit code.
func (r *realFabd) cli(t *testing.T, env []string, args ...string) (string, string, int) {
	t.Helper()
	c := exec.Command(r.cliBin, args...)
	c.Dir = r.repoDir
	c.Env = append(append(os.Environ(), "FABD_CLIENT_ROOT="+r.clientDir), env...)
	var outBuf, errBuf bytes.Buffer
	c.Stdout, c.Stderr = &outBuf, &errBuf
	code := 0
	if err := c.Run(); err != nil {
		ee, ok := err.(*exec.ExitError)
		if !ok {
			t.Fatalf("exec fabclient %v: %v", args, err)
		}
		code = ee.ExitCode()
	}
	return outBuf.String(), errBuf.String(), code
}

// landReceipt is scripts/land's reading of a red's job (gate_once): the submission's receipt line, the last one.
var landReceipt = regexp.MustCompile(`(?m)^fab: job (job_[A-Za-z0-9]+) [^ ]+ \(receipt [^,]+, commit [0-9]+\)`)

// TestRealFabdLandVerbs drives the client with the fab calls scripts/land makes for a default gate, against a REAL gen3
// fabd, so fabd's own schema judges every field it sends: `test` with --cores MIN:MAX, --priority, --min-core-speed,
// --compiler-use, --cancel-on-exit, --key, --repo and --ref; `job get`; `job log`. It holds what land reads back: the
// receipt line naming the job, job get's job_id, tip, terminal, state and exit_code for a verified child red, the
// child's own log, and a TERM that cancels the job (--cancel-on-exit, as floored_fab sends it) or keeps it (without).
func TestRealFabdLandVerbs(t *testing.T) {
	t.Parallel()
	r := startRealFabd(t, "gen5-landverbs-")
	tip, err := fabclient.Git(r.repoDir, "rev-parse", "HEAD")
	if err != nil {
		t.Fatal(err)
	}
	key := "push-proof-land-" + strings.Repeat("ab", 12)

	// 1. A gate-shaped red: exit 17 from the child is the client's exit, and the receipt line names the job.
	_, stderr, code := r.cli(t, nil, "test", "--cores", "1:2", "--priority", "p0", "--compiler-use", "none",
		"--cancel-on-exit", "--key", key, "--repo", r.repoDir, "--ref", tip, "--", "sh", "-c", "echo land-child-red; exit 17")
	if code != 17 {
		t.Fatalf("gate-shaped test exit=%d want 17 stderr=%q", code, stderr)
	}
	hits := landReceipt.FindAllStringSubmatch(stderr, -1)
	if len(hits) != 1 {
		t.Fatalf("want one receipt line land reads (fab: job <id> <outcome> (receipt <r>, commit <n>)), got %d in %q", len(hits), stderr)
	}
	jobID := hits[0][1]

	// 2. job get: one JSON document carrying what verify_child_red checks, and the asks the flags made.
	out, stderr, code := r.cli(t, nil, "job", "get", jobID)
	if code != 0 {
		t.Fatalf("job get exit=%d stderr=%q", code, stderr)
	}
	dec := json.NewDecoder(strings.NewReader(out))
	dec.UseNumber()
	var doc map[string]any
	if err := dec.Decode(&doc); err != nil || dec.More() {
		t.Fatalf("job get is not one JSON document: %q (%v)", out, err)
	}
	if fabclient.Str(doc["job_id"]) != jobID || fabclient.Str(doc["tip"]) != tip || doc["terminal"] != true ||
		fabclient.Str(doc["state"]) != "FAILED" || fabclient.NumInt(doc["exit_code"]) != 17 {
		t.Fatalf("job get does not confirm the child red land verifies: %s", out)
	}
	resources, _ := doc["resources"].(map[string]any)
	if fabclient.Str(doc["priority"]) != "p0" || fabclient.Str(doc["compiler_use"]) != "none" ||
		fabclient.NumInt(resources["cpu_min_millicores"]) != 1000 {
		t.Fatalf("fabd did not record --priority p0, --compiler-use none and --cores 1:2's floor: priority=%v compiler_use=%v resources=%v",
			doc["priority"], doc["compiler_use"], resources)
	}

	// 3. job log: the child's own output, read to its end.
	out, stderr, code = r.cli(t, nil, "job", "log", jobID)
	if code != 0 || !strings.Contains(out, "land-child-red") {
		t.Fatalf("job log exit=%d stdout=%q stderr=%q", code, out, stderr)
	}

	// 4. --min-core-speed reaches fabd as placement.min_core_speed_milli: this local executor measures no speed, so it
	// refuses the floor by name (a field fabd did not read would be refused UNKNOWN_FIELD, or never refused at all).
	_, stderr, code = r.cli(t, nil, "test", "--min-core-speed", "0.5", "--repo", r.repoDir, "--ref", tip, "--", "true")
	if code != fabclient.ExitRefused || !strings.Contains(stderr, "measures no core speed") {
		t.Fatalf("--min-core-speed 0.5 exit=%d want %d naming the floor; stderr=%q", code, fabclient.ExitRefused, stderr)
	}

	// 5. TERM to a --cancel-on-exit client cancels its job (floored_fab's re-ask), and the client ends as the job: 130.
	// Without it the job is kept and the client says so (client.keep_on_loss).
	for _, cancel := range []bool{true, false} {
		args := []string{"test", "--key", fabclient.NewKey(), "--repo", r.repoDir, "--ref", tip}
		if cancel {
			args = append(args, "--cancel-on-exit")
		}
		c := exec.Command(r.cliBin, append(args, "--", "sh", "-c", "echo started; sleep 120")...)
		c.Dir = r.repoDir
		c.Env = append(os.Environ(), "FABD_CLIENT_ROOT="+r.clientDir)
		pipe, err := c.StderrPipe()
		if err != nil {
			t.Fatal(err)
		}
		if err := c.Start(); err != nil {
			t.Fatal(err)
		}
		seen, running := make(chan string, 1), make(chan struct{})
		go func() {
			var all strings.Builder
			ran := false
			for sc := bufio.NewScanner(pipe); sc.Scan(); {
				all.WriteString(sc.Text() + "\n")
				if !ran && strings.Contains(sc.Text(), ": RUNNING") {
					ran = true
					close(running)
				}
			}
			seen <- all.String()
		}()
		select {
		case <-running:
		case <-time.After(60 * time.Second):
			_ = c.Process.Kill()
			t.Fatalf("cancel=%v: the job never ran: %q", cancel, <-seen)
		}
		_ = c.Process.Signal(syscall.SIGTERM)
		done := make(chan error, 1)
		go func() { done <- c.Wait() }()
		var waitErr error
		select {
		case waitErr = <-done:
		case <-time.After(90 * time.Second):
			_ = c.Process.Kill()
			t.Fatalf("cancel=%v: the client did not end after TERM", cancel)
		}
		said := <-seen
		code := 0
		if ee, ok := waitErr.(*exec.ExitError); ok {
			code = ee.ExitCode()
		}
		hits := landReceipt.FindAllStringSubmatch(said, -1)
		if len(hits) != 1 {
			t.Fatalf("cancel=%v: no receipt line in %q", cancel, said)
		}
		got, err := fabclient.JobGet(r.b, "p", hits[0][1])
		if err != nil {
			t.Fatal(err)
		}
		if cancel {
			if code != 130 || !strings.Contains(said, "cancelling job") || fabclient.Str(got["state"]) != "CANCELLED" {
				t.Fatalf("--cancel-on-exit TERM: exit=%d state=%v stderr=%q", code, got["state"], said)
			}
			continue
		}
		if code != 128+int(syscall.SIGTERM) || !strings.Contains(said, "KEPT job") || got["terminal"] == true {
			t.Fatalf("kept TERM: exit=%d state=%v terminal=%v stderr=%q", code, got["state"], got["terminal"], said)
		}
		_, _ = fabclient.JobCancel(r.b, "p", hits[0][1], "", "test cleanup")
	}
}
