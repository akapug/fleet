package fabd

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestCoresRangeAndMinCoreSpeed(t *testing.T) {
	t.Parallel()
	for word, want := range map[string][2]any{"12:24": {12, "24"}, "8:24": {8, "24"}, "4": {0, "4"}, "": {0, ""}, "3:3": {3, "3"}} {
		least, most, err := CoresRange(word)
		if err != nil || least != want[0] || most != want[1] {
			t.Fatalf("CoresRange(%q) = %d, %q, %v; want %v", word, least, most, err, want)
		}
	}
	for _, bad := range []string{"0:4", "5:4", "a:b", "1:", ":4"} {
		if _, _, err := CoresRange(bad); err == nil {
			t.Fatalf("CoresRange(%q) took a range fabd cannot seat", bad)
		}
	}
	for value, want := range map[string]int64{"0.5": 500, "1": 1000, "0.001": 1, "1.25": 1250, "0.55": 550, "10.1": 10100} {
		if got, err := MinCoreSpeedMilli(value); err != nil || got != want {
			t.Fatalf("MinCoreSpeedMilli(%q) = %d, %v; want %d", value, got, err, want)
		}
	}
	for _, bad := range []string{"0", "0.0", "00.5", ".5", "1.", "1.2345", "-1", "+1", "abc", "", "1e3", "99999999999999999999"} {
		if got, err := MinCoreSpeedMilli(bad); err == nil {
			t.Fatalf("MinCoreSpeedMilli(%q) = %d; computeoptions.py speed refuses it", bad, got)
		}
	}
}

// fakeFabd answers one op a connection, as fabd does: the hello, then serve's reply frame and any raw bytes after it.
func fakeFabd(t *testing.T, serve func(req map[string]any) (map[string]any, []byte)) *Binding {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "fab-fakefabd-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	sock := filepath.Join(dir, "fabd.sock")
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				if _, err := readDoc(conn); err != nil {
					return
				}
				_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
				req, err := readDoc(conn)
				if err != nil {
					return
				}
				reply, raw := serve(req)
				_ = proto.WriteFrame(conn, reply)
				_, _ = conn.Write(raw)
			}(c)
		}
	}()
	tok := "tok"
	return &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
}

// delivery is job.artifacts' stream: the manifest naming each file's digest and the files under tree/.
func delivery(t *testing.T, digests map[string]string, files map[string]string) []byte {
	t.Helper()
	var buf bytes.Buffer
	w := tar.NewWriter(&buf)
	put := func(name string, body []byte) {
		if err := w.WriteHeader(&tar.Header{Name: name, Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg}); err != nil {
			t.Fatal(err)
		}
		if _, err := w.Write(body); err != nil {
			t.Fatal(err)
		}
	}
	manifest, _ := json.Marshal(map[string]any{"files": digests, "failed": map[string]string{}})
	put(".fabd-artifacts.json", manifest)
	for name, body := range files {
		put("tree/"+name, []byte(body))
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func digestOf(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:])
}

