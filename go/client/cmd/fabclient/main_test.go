package fabclient

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func captureRun(args []string) (int, string, string) {
	origOut, origErr := os.Stdout, os.Stderr
	rOut, wOut, _ := os.Pipe()
	rErr, wErr, _ := os.Pipe()
	os.Stdout, os.Stderr = wOut, wErr

	var outBuf, errBuf bytes.Buffer
	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, _ = io.Copy(&outBuf, rOut)
	}()
	go func() {
		defer wg.Done()
		_, _ = io.Copy(&errBuf, rErr)
	}()

	code := run(args)

	_ = wOut.Close()
	_ = wErr.Close()
	wg.Wait()
	_ = rOut.Close()
	_ = rErr.Close()
	os.Stdout, os.Stderr = origOut, origErr
	return code, outBuf.String(), errBuf.String()
}

type fakeServer struct {
	features []string // the hello's features; none unless startFakeServerFeatures names them
	root     string
	sock     string
	ln       net.Listener
	calls    atomic.Int64
	mu       sync.Mutex
	closed   bool
}

func startFakeServer(t *testing.T, rootDir, project, repo string, handler func(conn net.Conn, req map[string]any) (map[string]any, bool)) *fakeServer {
	t.Helper()
	return startFakeServerFeatures(t, rootDir, project, repo, []string{}, handler)
}

// startFakeServerFeatures is startFakeServer whose hello names features.
func startFakeServerFeatures(t *testing.T, rootDir, project, repo string, features []string, handler func(conn net.Conn, req map[string]any) (map[string]any, bool)) *fakeServer {
	t.Helper()
	sockDir, err := os.MkdirTemp("/tmp", "fab-fc-")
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

	srv := &fakeServer{features: features, root: rootDir, sock: sock, ln: ln}
	go srv.serve(ln, handler)
	return srv
}

func (s *fakeServer) serve(ln net.Listener, handler func(conn net.Conn, req map[string]any) (map[string]any, bool)) {
	for {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		go func(c net.Conn) {
			defer c.Close()
			var hello map[string]any
			if err := proto.ReadFrame(c, &hello); err != nil || hello["op"] != "hello" {
				return
			}
			if err := proto.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "features": s.features}); err != nil {
				return
			}
			var req map[string]any
			if err := proto.ReadFrame(c, &req); err != nil {
				return
			}
			s.calls.Add(1)
			reply, send := handler(c, req)
			if send && reply != nil {
				_ = proto.WriteFrame(c, reply)
			}
		}(conn)
	}
}

func artifactBase(t *testing.T) string {
	t.Helper()
	const cushion = int64(2) << 30 // client.artifact_cushion_bytes, the program's own shipped cushion
	var best string
	var bestFree int64
	var made []string
	for _, parent := range []string{os.TempDir(), "/tmp", "/"} {
		var st syscall.Statfs_t
		if err := syscall.Statfs(parent, &st); err != nil {
			continue
		}
		unit := int64(st.Bsize)
		if unit <= 0 {
			continue
		}
		free := int64(st.Bavail) * unit
		dir, err := os.MkdirTemp(parent, "fab-artifacts-")
		if err != nil {
			continue // not writable here: this filesystem will not hold the delivery
		}
		made = append(made, dir)
		if free > bestFree {
			bestFree, best = free, dir
		}
	}
	defer func() {
		for _, dir := range made {
			if dir != best {
				_ = os.RemoveAll(dir)
			}
		}
	}()
	if bestFree <= cushion {
		t.Fatal("no filesystem with room for an artifact delivery was found")
	}
	t.Cleanup(func() { _ = os.RemoveAll(best) })
	return best
}

