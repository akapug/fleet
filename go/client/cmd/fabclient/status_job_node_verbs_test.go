package fabclient

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func buildArtifactsTar(t *testing.T, files map[string]string, failed map[string]string) []byte {
	t.Helper()
	var buf bytes.Buffer
	tw := tar.NewWriter(&buf)

	manifestFiles := map[string]string{}
	for name, body := range files {
		sum := sha256.Sum256([]byte(body))
		manifestFiles[name] = hex.EncodeToString(sum[:])
	}
	if failed == nil {
		failed = map[string]string{}
	}
	manifestBytes, err := json.Marshal(map[string]any{
		"files":           manifestFiles,
		"failed":          failed,
		"build_host_libc": map[string]any{"status": "known", "identity": "glibc 2.39"},
	})
	if err != nil {
		t.Fatal(err)
	}
	writeEntry := func(name string, data []byte, isDir bool) {
		t.Helper()
		hdr := &tar.Header{
			Name: name,
			Mode: 0o644,
			Size: int64(len(data)),
		}
		if isDir {
			hdr.Typeflag = tar.TypeDir
			hdr.Mode = 0o755
			hdr.Size = 0
		} else {
			hdr.Typeflag = tar.TypeReg
		}
		if err := tw.WriteHeader(hdr); err != nil {
			t.Fatal(err)
		}
		if !isDir {
			if _, err := tw.Write(data); err != nil {
				t.Fatal(err)
			}
		}
	}
	writeEntry(".fabd-artifacts.json", manifestBytes, false)
	writeEntry("tree/", nil, true)
	for name, body := range files {
		writeEntry("tree/"+name, []byte(body), false)
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func TestWave2PlainStatusCLI(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		if req["op"] != "status.read" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
		if jobID := fabd.Str(req["job"]); jobID != "" {
			return map[string]any{
				"ok": true,
				"job": map[string]any{
					"job_id":    jobID,
					"state":     "SUCCEEDED",
					"exit_code": 0,
				},
			}, true
		}
		return map[string]any{
			"ok":    true,
			"now":   1796800000,
			"scope": "all",
			"executors": []any{
				map[string]any{
					"name": "nodes",
					"nodes": []any{
						map[string]any{
							"node": "n001",
							"finished": map[string]any{
								"total":     3,
								"limit":     1,
								"truncated": true,
								"by_exit":   map[string]any{"0": 2, "1": 1},
							},
							"rows": []any{
								map[string]any{"job_id": "job_000000000000000000000001", "exit_code": 0, "state": "SUCCEEDED"},
							},
							"inflight": []any{
								map[string]any{
									"job_id":         "job_000000000000000000000002",
									"state":          "RUNNING",
									"phase":          "exec",
									"submitted_by":   "fleet/neon",
									"age_s":          12,
									"grant":          4,
									"cpu_millicores": 8000,
								},
							},
						},
					},
				},
			},
			"queued": []any{
				map[string]any{
					"seq":            7,
					"job_id":         "job_000000000000000000000003",
					"kind":           "TEST",
					"cpu_millicores": 4000,
					"waited_s":       9,
					"reason":         "pool busy",
					"submitted_by":   "fleet/neon",
				},
			},
		}, true
	})

	// 1. Plain `fab status` renders nodes, finished rollup, inflight, and queue.
	code, stdout, stderr := captureRun([]string{"status", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("plain status: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	for _, want := range []string{
		"== n001 ==",
		"finished: 3 runs (exit=0:2, exit=1:1), --history for every row",
		"job_000000000000000000000001 exit=0",
		"IN FLIGHT (priority / phase / reason):",
		"job_000000000000000000000002 exec",
		"4/8 cores",
		"QUEUED",
		"job_000000000000000000000003 TEST 4 cores waited 9s",
	} {
		if !strings.Contains(stdout, want) {
			t.Fatalf("plain status output lacks %q:\n%s", want, stdout)
		}
	}

	// 2. `fab status --json --limit 0 --live --project sample` sends exact status.read fields and emits JSON object.
	code, stdout, stderr = captureRun([]string{"status", "--json", "--limit", "0", "--live", "--project", "sample", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("status --json: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	var doc map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &doc); err != nil {
		t.Fatalf("status --json invalid JSON: %v (%q)", err, stdout)
	}
	if fabd.NumInt(doc["v"]) != 1 || fabd.Str(doc["scope"]) != "all" {
		t.Fatalf("status --json doc = %#v", doc)
	}
	mu.Lock()
	last := reqs[len(reqs)-1]
	mu.Unlock()
	if last["project"] != "sample" || last["live"] != true || last["history"] != false {
		t.Fatalf("status --json req = %#v", last)
	}
	if lim, ok := fabd.NumIntOK(last["limit"]); !ok || lim != 0 {
		t.Fatalf("status --limit 0 sent limit=%v (ok=%v)", last["limit"], ok)
	}

	// 3. Bare `--limit` sends limit="default", and `--history` sends history=true.
	code, _, stderr = captureRun([]string{"status", "--limit", "--json", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("status bare --limit: code=%d stderr=%q", code, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["limit"] != "default" {
		t.Fatalf("bare --limit sent limit=%#v, want default", last["limit"])
	}

	code, _, stderr = captureRun([]string{"status", "--history", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("status --history: code=%d stderr=%q", code, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["history"] != true {
		t.Fatalf("--history sent history=%#v, want true", last["history"])
	}

	// 4. Single-job machine read via `HOST JOB` and `--job J`.
	code, stdout, stderr = captureRun([]string{"status", "--client-root", rootDir, "n001", "job_0123456789abcdef01234567"})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "job_0123456789abcdef01234567 exit=0" {
		t.Fatalf("status HOST JOB: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["host"] != "n001" || last["job"] != "job_0123456789abcdef01234567" {
		t.Fatalf("status HOST JOB req = %#v", last)
	}

	code, stdout, stderr = captureRun([]string{"status", "--client-root", rootDir, "--job", "job_fedcba9876543210fedcba98"})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "job_fedcba9876543210fedcba98 exit=0" {
		t.Fatalf("status --job: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 5. Bad flag combinations refuse before contacting fabd.
	mu.Lock()
	before := len(reqs)
	mu.Unlock()
	for _, bad := range [][]string{
		{"status", "--history", "--limit", "5", "--client-root", rootDir},
		{"status", "--limit", "-1", "--client-root", rootDir},
		{"status", "--limit", "many", "--client-root", rootDir},
	} {
		c, _, errOut := captureRun(bad)
		if c == 0 || errOut == "" {
			t.Fatalf("bad status %v: code=%d stderr=%q", bad, c, errOut)
		}
	}
	mu.Lock()
	after := len(reqs)
	mu.Unlock()
	if after != before {
		t.Fatalf("bad status flags reached fabd (%d extra RPCs)", after-before)
	}
}

func TestWave2JobTopAndArtifactsCLI(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	artDir := artifactBase(t)
	t.Setenv("FAB_ARTIFACT_DIR", artDir)
	t.Setenv("FAB_ARTIFACT_TRIES", "1")

	goodTar := buildArtifactsTar(t, map[string]string{"out.txt": "artifact-body-wave2\n"}, nil)
	failedTar := buildArtifactsTar(t, map[string]string{}, map[string]string{"missing.bin": "not produced"})

	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var lastTop map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "job.top":
			mu.Lock()
			lastTop = req
			mu.Unlock()
			return map[string]any{
				"ok":   true,
				"top":  map[string]any{"cores_used": 3.5, "host": "n001"},
				"text": "cores_used=3.5 host=n001\n",
			}, true
		case "job.artifacts":
			_ = proto.WriteFrame(c, map[string]any{"ok": true})
			if fabd.Str(req["job"]) == "job_art_missing" {
				_, _ = c.Write(failedTar)
			} else {
				_, _ = c.Write(goodTar)
			}
			return nil, false
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// 1. `fab job top` plain text and `--json`.
	code, stdout, stderr := captureRun([]string{"job", "top", "--project", "sample", "--client-root", rootDir, "job_top_1"})
	if code != 0 || stderr != "" || stdout != "cores_used=3.5 host=n001\n" {
		t.Fatalf("job top text: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	gotTop := lastTop
	mu.Unlock()
	if gotTop["op"] != "job.top" || gotTop["project"] != "sample" || gotTop["job"] != "job_top_1" {
		t.Fatalf("job.top req = %#v", gotTop)
	}

	code, stdout, stderr = captureRun([]string{"job", "top", "--json", "--client-root", rootDir, "job_top_1"})
	if code != 0 || stderr != "" {
		t.Fatalf("job top --json: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	var topDoc map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &topDoc); err != nil || topDoc["host"] != "n001" {
		t.Fatalf("job top --json stdout = %q (err=%v)", stdout, err)
	}

	// 2. `fab job artifacts JOB` fetches tar, extracts tree, and prints `fab: artifacts in <dest>`.
	code, _, stderr = captureRun([]string{"job", "artifacts", "--client-root", rootDir, "job_art_ok"})
	wantDest := filepath.Join(artDir, "job_art_ok")
	if code != 0 || !strings.Contains(stderr, "fab: artifacts in "+wantDest) {
		t.Fatalf("job artifacts ok: code=%d stderr=%q want dest %q", code, stderr, wantDest)
	}
	raw, err := os.ReadFile(filepath.Join(wantDest, "out.txt"))
	if err != nil || string(raw) != "artifact-body-wave2\n" {
		t.Fatalf("extracted artifact out.txt = (%q, %v)", string(raw), err)
	}

	// 3. Top-level `fab artifacts HOST JOB` alias works identically.
	code, _, stderr = captureRun([]string{"artifacts", "--client-root", rootDir, "n001", "job_art_alias"})
	wantAliasDest := filepath.Join(artDir, "job_art_alias")
	if code != 0 || !strings.Contains(stderr, "fab: artifacts in "+wantAliasDest) {
		t.Fatalf("artifacts alias: code=%d stderr=%q", code, stderr)
	}

	// 4. Missing artifact exits with fabd.ExitArtifact (97).
	code, _, stderr = captureRun([]string{"job", "artifacts", "--client-root", rootDir, "job_art_missing"})
	if code != fabd.ExitArtifact {
		t.Fatalf("job artifacts missing: code=%d want %d; stderr=%q", code, fabd.ExitArtifact, stderr)
	}
}

func TestWave2BookCLI(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	moment := int64(1796800000)
	until := moment + 3*3600 + 33*60

	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		switch req["op"] {
		case "node.holds":
			if req["ended"] == true {
				return map[string]any{
					"ok": true,
					"ended": []any{
						map[string]any{
							"node":      "n001",
							"ended_at":  moment,
							"book_id":   "b1796800000-12ab34",
							"holder":    "alice",
							"by":        "ops",
							"why":       "done",
							"rule_says": "holder_ended",
							"notice":    "sent",
						},
					},
					"read_at": moment,
				}, true
			}
			return map[string]any{
				"ok":      true,
				"read_at": moment,
				"holds": []any{
					map[string]any{
						"node":   "n002",
						"until":  until,
						"reason": "game-mode: gaming",
					},
					map[string]any{
						"node":   "n001",
						"until":  until,
						"reason": "book: cards=b70-0 eval",
						"book": map[string]any{
							"id":      "b1796800000-12ab34",
							"state":   "ACTIVE",
							"holder":  "demo-local-claude",
							"prio":    0,
							"cores":   2,
							"mem_gb":  16,
							"started": 1796800010,
							"purpose": "cards=b70-0 eval",
						},
					},
				},
				"displaced": []any{},
				"planned": []any{map[string]any{"host": "n003", "until": until, "book": map[string]any{
					"id": "b1796800000-99ab34", "holder": "seat-one", "at": 1796800000, "purpose": "cards=c1 voices"}}},
			}, true
		case "node.book":
			return map[string]any{
				"ok":    true,
				"node":  req["node"],
				"host":  req["host"],
				"until": until,
				"book": map[string]any{
					"id":      "b1796800000-12ab34",
					"state":   "ACTIVE",
					"holder":  "alice",
					"prio":    req["prio"],
					"cores":   req["cores"],
					"mem_gb":  req["mem_gb"],
					"purpose": req["purpose"],
				},
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	bookLineRe := regexp.MustCompile(`^BOOKED (\S+)\s+(\S+)\s+holder=(\S+) until .*?\(in (\d+)h(\d+)m\) prio=\S+ book=(\S+)` +
		`( cores=\d+)?( mem=\d+GB)?( started)?( yielded)?(?:  purpose: (.*))?$`)

	// 1. `fab book list` matches the BOOK_LINE parser and ignores plain maint holds.
	code, stdout, stderr := captureRun([]string{"book", "list", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("book list: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	line, planned, _ := strings.Cut(strings.TrimSpace(stdout), "\n")
	if !strings.HasPrefix(planned, "PLANNED n003 cards=c1  ") || !strings.Contains(planned, "holder=seat-one book=b1796800000-99ab34") {
		t.Fatalf("book list planned line = %q", planned)
	}
	if !bookLineRe.MatchString(line) || strings.Contains(stdout, "n002") {
		t.Fatalf("book list stdout = %q, did not match BOOK_LINE or leaked non-book hold", stdout)
	}

	// 2. `fab book list --hosts` and `fab book list --ended --hours 12`.
	code, stdout, stderr = captureRun([]string{"book", "list", "--hosts", "--client-root", rootDir})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "n001" {
		t.Fatalf("book list --hosts: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	code, stdout, stderr = captureRun([]string{"book", "list", "--ended", "--hours", "12", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "ENDED n001") || !strings.Contains(stdout, "book=b1796800000-12ab34") {
		t.Fatalf("book list --ended: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 3. `fab book HOST --hours ...` (set).
	code, stdout, stderr = captureRun([]string{
		"book", "n001", "--hours", "4", "--cores", "2", "--mem-gb", "16", "--prio", "1",
		"--purpose", "cards=b70-0 eval", "--holder", "alice", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "fab book: n001 booked for alice, 4h at prio 1") ||
		strings.Contains(stdout, "yields to") {
		t.Fatalf("book set: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last := reqs[len(reqs)-1]
	mu.Unlock()
	if last["op"] != "node.book" || last["action"] != "set" || last["node"] != "n001" || last["host"] != "n001" ||
		fabd.NumInt(last["hours"]) != 4 || fabd.NumInt(last["cores"]) != 2 || fabd.NumInt(last["mem_gb"]) != 16 ||
		last["purpose"] != "cards=b70-0 eval" || last["holder"] != "alice" {
		t.Fatalf("book set req = %#v", last)
	}

	// Whole-node `fab book HOST --hours ...` reports hold-without-work release, not retired land-stall yield.
	code, stdout, stderr = captureRun([]string{
		"book", "n001", "--hours", "4", "--prio", "1",
		"--purpose", "whole node", "--holder", "alice", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || strings.Contains(stdout, "yields to") ||
		!strings.Contains(stdout, "fab lends none of it, idle or not") {
		t.Fatalf("whole-node book set: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 4. `yield`, `end`, `started`, `touch`, `purpose`.
	code, stdout, stderr = captureRun([]string{"book", "n001", "yield", "--id", "b1796800000-12ab34", "--why", "land wait", "--by", "bot", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "gave its cores back") {
		t.Fatalf("book yield: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["action"] != "yield" || last["id"] != "b1796800000-12ab34" || last["why"] != "land wait" || last["by"] != "bot" {
		t.Fatalf("book yield req = %#v", last)
	}

	code, stdout, stderr = captureRun([]string{"book", "n001", "end", "--id", "b1796800000-12ab34", "--force", "--why", "done", "--by", "ops", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "ended; n001 takes new placement again") {
		t.Fatalf("book end: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["action"] != "end" || last["force"] != true || last["id"] != "b1796800000-12ab34" {
		t.Fatalf("book end req = %#v", last)
	}

	code, stdout, stderr = captureRun([]string{"book", "n001", "started", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "marked started") ||
		strings.Contains(stdout, "yields to") || !strings.Contains(stdout, "hold without work") {
		t.Fatalf("book started: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	code, stdout, stderr = captureRun([]string{"book", "n001", "touch", "--why", "nc refill", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "n001 touched") {
		t.Fatalf("book touch: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	code, stdout, stderr = captureRun([]string{"book", "n001", "purpose", "--id", "b1796800000-12ab34", "cards=b70-1", "updated", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "purpose updated: cards=b70-1 updated") {
		t.Fatalf("book purpose: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["action"] != "purpose" || last["id"] != "b1796800000-12ab34" || last["purpose"] != "cards=b70-1 updated" {
		t.Fatalf("book purpose req = %#v", last)
	}
}

func TestBookStartedOnLentBookingSaysWhatBecameOfJobs(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "node.book" || req["action"] != "started" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
		id := fabd.Str(req["id"])
		reply := map[string]any{
			"ok": true, "node": "n001", "host": "n001", "until": 1798638000,
			"book": map[string]any{"id": id, "state": "ACTIVE", "holder": "alice", "cores": 8, "started": 1798623000},
		}
		switch id {
		case "b-lent-jobs":
			reply["lent_back"] = []any{
				map[string]any{"job": "job_aaa", "cores": 8},
				map[string]any{"job": "job_bbb", "cores": 4},
			}
		case "b-lent-none":
			reply["lent_back"] = []any{}
		}
		return reply, true
	})

	code, stdout, stderr := captureRun([]string{"book", "n001", "started", "--id", "b-lent-jobs", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("book started lent: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "marked started") || !strings.Contains(stdout, "job_aaa") || !strings.Contains(stdout, "job_bbb") ||
		!strings.Contains(stdout, "no new job takes them") || strings.Contains(stdout, "hold without work") {
		t.Fatalf("book started on a lent booking with jobs: %q", stdout)
	}

	code, stdout, stderr = captureRun([]string{"book", "n001", "started", "--id", "b-lent-none", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("book started lent-empty: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "no job stood on them") || !strings.Contains(stdout, "no new job takes them") {
		t.Fatalf("book started on a lent booking with none: %q", stdout)
	}

	code, stdout, stderr = captureRun([]string{"book", "n001", "started", "--id", "b-plain", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("book started plain: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	if !strings.Contains(stdout, "hold without work") || strings.Contains(stdout, "lent") {
		t.Fatalf("book started on an unyielded booking keeps its line: %q", stdout)
	}
}

func TestWave2MaintCLI(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	moment := int64(1796800000)
	until := moment + 2*3600 + 15*60

	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		switch req["op"] {
		case "node.holds":
			return map[string]any{
				"ok":      true,
				"read_at": moment,
				"holds": []any{
					map[string]any{"node": "n002", "until": until, "reason": "game-mode: gaming"},
					map[string]any{"host": "n003", "expires_ms": until * 1000, "reason": "kernel upgrade"},
					map[string]any{"node": "drain", "until": nil, "reason": "repair"},
					map[string]any{"node": "marker", "until": 253_402_300_799},
					map[string]any{"host": "legacy", "expires_ms": nil},
					map[string]any{"node": "missing"},
					map[string]any{"node": "bad", "until": "oops"},
				},
			}, true
		case "admin.node.hold":
			if fabd.Str(req["if_reason_prefix"]) == "wrong-prefix:" {
				return map[string]any{"ok": false, "error": "HOLD_NOT_YOURS", "detail": "hold belongs to another reason"}, true
			}
			return map[string]any{"ok": true, "host": req["host"], "until": until}, true
		case "node.maintenance":
			return map[string]any{"ok": true, "node": req["node"], "action": req["action"], "held": false}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	maintLineRe := regexp.MustCompile(`^MAINT (\S+)\s+expires in \S+\s+reason: (.*)$`)

	code, stdout, stderr := captureRun([]string{"maint", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("maint list: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	lines := strings.Split(strings.TrimSpace(stdout), "\n")
	want := []string{"2h15m", "2h15m", "indefinite", "indefinite", "indefinite", "unknown", "unknown"}
	if len(lines) != len(want) {
		t.Fatalf("maint list lines = %d (%q), want %d", len(lines), stdout, len(want))
	}
	for i, l := range lines {
		if !strings.Contains(l, "expires in "+want[i]+"  reason:") {
			t.Errorf("maint line %q: want expiry %s", l, want[i])
		}
		if !maintLineRe.MatchString(l) {
			t.Fatalf("maint line %q did not match maint_reasons regex", l)
		}
	}
	if !strings.Contains(lines[0], "n002") || !strings.Contains(lines[0], "game-mode: gaming") ||
		!strings.Contains(lines[1], "n003") || !strings.Contains(lines[1], "kernel upgrade") {
		t.Fatalf("maint lines unexpected: %#v", lines)
	}

	// 2. `fab maint HOST [set] HOURS REASON --if-reason-prefix P`.
	code, stdout, stderr = captureRun([]string{
		"maint", "n002", "set", "4", "game-mode:", "gaming", "--if-reason-prefix", "game-mode:", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "maintenance set: n002 for 4h") ||
		strings.Contains(stdout, "yields to") || !strings.Contains(stdout, "mark the start when its run begins: fab maint started n002") {
		t.Fatalf("maint set: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last := reqs[len(reqs)-1]
	mu.Unlock()
	if last["op"] != "admin.node.hold" || last["node"] != "n002" || last["host"] != "n002" ||
		fabd.NumInt(last["hours"]) != 4 || last["reason"] != "game-mode: gaming" || last["if_reason_prefix"] != "game-mode:" {
		t.Fatalf("maint set req = %#v", last)
	}

	// 3. `clear` (both `HOST clear` and `clear HOST`) and `HOLD_NOT_YOURS` -> exit 3.
	code, stdout, stderr = captureRun([]string{"maint", "n002", "clear", "--if-reason-prefix", "game-mode:", "--client-root", rootDir})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "maintenance cleared for n002" {
		t.Fatalf("maint clear: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["op"] != "admin.node.hold" || last["release"] != true || fabd.NumInt(last["hours"]) != 0 || last["if_reason_prefix"] != "game-mode:" {
		t.Fatalf("maint clear req = %#v", last)
	}

	code, _, stderr = captureRun([]string{"maint", "clear", "n002", "--if-reason-prefix", "wrong-prefix:", "--client-root", rootDir})
	if code != 3 || !strings.Contains(stderr, "unchanged") {
		t.Fatalf("maint HOLD_NOT_YOURS: code=%d want 3; stderr=%q", code, stderr)
	}

	// 4. `started|ask|share|deny|sync`.
	for _, tc := range []struct {
		args   []string
		action string
		target string
		hours  int64
	}{
		{[]string{"maint", "started", "n001", "--client-root", rootDir}, "started", "", 0},
		{[]string{"maint", "ask", "n001", "--client-root", rootDir}, "ask", "", 0},
		{[]string{"maint", "share", "n001", "seat-b", "2", "--client-root", rootDir}, "share", "seat-b", 2},
		{[]string{"maint", "deny", "n001", "seat-b", "--client-root", rootDir}, "deny", "seat-b", 0},
		{[]string{"maint", "sync", "n001", "--client-root", rootDir}, "sync", "", 0},
	} {
		c, out, errOut := captureRun(tc.args)
		if c != 0 || errOut != "" || !strings.Contains(out, `"action":"`+tc.action+`"`) {
			t.Fatalf("maint %s: code=%d out=%q err=%q", tc.action, c, out, errOut)
		}
		mu.Lock()
		got := reqs[len(reqs)-1]
		mu.Unlock()
		if got["op"] != "node.maintenance" || got["action"] != tc.action || got["node"] != "n001" ||
			fabd.Str(got["target"]) != tc.target || fabd.NumInt(got["hours"]) != tc.hours {
			t.Fatalf("maint %s req = %#v", tc.action, got)
		}
	}

	mu.Lock()
	before := len(reqs)
	mu.Unlock()
	for _, tc := range []struct {
		args string
		want int
		says string
	}{
		{"n 0.5 window", 2, "HOURS must be a positive integer"},
		{"n set 0.5 window", 2, "HOURS must be a positive integer"},
		{"n 1.5", 2, "HOURS must be a positive integer"},
		{"n -1 window", 2, "HOURS must be a positive integer"},
		{"n", 1, "usage: fab maint"},
		{"n set", 1, "usage: fab maint"},
		{"clear", 1, "usage: fab maint"},
		{"n clear extra", 1, "usage: fab maint"},
		{"n --hours 1", 1, "unknown flag --hours"},
		{"n 1 book: mine", 1, "a booking's; fab book"},
		{"--if-reason-prefix p", 1, "requires a set or clear"},
		{"share n seat 0.5", 1, "usage"},
	} {
		code, _, stderr = captureRun(append([]string{"maint", "--client-root", rootDir}, strings.Fields(tc.args)...))
		if code != tc.want || !strings.Contains(stderr, tc.says) {
			t.Fatalf("maint %s: code=%d stderr=%q, want %d naming %q", tc.args, code, stderr, tc.want, tc.says)
		}
	}
	mu.Lock()
	defer mu.Unlock()
	if len(reqs) != before {
		t.Fatalf("a refused maint asked fabd: %v", reqs[before:])
	}
}

func TestJobCancelCarriesCallerAttributionAndReason(t *testing.T) {
	root := filepath.Join(t.TempDir(), "client-root")
	seen := make(chan map[string]any, 1)
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "job.cancel" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
		seen <- req
		return map[string]any{"ok": true, "state": "CANCEL_REQUESTED", "whose": "job job_attr is another's"}, true
	})
	cancel := func(flags ...string) map[string]any {
		t.Helper()
		code, out, err := captureRouted(append([]string{"job", "cancel", "job_attr", "--client-root", root}, flags...))
		if code != 0 || strings.TrimSpace(out) != "CANCEL_REQUESTED" || !strings.Contains(err, "job job_attr is another's") {
			t.Fatalf("cancel %v: code=%d out=%q err=%q", flags, code, out, err)
		}
		return <-seen
	}
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "session-a")
	for _, req := range []map[string]any{cancel("--reason", "stop now"), cancel("--generation", "job_attr", "--reason", "stop now")} {
		by, _ := req["by"].(map[string]any)
		if by["seat"] != "seat-a" || by["session"] != "session-a" || req["reason"] != "stop now" {
			t.Fatalf("cancel missing caller or reason: %#v", req)
		}
	}
	if req := cancel("--generation", "job_attr"); req["generation"] != "job_attr" || req["reason"] != nil || req["by"] == nil {
		t.Fatalf("cancel changed generation or invented reason: %#v", req)
	}
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	if req := cancel(); req["by"] != nil || req["reason"] != nil {
		t.Fatalf("cancel invented caller or reason: %#v", req)
	}
}

func TestWave2KillAndGCCLI(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		switch req["op"] {
		case "job.cancel":
			return map[string]any{"ok": true, "state": "CANCEL_REQUESTED"}, true
		case "node.gc":
			ec := 0
			if fabd.Str(req["host"]) == "flaky" {
				ec = 4
			}
			return map[string]any{"ok": true, "report": "== fab gc ==\nfreed 42B\n", "exit_code": ec}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	// 1. `fab kill JOB_ID` and `fab kill HOST JOB_ID`.
	code, stdout, stderr := captureRun([]string{"kill", "--client-root", rootDir, "job_kill_1"})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "CANCEL_REQUESTED" {
		t.Fatalf("kill JOB: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	code, _, stderr = captureRun([]string{"kill", "--client-root", rootDir, "--reason", "stop now", "n001", "job_kill_2"})
	if code == 0 || !strings.Contains(stderr, "--reason") {
		t.Fatalf("kill HOST JOB --reason: code=%d stderr=%q, want a refusal naming --reason", code, stderr)
	}
	mu.Lock()
	if len(reqs) != 1 {
		t.Fatalf("kill HOST JOB --reason sent %d calls, want none", len(reqs))
	}
	mu.Unlock()
	code, stdout, stderr = captureRun([]string{"kill", "--client-root", rootDir, "n001", "job_kill_2"})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "CANCEL_REQUESTED" {
		t.Fatalf("kill HOST JOB: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last := reqs[len(reqs)-1]
	mu.Unlock()
	if last["op"] != "job.cancel" || last["job"] != "job_kill_2" || last["reason"] != nil {
		t.Fatalf("kill HOST JOB req = %#v", last)
	}

	// 2. `fab gc HOST [DAYS]` with `FAB_GC_DRY=1`.
	t.Setenv("FAB_GC_DRY", "1")
	code, stdout, stderr = captureRun([]string{"gc", "--client-root", rootDir, "n003", "7", "--own-connection"})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "freed 42B") {
		t.Fatalf("gc dry: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	last = reqs[len(reqs)-1]
	mu.Unlock()
	if last["op"] != "node.gc" || last["host"] != "n003" || last["node"] != "n003" ||
		last["dry"] != true || fabd.NumInt(last["days"]) != 7 || last["own_connection"] != nil {
		t.Fatalf("gc dry req = %#v", last)
	}

	// 3. `fab gc` propagates server exit_code and refuses bad days.
	t.Setenv("FAB_GC_DRY", "")
	code, stdout, stderr = captureRun([]string{"gc", "--client-root", rootDir, "flaky"})
	if code != 4 || !strings.Contains(stdout, "== fab gc ==") {
		t.Fatalf("gc exit_code: code=%d want 4; stdout=%q stderr=%q", code, stdout, stderr)
	}
	code, _, stderr = captureRun([]string{"gc", "--client-root", rootDir, "n003", "-2"})
	if code == 0 || stderr == "" {
		t.Fatalf("gc negative days: code=%d stderr=%q", code, stderr)
	}
}

func TestWave2NodesHumanTableAndJSON(t *testing.T) {
	const availableBytes int64 = (64 << 30) + (1 << 29) + 1
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "node.list" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
		return map[string]any{
			"ok": true,
			"nodes": []any{
				map[string]any{
					"node":                   "n001",
					"up":                     true,
					"threads":                32,
					"load":                   1.5,
					"memory_available_bytes": availableBytes,
					"disk_free_mb":           204800,
					"scratch_free_mb":        102400,
					"hot":                    map[string]any{"mount": "/work", "state": "ok"},
					"jobs":                   2,
					"hold":                   map[string]any{"reason": "book: eval"},
					"roles":                  []any{"build", "gpu"},
					"browsers":               []any{"chromium-1234"},
					"capabilities":           map[string]any{"sandbox": []any{"bwrap"}},
					"volumes": []any{
						map[string]any{"name": "models", "mode": "ro", "path": "/mnt/models", "state": "ok"},
					},
				},
				map[string]any{
					"node":                   "n002",
					"up":                     false,
					"probe_state":            "LATE",
					"probe_pending_reason":   "probe running",
					"stale_s":                45,
					"jobs":                   0,
					"memory_available_bytes": nil,
					"mem_free_mb":            8192,
				},
				map[string]any{"node": "n003", "up": true, "memory_available_bytes": 0, "mem_free_mb": 8192, "capabilities": map[string]any{"sandbox": []any{}}},
				map[string]any{"node": "n004", "up": true, "mem_free_mb": 8192},
			},
		}, true
	})

	// 1. Plain `fab nodes` renders the human table.
	code, stdout, stderr := captureRun([]string{"nodes", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("plain nodes: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	if strings.HasPrefix(strings.TrimSpace(stdout), "[") {
		t.Fatalf("plain nodes emitted JSON instead of human table:\n%s", stdout)
	}
	for _, want := range []string{
		"NODE", "UP", "THREADS", "LOAD", "MEM-GB", "DISK-GB", "HOT-ON", "TMP-GB", "JOBS", "HOLD", "ROLES",
		"n001", "yes", "32", "200", "/work", "100", "HELD(book: eval)", "build,gpu",
		"n001 browsers: chromium-1234",
		"n001 volumes: models ro /mnt/models",
		"n002", "LATE", "probe running; last observation age=45s",
		"n003 lays no shared folder",
	} {
		if !strings.Contains(stdout, want) {
			t.Fatalf("plain nodes output lacks %q:\n%s", want, stdout)
		}
	}
	if strings.Count(stdout, "lays no shared folder") != 1 {
		t.Fatalf("only the node that read none says it:\n%s", stdout)
	}
	wantMem := map[string]string{"n001": "65", "n002": "-", "n003": "-", "n004": "8"}
	for _, line := range strings.Split(stdout, "\n") {
		cells := strings.Fields(line)
		if len(cells) < 5 || strings.HasPrefix(line, " ") {
			continue
		}
		if want, ok := wantMem[cells[0]]; ok {
			if cells[4] != want {
				t.Errorf("%s MEM-GB = %s, want %s", cells[0], cells[4], want)
			}
			delete(wantMem, cells[0])
		}
	}
	if len(wantMem) != 0 {
		t.Fatalf("plain nodes output missing rows %v:\n%s", wantMem, stdout)
	}

	// 2. `fab nodes --json` still emits a JSON array and does not add a legacy alias.
	code, stdout, stderr = captureRun([]string{"nodes", "--json", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("nodes --json: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	var arr []map[string]json.RawMessage
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &arr); err != nil || len(arr) != 4 {
		t.Fatalf("nodes --json = %q (err=%v)", stdout, err)
	}
	if string(arr[0]["memory_available_bytes"]) != fmt.Sprint(availableBytes) || arr[0]["mem_free_mb"] != nil {
		t.Fatalf("nodes --json did not preserve the exact byte field without a legacy alias: %s", stdout)
	}
}

func TestWave2ComputeRouteMaintGCBookKill(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FAB_HOME", "")
	t.Setenv("MELD_HOME", "")
	t.Setenv("HOME", home)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_REPO", "")

	checkout, _ := initGitBranchRepo(t, "main")
	outside := t.TempDir()

	jobID := "job_aabbccddeeff001122334455"
	own := filepath.Join(home, "proj", "fabd-client")
	startFakeServer(t, own, "proj", "proj", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "job.get" && req["job"] == jobID {
			return map[string]any{"ok": true, "job": map[string]any{"job_id": jobID, "state": "RUNNING"}}, true
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "no such job"}, true
	})

	registry, _ := json.Marshal(map[string]any{
		"projects": map[string]any{
			"proj": map[string]any{"name": "proj", "path": checkout, "kind": "git"},
		},
	})
	writeStubFile(t, filepath.Join(home, "_global", "registry.json"), string(registry))

	origWD, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chdir(origWD) })

	if err := os.Chdir(checkout); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"maint"},
		{"maint", "n002", "2", "reason"},
		{"gc", "n003", "7"},
		{"book", "list"},
	} {
		d := fabd.ResolveCall(args, fabd.RouteOptions{})
		if d.ExitCode != 0 || d.Refusal != "" || d.Root != own {
			t.Fatalf("ResolveCall(%v) in checkout = (exit=%d root=%q refusal=%q), want root %q", args, d.ExitCode, d.Root, d.Refusal, own)
		}
	}

	// From outside checkout, `--project proj` binds own root for maint/gc/book, and `kill [HOST] JOB` resolves by job ID.
	if err := os.Chdir(outside); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"maint", "--project", "proj"},
		{"gc", "n003", "--project", "proj"},
		{"book", "list", "--project", "proj"},
		{"kill", "n001", jobID},
	} {
		d := fabd.ResolveCall(args, fabd.RouteOptions{})
		if d.ExitCode != 0 || d.Refusal != "" || d.Root != own {
			t.Fatalf("ResolveCall(%v) outside = (exit=%d root=%q refusal=%q), want root %q", args, d.ExitCode, d.Root, d.Refusal, own)
		}
	}

	// HostForm never mistakes maint/gc for a host name.
	for _, args := range [][]string{
		{"maint", "--", "echo"},
		{"gc", "--", "echo"},
	} {
		if hf := fabd.HostForm(args); hf != nil {
			t.Fatalf("HostForm(%v) = %v, want nil", args, hf)
		}
	}

	// Help asks succeed with exit 0 and usage on stdout for every new verb.
	for _, args := range [][]string{
		{"book", "--help"},
		{"maint", "--help"},
		{"kill", "--help"},
		{"gc", "--help"},
		{"artifacts", "--help"},
		{"job", "top", "--help"},
		{"job", "artifacts", "--help"},
	} {
		code, stdout, stderr := captureRouted(args)
		if code != 0 || !strings.Contains(stdout, "usage:") || stderr != "" {
			t.Fatalf("help %v: code=%d stdout=%q stderr=%q", args, code, stdout, stderr)
		}
	}
}

func TestHotWordMemory(t *testing.T) {
	for _, tc := range []struct {
		memory any
		state  string
		want   string
	}{
		{nil, "ok", "/work"},
		{false, "ok", "/work"},
		{"true", "ok", "/work"},
		{true, "ok", "in memory"},
		{true, "misplaced", "in memory!MISPLACED"},
		{false, "misplaced", "/work!MISPLACED"},
	} {
		hot := map[string]any{"mount": "/work", "path": "/work/hot", "state": tc.state}
		row := map[string]any{"hot": hot}
		if tc.memory != nil {
			row["hot_io_memory"] = tc.memory
		}
		if got := fabd.HotWord(row); got != tc.want {
			t.Errorf("hotWord(%v) = %q, want %q", row, got, tc.want)
		}
		if hot["mount"] != "/work" || hot["path"] != "/work/hot" {
			t.Errorf("hotWord changed JSON fields: %v", hot)
		}
	}
}