// TestFetchArtifactsChecksEachFileAndRetriesADamagedStream: a caller copies a job's files back from
// .fab-artifacts/<job>/, so a damaged copy must never take that name, a damaged stream is fetched again, and a refusal is
// not.
func TestFetchArtifactsChecksEachFileAndRetriesADamagedStream(t *testing.T) {
	const body = "{\"rows\": 3}\n"
	digests := map[string]string{"ledger/verdicts.json": digestOf(body)}
	var mu sync.Mutex
	calls, mode := 0, "damaged-once"
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		mu.Lock()
		defer mu.Unlock()
		if req["op"] != "job.artifacts" || (req["job"] != "job_1" && req["job"] != "job_2") || req["project"] != "p" {
			return map[string]any{"ok": false, "error": "INVALID", "detail": "unexpected request"}, nil
		}
		calls++
		switch {
		case mode == "refused":
			return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}, nil
		case mode == "damaged" || (mode == "damaged-once" && calls == 1):
			return map[string]any{"ok": true}, delivery(t, digests, map[string]string{"ledger/verdicts.json": "cut"})
		}
		return map[string]any{"ok": true}, delivery(t, digests, map[string]string{"ledger/verdicts.json": body})
	})
	t.Setenv("FAB_ARTIFACT_RETRY_S", "0")
	base := filepath.Join(t.TempDir(), ArtifactBase)
	t.Setenv("FAB_ARTIFACT_DIR", base)
	var said []string
	if !FetchArtifacts(b, "p", "job_1", func(s string) { said = append(said, s) }) {
		t.Fatal("a stream damaged once and whole on its retry was not delivered")
	}
	got, err := os.ReadFile(filepath.Join(base, "job_1", "ledger", "verdicts.json"))
	if err != nil || string(got) != body || calls != 2 || !strings.Contains(strings.Join(said, "\n"), "artifacts in ") {
		t.Fatalf("delivered %q (%v) after %d calls, said %q", got, err, calls, said)
	}

	mu.Lock()
	calls, mode = 0, "damaged"
	mu.Unlock()
	t.Setenv("FAB_ARTIFACT_TRIES", "2")
	if FetchArtifacts(b, "p", "job_2", nil) {
		t.Fatal("a stream damaged on every try was called delivered")
	}
	if _, err := os.Stat(filepath.Join(base, "job_2")); !os.IsNotExist(err) || calls != 2 {
		t.Fatalf("a damaged copy took the job's name (%v) or the tries were not 2 (%d)", err, calls)
	}

	mu.Lock()
	calls, mode = 0, "refused"
	mu.Unlock()
	if FetchArtifacts(b, "p", "job_1", nil) || calls != 1 {
		t.Fatalf("a refusal was retried (%d calls) or called delivered", calls)
	}
}

// TestOnlyAnUnpackedDeliveryIsConfirmed: a node may delete output its receiver confirmed, so the client says "received" once,
// after every file stands checked under the job's name, naming the manifest it unpacked, and never for a damaged stream, a cut
// one, one that came with a failed file, or a fabd that did not ask.
func TestOnlyAnUnpackedDeliveryIsConfirmed(t *testing.T) {
	const body = "{\"rows\": 3}\n"
	digests := map[string]string{"out.json": digestOf(body)}
	whole := delivery(t, digests, map[string]string{"out.json": body})
	manifest, _ := json.Marshal(map[string]any{"files": digests, "failed": map[string]string{}})
	for name, c := range map[string]struct {
		reply     map[string]any
		stream    []byte
		delivered bool
		confirms  int
	}{
		"whole":             {map[string]any{"ok": true, "confirm": true}, whole, true, 1},
		"fabd did not ask":  {map[string]any{"ok": true}, whole, true, 0},
		"damaged":           {map[string]any{"ok": true, "confirm": true}, delivery(t, digests, map[string]string{"out.json": "x"}), false, 0},
		"cut in the middle": {map[string]any{"ok": true, "confirm": true}, whole[:700], false, 0},
		"refused":           {map[string]any{"ok": false, "error": "NO_ARTIFACTS", "detail": "none"}, nil, false, 0},
	} {
		t.Run(name, func(t *testing.T) {
			var mu sync.Mutex
			var said []map[string]any
			base := filepath.Join(t.TempDir(), ArtifactBase)
			b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
				if req["op"] == "job.artifacts" {
					return c.reply, c.stream
				}
				if req["op"] == "job.get" {
					return map[string]any{"ok": true, "job": map[string]any{"state": "SUCCEEDED"}}, nil
				}
				if got, err := os.ReadFile(filepath.Join(base, "job_1", "out.json")); err != nil || string(got) != body {
					t.Errorf("confirmed before the delivery stood: %q, %v", got, err)
				}
				mu.Lock()
				said = append(said, req)
				mu.Unlock()
				return map[string]any{"ok": false, "error": "UNAVAILABLE", "detail": "the node is away"}, nil
			})
			t.Setenv("FAB_ARTIFACT_RETRY_S", "0")
			t.Setenv("FAB_ARTIFACT_TRIES", "2")
			t.Setenv("FAB_ARTIFACT_DIR", base)
			if got := FetchArtifacts(b, "p", "job_1", nil); got != c.delivered {
				t.Fatalf("delivered = %v", got)
			}
			mu.Lock()
			defer mu.Unlock()
			if len(said) != c.confirms {
				t.Fatalf("%d confirmations, want %d: %v", len(said), c.confirms, said)
			}
			if c.confirms == 1 && (said[0]["op"] != "job.artifacts_received" || said[0]["project"] != "p" || said[0]["job"] != "job_1" || said[0]["manifest"] != digestOf(string(manifest))) {
				t.Fatalf("confirmed %v", said[0])
			}
		})
	}
}