func initGitBranchRepo(t *testing.T, branch string) (string, string) {
	t.Helper()
	repo := t.TempDir()
	runGit := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-c", "user.name=test", "-c", "user.email=test@example.invalid"}, args...)...)
		cmd.Dir = repo
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-q", "-b", branch)
	if err := os.WriteFile(filepath.Join(repo, "hello.txt"), []byte("hello\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "hello.txt")
	runGit("commit", "-q", "-m", "init")
	tree := runGit("rev-parse", "HEAD^{tree}")
	return repo, tree
}

// Task 13631 RED->GREEN tooth:
//  1. Finished job whose node log lives under a different root prints the log from `job.log`,
//     exits cleanly with the job's exit status, and NEVER fabricates `node:~/fab/logs/<job>`.
//  2. Live job survives a `fabd` restart mid-wait (reconnects like `wait`) and exits cleanly on done.
func TestTailFinishedAltRootAndReconnectExit(t *testing.T) {
	restore := fabd.SetReconnectDraw(func(time.Duration) time.Duration { return time.Millisecond })
	defer restore()

	altRoot := t.TempDir()
	altLog := filepath.Join(altRoot, "alt-node-logs", "job_alt_done.log")
	if err := os.MkdirAll(filepath.Dir(altLog), 0o755); err != nil {
		t.Fatal(err)
	}
	logBody := "line-one-from-alt-root\nline-two-from-alt-root\n"
	if err := os.WriteFile(altLog, []byte(logBody), 0o644); err != nil {
		t.Fatal(err)
	}

	rootDir := filepath.Join(t.TempDir(), "client-root")
	var waitAttempt atomic.Int64
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		jobID, _ := req["job"].(string)
		switch req["op"] {
		case "job.get":
			if jobID == "job_alt_done" {
				return map[string]any{
					"ok": true,
					"job": map[string]any{
						"job_id":    jobID,
						"state":     "SUCCEEDED",
						"terminal":  true,
						"node":      "n001",
						"exit_code": 0,
						"revision":  3,
						"log_path":  altLog,
					},
				}, true
			}
			return map[string]any{
				"ok": true,
				"job": map[string]any{
					"job_id":   jobID,
					"state":    "RUNNING",
					"terminal": false,
					"node":     "n001",
					"revision": 1,
					"log_path": altLog,
				},
			}, true
		case "job.wait":
			n := waitAttempt.Add(1)
			if n == 1 {
				// Simulate mid-wait fabd restart / abrupt drop.
				return nil, false
			}
			return map[string]any{
				"ok": true,
				"job": map[string]any{
					"job_id":    jobID,
					"state":     "SUCCEEDED",
					"terminal":  true,
					"node":      "n001",
					"exit_code": 0,
					"revision":  2,
					"log_path":  altLog,
				},
			}, true
		case "job.log":
			if jobID == "job_alt_done" {
				return map[string]any{
					"ok":       true,
					"text":     base64.StdEncoding.EncodeToString([]byte(logBody)),
					"offset":   0,
					"next":     len(logBody),
					"eof":      true,
					"total":    len(logBody),
					"stored":   len(logBody),
					"log_path": altLog,
				}, true
			}
			full := "before-restart\nafter-restart\n"
			off := int(fabd.NumInt(req["offset"]))
			if waitAttempt.Load() < 2 {
				part := "before-restart\n"
				if off >= len(part) {
					return map[string]any{"ok": true, "text": "", "offset": off, "next": off, "eof": true, "total": len(part), "stored": len(part)}, true
				}
				chunk := part[off:]
				return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(chunk)), "offset": off, "next": len(part), "eof": true, "total": len(part), "stored": len(part)}, true
			}
			if off >= len(full) {
				return map[string]any{"ok": true, "text": "", "offset": off, "next": off, "eof": true, "total": len(full), "stored": len(full)}, true
			}
			chunk := full[off:]
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(chunk)), "offset": off, "next": len(full), "eof": true, "total": len(full), "stored": len(full)}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// 1. Finished job whose log is under an alternate root.
	code, stdout, stderr := captureRun([]string{"tail", "--client-root", rootDir, "job_alt_done"})
	if code != 0 {
		t.Fatalf("tail finished alt-root exit = %d, want 0; stderr=%q", code, stderr)
	}
	if stdout != logBody {
		t.Fatalf("tail stdout = %q, want %q", stdout, logBody)
	}
	if strings.Contains(stderr, "~/fab/logs/") {
		t.Fatalf("tail fabricated nonexistent ~/fab/logs/ path in stderr: %q", stderr)
	}

	// 2. Live job surviving a fabd restart mid-wait and exiting cleanly on terminal state.
	code, stdout, stderr = captureRun([]string{"tail", "--client-root", rootDir, "job_live_restart"})
	if code != 0 {
		t.Fatalf("tail live reconnect exit = %d, want 0; stderr=%q", code, stderr)
	}
	if stdout != "before-restart\nafter-restart\n" {
		t.Fatalf("tail reconnect stdout = %q, want %q", stdout, "before-restart\nafter-restart\n")
	}
	if waitAttempt.Load() < 2 {
		t.Fatalf("expected reconnect after dropped wait, attempts = %d", waitAttempt.Load())
	}
}