// TestHoldJobTermCancelsOnlyABoundedCaller: TERM to a --cancel-on-exit client cancels its job under signal-<key> and
// prints the job's log; without it the job is kept and nothing is cancelled (the shipped behaviour).
func TestHoldJobTermCancelsOnlyABoundedCaller(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "session-a")
	var mu sync.Mutex
	var cancels []map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		switch req["op"] {
		case "job.cancel":
			mu.Lock()
			cancels = append(cancels, req)
			mu.Unlock()
			return map[string]any{"ok": true, "state": "CANCEL_REQUESTED"}, nil
		case "job.log":
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("child output\n")),
				"next": 13, "eof": true, "total": 13, "stored": 13}, nil
		}
		return map[string]any{"ok": false, "error": "INVALID", "detail": "unexpected op"}, nil
	})
	for _, bounded := range []bool{true, false} {
		exits := make(chan int, 1)
		var out bytes.Buffer
		h := holdJob(b, "p", "job_1", "k1", &out, bounded, 50*time.Millisecond, func(code int) { exits <- code })
		if err := syscall.Kill(os.Getpid(), syscall.SIGTERM); err != nil {
			t.Fatal(err)
		}
		var code int
		select {
		case code = <-exits:
		case <-time.After(20 * time.Second):
			t.Fatalf("bounded=%v: TERM never ended the hold", bounded)
		}
		mu.Lock()
		got := append([]map[string]any(nil), cancels...)
		cancels = nil
		mu.Unlock()
		if bounded {
			if code != ExitCancelled || len(got) != 1 || got[0]["key"] != "signal-k1" || got[0]["job"] != "job_1" ||
				!strings.Contains(out.String(), "child output") {
				t.Fatalf("bounded TERM: exit %d, cancels %v, log %q", code, got, out.String())
			}
			by, _ := got[0]["by"].(map[string]any)
			if by["seat"] != "seat-a" || by["session"] != "session-a" || !strings.Contains(Str(got[0]["reason"]), "asked to cancel on exit") {
				t.Fatalf("signal cancel missing attribution: %v", got[0])
			}
			continue
		}
		if code != 128+int(syscall.SIGTERM) || len(got) != 0 {
			t.Fatalf("kept TERM: exit %d, cancels %v", code, got)
		}
		h.Release()
	}
}