// Task 13632 RED->GREEN tooth:
// Two `fab test` jobs with identical branch, repo, and command and DIFFERENT `--input`
// must get DIFFERENT `supersede_key` values (so neither cancels the other), while a second
// job with IDENTICAL `--input` keeps the SAME `supersede_key` (so it still supersedes the first).
func TestTestSupersedeIncludesInputDigest(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/supersede-input-tooth")

	inDir := t.TempDir()
	inA := filepath.Join(inDir, "pin-a.bin")
	inB := filepath.Join(inDir, "pin-b.bin")
	if err := os.WriteFile(inA, []byte("payload-alpha-v1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(inB, []byte("payload-beta-v2\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	var mu sync.Mutex
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "input.have":
			return map[string]any{"ok": true, "manifest": true, "missing": []any{}}, true
		case "job.submit":
			mu.Lock()
			idx := len(submits) + 1
			submits = append(submits, req)
			mu.Unlock()
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_sup_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	runSubmit := func(inPath string) {
		code, _, stderr := captureRun([]string{
			"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
			"--detach", "--quiet", "--input", inPath, "--", "echo", "same-question",
		})
		if code != 0 {
			t.Fatalf("fab test --input %s exit = %d; stderr=%q", inPath, code, stderr)
		}
	}

	runSubmit(inA)
	runSubmit(inB)
	runSubmit(inA)

	if len(submits) != 3 {
		t.Fatalf("recorded submits = %d, want 3", len(submits))
	}
	kA1 := fabd.Str(submits[0]["supersede_key"])
	kB := fabd.Str(submits[1]["supersede_key"])
	kA2 := fabd.Str(submits[2]["supersede_key"])
	dA := fabd.Str(submits[0]["input"])
	dB := fabd.Str(submits[1]["input"])

	if dA == "" || dB == "" || dA == dB {
		t.Fatalf("expected distinct non-empty input digests, got dA=%q dB=%q", dA, dB)
	}
	if kA1 == "" || kB == "" || kA2 == "" {
		t.Fatalf("expected non-empty supersede_key on feature-branch test submits, got kA1=%q kB=%q kA2=%q", kA1, kB, kA2)
	}
	if kA1 == kB {
		t.Fatalf("jobs differing only in --input got identical supersede_key %q (dA=%q, dB=%q)", kA1, dA, dB)
	}
	if kA1 != kA2 {
		t.Fatalf("identical jobs with same --input got different supersede_key: %q vs %q", kA1, kA2)
	}
}

// Task 13634 RED->GREEN tooth:
// A job submitted under root #15 (past the old 8-root routewrap.job_root_bound_max cap)
// is read cleanly by `fab job get <job_id>` via the persistent atomic index (with zero
// polling of unrelated roots) and with `--project <proj>`.
func TestJobGetPastRoot8ViaIndexAndProject(t *testing.T) {
	fabHome := t.TempDir()
	t.Setenv("FAB_HOME", fabHome)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_REPO", "")

	repoDir, tree := initGitBranchRepo(t, "main")

	const totalRoots = 20
	const targetIdx = 15 // 1-indexed root #15, well past the old 8-root cap
	servers := make([]*fakeServer, totalRoots)
	for i := 1; i <= totalRoots; i++ {
		proj := fmt.Sprintf("proj-%02d", i)
		rootDir := filepath.Join(fabHome, proj, "fabd-client")
		isTarget := i == targetIdx
		servers[i-1] = startFakeServer(t, rootDir, proj, "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
			switch req["op"] {
			case "source.check":
				return map[string]any{"ok": true, "held": true, "tree": tree}, true
			case "job.submit":
				return map[string]any{
					"ok":         true,
					"job":        "job_root15_indexed",
					"project_id": proj,
					"state":      "ACCEPTED",
				}, true
			case "job.get":
				jid := fabd.Str(req["job"])
				if isTarget && (jid == "job_root15_indexed" || jid == "job_root15_unindexed") {
					return map[string]any{
						"ok": true,
						"job": map[string]any{
							"job_id":   jid,
							"project":  proj,
							"state":    "SUCCEEDED",
							"terminal": true,
						},
					}, true
				}
				return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}, true
			default:
				return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
			}
		})
	}

	targetRoot := servers[targetIdx-1].root
	code, _, stderr := captureRun([]string{
		"test", "--client-root", targetRoot, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet", "--", "true",
	})
	if code != 0 {
		t.Fatalf("submit under root #15 exit = %d; stderr=%q", code, stderr)
	}

	resetCalls := func() {
		for _, s := range servers {
			s.calls.Store(0)
		}
	}

	// 1. Bare `fab job get <job_id>` (no --client-root, no --project): resolves directly via index!
	resetCalls()
	code, stdout, stderr := captureRun([]string{"job", "get", "job_root15_indexed"})
	if code != 0 {
		t.Fatalf("job get via index exit = %d, want 0; stderr=%q", code, stderr)
	}
	if !strings.Contains(stdout, `"job_id":"job_root15_indexed"`) || !strings.Contains(stdout, `"project":"proj-15"`) {
		t.Fatalf("job get via index stdout = %q", stdout)
	}
	for i, s := range servers {
		if i+1 != targetIdx && s.calls.Load() != 0 {
			t.Fatalf("unrelated root #%d was polled %d times; index must resolve directly without polling", i+1, s.calls.Load())
		}
	}

	// 2. `fab job get --project proj-15 <job_id>` reads cleanly.
	resetCalls()
	code, stdout, stderr = captureRun([]string{"job", "get", "--project", "proj-15", "job_root15_indexed"})
	if code != 0 || !strings.Contains(stdout, `"job_id":"job_root15_indexed"`) {
		t.Fatalf("job get --project proj-15 exit=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 3. `fab job get --project proj-02 <job_id>` narrows to proj-02 and refuses (does not leak proj-15).
	resetCalls()
	code, _, _ = captureRun([]string{"job", "get", "--project", "proj-02", "job_root15_indexed"})
	if code == 0 {
		t.Fatalf("job get --project proj-02 unexpectedly succeeded for proj-15 job")
	}
	if servers[targetIdx-1].calls.Load() != 0 {
		t.Fatalf("--project proj-02 must not query proj-15 root")
	}

	// 4. Unindexed job on root #15 resolved via `--project proj-15` narrows directly to proj-15's root.
	resetCalls()
	code, stdout, stderr = captureRun([]string{"job", "get", "--project", "proj-15", "job_root15_unindexed"})
	if code != 0 || !strings.Contains(stdout, `"job_id":"job_root15_unindexed"`) {
		t.Fatalf("job get --project proj-15 (unindexed) exit=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	for i, s := range servers {
		if i+1 != targetIdx && s.calls.Load() != 0 {
			t.Fatalf("--project proj-15 polled unrelated root #%d (%d calls)", i+1, s.calls.Load())
		}
	}
}

// Task 14790: `fab job show JOB` answers what `fab job get JOB` says, `fab job state JOB` the one word.
func TestJobShowAndState(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "job.get" {
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_14790", "state": "SUCCEEDED"}}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})
	code, stdout, _ := captureRun([]string{"job", "show", "--client-root", rootDir, "job_14790"})
	if code != 0 || !strings.Contains(stdout, `"job_id":"job_14790"`) {
		t.Fatalf("job show exit=%d stdout=%q", code, stdout)
	}
	code, stdout, _ = captureRun([]string{"job", "state", "--client-root", rootDir, "job_14790"})
	if code != 0 || strings.TrimSpace(stdout) != "SUCCEEDED" {
		t.Fatalf("job state exit=%d stdout=%q", code, stdout)
	}
	code, _, stderr := captureRun([]string{"job", "state", "--client-root", rootDir})
	if code == 0 || !strings.Contains(stderr, "name a job") {
		t.Fatalf("job state with no job: code=%d stderr=%q", code, stderr)
	}
	code, stdout, stderr = captureRun([]string{"job", "get", "--client-root", rootDir, "job_14790", "--json"})
	if code != 0 || !strings.Contains(stdout, `"job_id":"job_14790"`) {
		t.Fatalf("job get --json exit=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	// A flag this verb does not take is still refused: the no-op is --json alone.
	code, _, stderr = captureRun([]string{"job", "get", "--client-root", rootDir, "job_14790", "--bogus"})
	if code == 0 || !strings.Contains(stderr, "unknown flag") {
		t.Fatalf("job get --bogus: code=%d stderr=%q", code, stderr)
	}
}

func TestFabTestInputFollowOutsideAndTreeFlags(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/input-tree-parity")

	outsideDir := t.TempDir()
	extPayload := "external-payload-1210\n"
	extPath := filepath.Join(outsideDir, "ext.txt")
	if err := os.WriteFile(extPath, []byte(extPayload), 0o644); err != nil {
		t.Fatal(err)
	}

	inputDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(inputDir, "inside.txt"), []byte("inside\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(extPath, filepath.Join(inputDir, "ext.txt")); err != nil {
		t.Fatal(err)
	}

	plainInputDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(plainInputDir, "plain.txt"), []byte("plain-data\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	var mu sync.Mutex
	var manifests []string
	var blobBytes []string
	var submits []map[string]any
	heldManifests := map[string]bool{}
	heldBlobs := map[string]bool{}
	manifestFiles := map[string][]string{}

	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "input.have":
			sha := fabd.Str(req["sha256"])
			mu.Lock()
			hasM := heldManifests[sha]
			var missing []string
			if hasM {
				for _, d := range manifestFiles[sha] {
					if !heldBlobs[d] {
						missing = append(missing, d)
					}
				}
			}
			mu.Unlock()
			if missing == nil {
				missing = []string{}
			}
			return map[string]any{
				"ok":               true,
				"manifest":         hasM,
				"missing":          missing,
				"chunk_bytes":      16 << 20,
				"blob_ranges":      true,
				"received":         map[string]any{},
				"busy":             []any{},
				"writer_timeout_s": 120,
			}, true
		case "input.manifest":
			sha := fabd.Str(req["sha256"])
			sz := int(fabd.NumInt(req["size"]))
			buf := make([]byte, sz)
			if _, err := io.ReadFull(c, buf); err != nil {
				return map[string]any{"ok": false, "error": "INPUT_REFUSED", "detail": err.Error()}, true
			}
			var doc struct {
				Format  string  `json:"format"`
				Entries [][]any `json:"entries"`
			}
			if err := json.Unmarshal(buf, &doc); err != nil {
				return map[string]any{"ok": false, "error": "INPUT_REFUSED", "detail": err.Error()}, true
			}
			var need []string
			seen := map[string]bool{}
			for _, e := range doc.Entries {
				if len(e) == 5 && fabd.Str(e[1]) == "file" {
					d := fabd.Str(e[3])
					if !seen[d] {
						seen[d] = true
						need = append(need, d)
					}
				}
			}
			mu.Lock()
			manifests = append(manifests, string(buf))
			heldManifests[sha] = true
			manifestFiles[sha] = need
			var missing []string
			for _, d := range need {
				if !heldBlobs[d] {
					missing = append(missing, d)
				}
			}
			mu.Unlock()
			if missing == nil {
				missing = []string{}
			}
			return map[string]any{
				"ok":               true,
				"manifest":         true,
				"missing":          missing,
				"chunk_bytes":      16 << 20,
				"blob_ranges":      true,
				"received":         map[string]any{},
				"busy":             []any{},
				"writer_timeout_s": 120,
			}, true
		case "input.blobs":
			specs, _ := req["blobs"].([]any)
			var total int
			var digests []string
			for _, item := range specs {
				pair, _ := item.([]any)
				if len(pair) == 2 {
					digests = append(digests, fabd.Str(pair[0]))
					total += int(fabd.NumInt(pair[1]))
				}
			}
			buf := make([]byte, total)
			if _, err := io.ReadFull(c, buf); err != nil {
				return map[string]any{"ok": false, "error": "INPUT_INCOMPLETE", "detail": err.Error()}, true
			}
			mu.Lock()
			blobBytes = append(blobBytes, string(buf))
			for _, d := range digests {
				heldBlobs[d] = true
			}
			mu.Unlock()
			return map[string]any{"ok": true, "stored": len(digests), "bytes": total}, true
		case "job.submit":
			mu.Lock()
			idx := len(submits) + 1
			submits = append(submits, req)
			mu.Unlock()
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_input_tree_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// 1. Escaping symlink without --input-follow-outside is refused before submit.
	code, _, stderr := captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--input", inputDir, "--tree", tree, "--", "true",
	})
	if code == 0 || !strings.Contains(stderr, "--input-follow-outside") {
		t.Fatalf("escaping symlink without --input-follow-outside: code=%d stderr=%q", code, stderr)
	}
	if len(submits) != 0 {
		t.Fatalf("escaping symlink submitted %d jobs, want 0", len(submits))
	}

	// A second --input is refused before anything is sent: the first directory was dropped without a word.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--input", inputDir, "--input=" + inputDir, "--input-follow-outside", "--tree", tree, "--", "true",
	})
	if code != 2 || !strings.Contains(stderr, "one --input") || len(submits) != 0 {
		t.Fatalf("a second --input: code=%d submits=%d stderr=%q", code, len(submits), stderr)
	}

	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--input-follow-outside", "--", "true",
	})
	if code == 0 || !strings.Contains(stderr, "--input-follow-outside is about an --input; name one") {
		t.Fatalf("--input-follow-outside without --input: code=%d stderr=%q", code, stderr)
	}

	// 3. --input with --input-follow-outside and matching --tree materializes external file and submits.
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--input", inputDir, "--input-follow-outside", "--tree", tree, "--", "true",
	})
	if code != 0 {
		t.Fatalf("--input-follow-outside exit = %d, want 0; stderr=%q", code, stderr)
	}
	mu.Lock()
	gotManifests := append([]string(nil), manifests...)
	gotBlobs := strings.Join(blobBytes, "")
	gotSubmits := append([]map[string]any(nil), submits...)
	mu.Unlock()
	if len(gotManifests) == 0 || !strings.Contains(gotManifests[0], `["ext.txt","file",`) {
		t.Fatalf("manifest did not materialize external symlink as regular file: %v", gotManifests)
	}
	if !strings.Contains(gotBlobs, extPayload) {
		t.Fatalf("uploaded blobs did not carry external file payload %q; got %q", extPayload, gotBlobs)
	}
	if len(gotSubmits) != 1 || fabd.Str(gotSubmits[0]["tree"]) != tree || len(fabd.Str(gotSubmits[0]["input"])) != 64 {
		t.Fatalf("unexpected submit payload: %+v", gotSubmits)
	}

	// 4. --input=PATH, --tree=SHA, --cores-max=4, and --no-supersede parse cleanly.
	code, _, stderr = captureRun([]string{
		"test", "--client-root=" + rootDir, "--repo=" + repoDir, "--no-snapshot",
		"--detach", "--quiet", "--input=" + plainInputDir, "--tree=" + tree,
		"--cores-max=4", "--no-supersede", "--", "true",
	})
	if code != 0 {
		t.Fatalf("--input=/--tree=/--cores-max=/--no-supersede exit = %d, want 0; stderr=%q", code, stderr)
	}
	mu.Lock()
	lastSubmit := submits[len(submits)-1]
	mu.Unlock()
	if fabd.Str(lastSubmit["tree"]) != tree || len(fabd.Str(lastSubmit["input"])) != 64 {
		t.Fatalf("flag=value submit missing tree/input: %+v", lastSubmit)
	}
	if fabd.NumInt(lastSubmit["threads_max"]) != 4 {
		t.Fatalf("threads_max = %v, want 4", lastSubmit["threads_max"])
	}
	if _, hasSup := lastSubmit["supersede_key"]; hasSup {
		t.Fatalf("--no-supersede still set supersede_key: %v", lastSubmit["supersede_key"])
	}

	// 5. Mismatched --tree refuses before shipping or submitting.
	wrongTree := strings.Repeat("0", 40)
	beforeCount := len(submits)
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--input", plainInputDir, "--tree", wrongTree, "--", "true",
	})
	if code == 0 || !strings.Contains(stderr, "this snapshot's tree is") || !strings.Contains(stderr, wrongTree) {
		t.Fatalf("mismatched --tree: code=%d stderr=%q", code, stderr)
	}
	if len(submits) != beforeCount {
		t.Fatalf("mismatched --tree submitted a job")
	}
}

// captureMerged runs the client with stdout and stderr on one pipe, as a caller that reads 2>&1 sees it (GT's sharded
// gate reads each shard's merged stream).
func captureMerged(args []string) (int, string) {
	origOut, origErr := os.Stdout, os.Stderr
	r, w, _ := os.Pipe()
	os.Stdout, os.Stderr = w, w
	var buf bytes.Buffer
	done := make(chan struct{})
	go func() {
		_, _ = io.Copy(&buf, r)
		close(done)
	}()
	code := run(args)
	_ = w.Close()
	<-done
	_ = r.Close()
	os.Stdout, os.Stderr = origOut, origErr
	return code, buf.String()
}

func TestAttachedTestPrintsTheExitFooterLastAfterArtifacts(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	t.Setenv("FABD_EXIT_UNKNOWN", "")
	os.Unsetenv("FABD_EXIT_UNKNOWN")
	t.Setenv("FAB_MIN_CORE_SPEED", "0.5")
	t.Setenv("FAB_ARTIFACT_DIR", artifactBase(t))
	t.Setenv("FAB_ARTIFACT_TRIES", "1")
	repoDir, tree := initGitBranchRepo(t, "main")
	goodTar := buildArtifactsTar(t, map[string]string{"out/shard.json": "{}\n"}, nil)
	rcpt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_footer", "commit_seq": 1})
	jobs := map[string]map[string]any{
		"job_footer_ok":   {"state": "SUCCEEDED", "node": "n001", "exit_code": 0},
		"job_footer_red":  {"state": "FAILED", "node": "n002", "exit_code": 3},
		"job_footer_lost": {"state": "FAILED", "node": "n001"},
	}
	logs := map[string]string{"job_footer_ok": "shard passed\n", "job_footer_red": "no newline at the end", "job_footer_lost": "cut\n"}
	var mu sync.Mutex
	next := ""
	var submit map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			submit = req
			return map[string]any{"ok": true, "job": next, "project_id": "demo", "state": "ACCEPTED",
				"receipt": string(rcpt), "replayed": false}, true
		case "job.wait":
			id := fabd.Str(req["job"])
			doc := map[string]any{"job_id": id, "terminal": true, "revision": 2}
			for k, v := range jobs[id] {
				doc[k] = v
			}
			return map[string]any{"ok": true, "job": doc}, true
		case "job.log":
			text := logs[fabd.Str(req["job"])]
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(text)), "next": len(text),
				"eof": true, "total": len(text), "stored": len(text)}, true
		case "job.artifacts":
			_ = proto.WriteFrame(c, map[string]any{"ok": true})
			_, _ = c.Write(goodTar)
			return nil, false
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})
	fabTest := func(job string, extra ...string) (int, []string) {
		mu.Lock()
		next = job
		mu.Unlock()
		args := append([]string{"test", "--isolated-home", "--client-root", rootDir, "--repo", repoDir, "--tree", tree,
			"--cores", "4", "--cancel-on-exit"}, extra...)
		code, out := captureMerged(append(args, "--", "bash", "-lc", "true"))
		return code, strings.Split(strings.TrimRight(out, "\n"), "\n")
	}

	// GT's shard shape: artifacts asked, the job SUCCEEDED; the footer is the last line, after "artifacts in".
	code, lines := fabTest("job_footer_ok", "--artifact", "out/shard.json", "--artifact", "out/inventory.json")
	// This client follows the job, so its submit says attached although --cancel-on-exit keeps nothing: killed outright it
	// sends no cancel, and fabd ends the job after its grace (30 min).
	if _, kept := submit["keep_on_loss"]; kept || submit["attached"] != true {
		t.Fatalf("a followed --cancel-on-exit submit: attached=%v keep_on_loss=%v", submit["attached"], submit["keep_on_loss"])
	}
	last := lines[len(lines)-1]
	if last != "fab: exit=0  LOG: n001:fabd/job_footer_ok  id=job_footer_ok" {
		t.Fatalf("exit=%d last line = %q, want the exit footer; output:\n%s", code, last, strings.Join(lines, "\n"))
	}
	if len(lines) < 2 || !strings.HasPrefix(lines[len(lines)-2], "fab: artifacts in ") {
		t.Fatalf("the line before the footer = %q, want the artifact line; output:\n%s", lines[len(lines)-2], strings.Join(lines, "\n"))
	}

	// A red command: its own exit, on a line of its own after a log without its last newline.
	code, lines = fabTest("job_footer_red")
	if code != 3 || lines[len(lines)-1] != "fab: exit=3  LOG: n002:fabd/job_footer_red  id=job_footer_red" ||
		lines[len(lines)-2] != "no newline at the end" {
		t.Fatalf("red: exit=%d output:\n%s", code, strings.Join(lines, "\n"))
	}

	// A record with no exit names none: the reader calls it UNKNOWN, never a pass.
	_, lines = fabTest("job_footer_lost")
	for _, line := range lines {
		if strings.Contains(line, "fab: exit=") {
			t.Fatalf("a job with no exit_code printed %q", line)
		}
	}
}