func TestExtractDataRefusesTwoHopSymlinkEscapeAndBadJobID(t *testing.T) {
	root := t.TempDir()
	into := filepath.Join(root, "sub1", "sub2", "into")
	if err := os.MkdirAll(into, 0o755); err != nil {
		t.Fatal(err)
	}
	tarPath := filepath.Join(root, "escape.tar")
	f, err := os.Create(tarPath)
	if err != nil {
		t.Fatal(err)
	}
	tw := tar.NewWriter(f)
	if err := tw.WriteHeader(&tar.Header{Name: "a/b/sub", Typeflag: tar.TypeSymlink, Linkname: "../.."}); err != nil {
		t.Fatal(err)
	}
	if err := tw.WriteHeader(&tar.Header{Name: "a/b/sub/esc", Typeflag: tar.TypeSymlink, Linkname: "../.."}); err != nil {
		t.Fatal(err)
	}
	body := []byte("outside")
	if err := tw.WriteHeader(&tar.Header{Name: "esc/out.txt", Typeflag: tar.TypeReg, Mode: 0o644, Size: int64(len(body))}); err != nil {
		t.Fatal(err)
	}
	if _, err := tw.Write(body); err != nil {
		t.Fatal(err)
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	if err := extractData(tarPath, into); err == nil {
		t.Fatal("extractData accepted a two-hop symlink tar-slip escape")
	}
	if _, err := os.Stat(filepath.Join(root, "sub1", "out.txt")); err == nil {
		t.Fatal("extractData wrote outside its target directory")
	}

	t.Setenv("FAB_ARTIFACT_DIR", filepath.Join(root, "arts"))
	if FetchArtifacts(&Binding{}, "p", "../escape", nil) {
		t.Fatal("FetchArtifacts accepted a path-traversal jobID")
	}
}

// LaneHead names the branch's own head and the remote's main before the local one; a shared or detached checkout says nothing.
func TestLaneHeadIsWhereTheLaneAndMainStand(t *testing.T) {
	ResetBranchCache()
	repo, _, _, _ := shallowPair(t)
	git := func(args ...string) string {
		out, err := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...).CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	first := git("rev-parse", "HEAD")
	git("checkout", "-q", "-B", "main")
	ResetBranchCache()
	if at := LaneHead(repo, ""); at != nil {
		t.Fatalf("a shared branch said %v", at)
	}
	git("checkout", "-q", "-b", "lane/x")
	git("commit", "-q", "--allow-empty", "-m", "second")
	head := git("rev-parse", "HEAD")
	want := map[string]any{"lane": "lane/x", "head": head, "trunk": first}
	ResetBranchCache()
	if at := LaneHead(repo, ""); !reflect.DeepEqual(at, want) {
		t.Fatalf("%v, want %v", at, want)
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
	for ref, stands := range map[string][2]string{"lane/x": {"lane/x", head}, head: {"lane/x", head}, "lane/y": {"lane/y", first},
		"origin/lane/z": {"lane/z", first}, first: {}, "main": {}, only: {"lane/w", only}, both: {}, none: {}} {
		var wantAt map[string]any
		if stands[0] != "" {
			wantAt = map[string]any{"lane": stands[0], "head": stands[1], "trunk": first}
		}
		serves, err := ServesWords(nil, repo, ref)
		lane, _ := serves["lane"].(string)
		ResetBranchCache()
		if at := LaneHead(repo, ref); err != nil || !reflect.DeepEqual(at, wantAt) || lane != stands[0] {
			t.Errorf("--ref %s: lane_head %v and serves.lane %q (%v), want %v and %q", ref, at, lane, err, wantAt, stands[0])
		}
	}
	git("update-ref", "refs/heads/lane/also", head)
	ResetBranchCache()
	if at := LaneHead(repo, head); at != nil {
		t.Fatalf("two branches at the room's own commit: %v", at)
	}
	git("update-ref", "-d", "refs/heads/lane/also")
	git("update-ref", "refs/remotes/origin/main", head)
	git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/lane/z")
	want["trunk"] = head
	ResetBranchCache()
	if at := LaneHead(repo, ""); !reflect.DeepEqual(at, want) {
		t.Fatalf("%v, want %v", at, want)
	}
	git("checkout", "-q", "--detach")
	ResetBranchCache()
	if at := LaneHead(repo, ""); at != nil {
		t.Fatalf("a detached checkout said %v", at)
	}
}

// The caller of a bounded client may be gone, its end of the client's stderr closed: the client's own word that it cancels
// must not end it by SIGPIPE before the cancel is sent. The client is this test binary run again, bound to the fake fabd.
func TestACancelOutlivesTheReaderOfItsWords(t *testing.T) {
	const at = "FABD_TEST_CANCEL_SOCKET"
	if sock := os.Getenv(at); sock != "" {
		tok := "tok"
		holdJob(&Binding{Socket: sock, Token: &tok}, "p", "job_lost", "key", io.Discard, true, 20*time.Second, os.Exit)
		syscall.Kill(os.Getpid(), syscall.SIGTERM)
		time.Sleep(30 * time.Second)
	}
	cancelled := make(chan struct{}, 1)
	var client *exec.Cmd
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		if req["op"] == "job.cancel" {
			cancelled <- struct{}{}
		}
		return map[string]any{"ok": true, "state": "CANCEL_REQUESTED"}, nil
	})
	reader, stderr, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	reader.Close()
	client = exec.Command(os.Args[0], "-test.run=^TestACancelOutlivesTheReaderOfItsWords$")
	client.Env, client.Stderr = append(os.Environ(), at+"="+b.Socket), stderr
	if err := client.Start(); err != nil {
		t.Fatal(err)
	}
	stderr.Close()
	ended := make(chan error, 1)
	go func() { ended <- client.Wait() }()
	select {
	case <-cancelled:
		client.Process.Kill()
		<-ended
	case end := <-ended:
		t.Fatalf("the client ended (%v) before it sent its cancel; the job waits for nobody", end)
	}
}