// lostCallerArgs carries the client's argv into this test binary run again as the client (TestLostCallerClient).
const lostCallerArgs = "FABCLIENT_LOST_CALLER_ARGS"

// TestLostCallerClient is no test of its own: it is the client process TestBoundedClientOutlivesItsCaller signals.
func TestLostCallerClient(t *testing.T) {
	raw := os.Getenv(lostCallerArgs)
	if raw == "" {
		t.Skip("runs only as TestBoundedClientOutlivesItsCaller's child")
	}
	var args []string
	if err := json.Unmarshal([]byte(raw), &args); err != nil {
		t.Fatal(err)
	}
	os.Exit(run(args))
}

// A --cancel-on-exit client whose caller is gone leaves no job waiting for nobody.
func TestBoundedClientOutlivesItsCaller(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	repoDir, tree := initGitBranchRepo(t, "main")
	rcpt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_lost", "commit_seq": 1})
	var mu sync.Mutex
	var submit, cancel map[string]any
	waiting := make(chan struct{})
	var once sync.Once
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			submit = req
			mu.Unlock()
			return map[string]any{"ok": true, "job": "job_lost", "project_id": "demo", "state": "ACCEPTED",
				"receipt": string(rcpt), "replayed": false}, true
		case "job.cancel":
			mu.Lock()
			cancel = req
			mu.Unlock()
			return map[string]any{"ok": true, "state": "CANCELLED"}, true
		case "job.wait":
			once.Do(func() { close(waiting) })
			time.Sleep(50 * time.Millisecond)
			mu.Lock()
			ended := cancel != nil
			mu.Unlock()
			doc := map[string]any{"job_id": "job_lost", "terminal": ended, "revision": 1, "state": "ACCEPTED", "node": nil}
			if ended {
				doc["state"], doc["revision"] = "CANCELLED", 2
			}
			return map[string]any{"ok": true, "job": doc}, true
		case "job.log":
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString(nil), "next": 0,
				"eof": true, "total": 0, "stored": 0}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	args, _ := json.Marshal([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--tree", tree,
		"--cores", "1", "--quiet", "--cancel-on-exit", "--", "true"})
	client := exec.Command(os.Args[0], "-test.run=^TestLostCallerClient$")
	client.Env = append(os.Environ(), lostCallerArgs+"="+string(args))
	callerEnd, clientEnd, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	client.Stderr = clientEnd
	if err := client.Start(); err != nil {
		t.Fatal(err)
	}
	_ = clientEnd.Close()
	ended := make(chan error, 1)
	go func() { ended <- client.Wait() }()
	select {
	case <-waiting:
	case err := <-ended:
		t.Fatalf("the client ended before it followed its job: %v", err)
	case <-time.After(30 * time.Second):
		_ = client.Process.Kill()
		t.Fatal("the client never followed its job")
	}
	_ = callerEnd.Close() // the caller is gone: nobody reads the client's stderr
	if err := client.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	var end error
	select {
	case end = <-ended:
	case <-time.After(30 * time.Second):
		_ = client.Process.Kill()
		t.Fatal("the client did not end after TERM")
	}
	mu.Lock()
	defer mu.Unlock()
	if cancel == nil || fabd.Str(cancel["job"]) != "job_lost" {
		t.Errorf("TERM with stderr's reader gone: the client ended (%v) and sent no job.cancel; its job waits for nobody", end)
	}
	if _, kept := submit["keep_on_loss"]; kept {
		t.Errorf("a --cancel-on-exit submit asked to be kept: %v", submit["keep_on_loss"])
	}
}
