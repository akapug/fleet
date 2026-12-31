package fabclient

import (
	"fmt"
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestBookEndEarlyHintNamesReturnedID(t *testing.T) {
	root := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "node.book" || req["action"] != "set" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
		book := map[string]any{"id": "b1796800000-12ab34", "state": "ACTIVE", "cores": req["cores"]}
		if req["whole"] != nil {
			book["id"], book["state"] = "b1796800001-56cd78", "DRAINING"
		}
		if req["purpose"] == "cards=gpu-0 battery" {
			return map[string]any{"ok": true, "book": book, "booking": map[string]any{"cards_only": true}}, true
		}
		return map[string]any{"ok": true, "book": book}, true
	})
	for _, tc := range []struct{ flag, value, id string }{
		{"--purpose", "cards=gpu-0 battery", "b1796800000-12ab34"},
		{"--cores", "2", "b1796800000-12ab34"},
		{"--whole", "maintenance", "b1796800001-56cd78"},
	} {
		code, stdout, stderr := captureRouted([]string{"book", "n002", "--hours", "1", tc.flag, tc.value, "--client-root", root})
		if strings.Contains(stdout, "cards only") != (tc.flag == "--purpose") || strings.Contains(stdout, "is refused") != (tc.flag == "--whole") || strings.Contains(stdout, "pinned one waits") != (tc.flag == "--whole") {
			t.Errorf("%s: wrong placement advice: %q", tc.flag, stdout)
		}
		want := "end it early: fab book n002 end --id " + tc.id
		if code != 0 || stderr != "" || !strings.HasSuffix(strings.TrimSpace(stdout), want) {
			t.Fatalf("%s: want %q; code=%d stdout=%q stderr=%q", tc.flag, want, code, stdout, stderr)
		}
	}
}

func TestBookSaysWhatABookingDoes(t *testing.T) {
	root := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "node.book" || req["action"] != "set" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
		book := map[string]any{
			"id": "b1796800000-12ab34", "state": "ACTIVE", "holder": "seat-one",
			"cores": req["cores"], "mem_gb": req["mem_gb"],
		}
		if req["fixed"] == true && req["cores"] != nil {
			book["fixed"] = 2
			if req["started"] == true {
				book["fixed_cpus"] = "0-3"
			}
		}
		return map[string]any{"ok": true, "book": book}, true
	})
	// One row per arm: the words, and the sentence they must NOT carry.
	for _, tc := range []struct {
		name      string
		args      []string
		want      string
		forbidden string
	}{
		{"lent", []string{"--cores", "4"}, "4 CPUs of n002 are yours when you need them", "leave fab's placement"},
		{"not started", []string{"--cores", "4", "--fixed"}, "from its start", "leave fab's placement from now on"},
		{"started", []string{"--cores", "4", "--fixed", "--started"}, "fab test --booking b1796800000-12ab34 -- CMD", "no fab job runs on them"},
		{"mem held", []string{"--mem-gb", "8", "--fixed"}, "8 GiB of n002's memory leave fab's placement", "hold on its free headroom"},
		{"mem lent", []string{"--mem-gb", "8"}, "8 GiB of n002's memory are a hold on its free headroom", "leave fab's placement"},
	} {
		args := append(append([]string{"book", "n002", "--hours", "1"}, tc.args...), "--client-root", root)
		code, stdout, stderr := captureRouted(args)
		if code != 0 || stderr != "" || !strings.Contains(stdout, tc.want) || strings.Contains(stdout, tc.forbidden) {
			t.Errorf("%s: want %q without %q: code=%d stdout=%q stderr=%q", tc.name, tc.want, tc.forbidden, code, stdout, stderr)
		}
	}
}

func TestBookWholeActiveSaysHowManyJobsStillRun(t *testing.T) {
	root := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "node.book" || req["action"] != "set" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
		return map[string]any{"ok": true, "jobs": []any{"fab job j1 on n002", "fab job j2 on n002"}, "book": map[string]any{
			"id": "b1796800001-56cd78", "state": "ACTIVE", "holder": "seat-one",
		}}, true
	})
	code, stdout, stderr := captureRouted([]string{"book", "n002", "--hours", "1", "--whole", "maintenance", "--client-root", root})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "2 jobs still run here") {
		t.Fatalf("want %q in the ACTIVE line: code=%d stdout=%q stderr=%q", "2 jobs still run here", code, stdout, stderr)
	}
}

// A node may have several bookings: started and touch pass on the one their caller names, and --started books one that has
// begun (it was refused as "one node at a time, no other words").
func TestBookVerbsNameTheirBooking(t *testing.T) {
	root := filepath.Join(t.TempDir(), "client-root")
	var got map[string]any
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		got = req
		return map[string]any{"ok": true, "book": map[string]any{"id": "b2", "holder": "seat-one", "state": "ACTIVE"}}, true
	})
	run := func(args ...string) string {
		t.Helper()
		code, stdout, stderr := captureRouted(append(append([]string{"book", "n002"}, args...), "--client-root", root))
		if code != 0 || stderr != "" {
			t.Fatalf("%v: code=%d stdout=%q stderr=%q", args, code, stdout, stderr)
		}
		return stdout
	}
	for _, args := range [][]string{{"started", "--id", "b2"}, {"touch", "--id=b2", "--why", "a copy"}} {
		if out := run(args...); !strings.Contains(out, "book=b2") || got["action"] != args[0] || got["id"] != "b2" {
			t.Fatalf("%v sent %v: %q", args, got, out)
		}
	}
	if run("started", "--holder", "seat-one"); got["holder"] != "seat-one" || got["id"] != nil {
		t.Fatalf("started --holder sent %v", got)
	}
	if run("started", "--id", "b2", "--unit", "model.service,x.slice"); fmt.Sprint(got["units"]) != "[model.service x.slice]" {
		t.Fatalf("started --unit sent %v", got)
	}
	if out := run("--hours", "1", "--mem-gb", "8", "--unit", "model.service"); fmt.Sprint(got["units"]) != "[model.service]" || strings.Contains(out, "kept twice") {
		t.Fatalf("--unit sent %v: %q", got, out)
	}
	if out := run("--hours", "1", "--whole", "a run", "--started"); got["started"] != true || strings.Contains(out, "mark the start") {
		t.Fatalf("--started sent %v: %q", got, out)
	}
	if out := run("--hours", "1", "--whole", "a run"); !strings.Contains(out, "fab lends none of it") || strings.Contains(out, "releases it") || !strings.Contains(out, "end --id b2") {
		t.Fatalf("a whole booking stands until it ends, and says how: %q", out)
	}
}

func TestRow4BookEndIdThroughRunRouted(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		if req["op"] != "node.book" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
		if fabd.Str(req["id"]) == "b1796800000-gone00" {
			return map[string]any{
				"ok":        true,
				"unchanged": "fab book n002 end --id b1796800000-gone00: not booked",
			}, true
		}
		return map[string]any{
			"ok":        true,
			"node":      req["node"],
			"host":      req["host"],
			"displaced": false,
			"book": map[string]any{
				"id":     fabd.Str(req["id"]),
				"holder": "demo-local-claude",
				"state":  "ACTIVE",
			},
		}, true
	})

	// 1. Exact `fleetc computeBind` handoff: FABD_CLIENT_ROOT set in env + `--project demo` still on argv.
	t.Setenv("FABD_CLIENT_ROOT", rootDir)
	t.Setenv("FABD_SOCKET", "")
	code, stdout, stderr := captureRouted([]string{
		"book", "n002", "end", "--id", "b1796800000-12ab34", "--project", "demo",
	})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "book=b1796800000-12ab34") || !strings.Contains(stdout, "n002 takes new placement again") {
		t.Fatalf("routed book end --id (env root): code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	got := reqs[len(reqs)-1]
	mu.Unlock()
	if got["op"] != "node.book" || got["action"] != "end" || got["node"] != "n002" || got["host"] != "n002" || got["id"] != "b1796800000-12ab34" {
		t.Fatalf("routed book end --id req = %#v", got)
	}

	// 2. Explicit `--client-root` + `--id=...` + `--force --why --by` with FABD_CLIENT_ROOT unset.
	t.Setenv("FABD_CLIENT_ROOT", "")
	code, stdout, stderr = captureRouted([]string{
		"book", "n002", "end", "--id=b1796800000-56cd78", "--force", "--why", "reclaim", "--by", "demo-claude",
		"--client-root", rootDir,
	})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "book=b1796800000-56cd78") {
		t.Fatalf("routed book end --id= (--client-root): code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	got = reqs[len(reqs)-1]
	mu.Unlock()
	if got["action"] != "end" || got["id"] != "b1796800000-56cd78" || got["force"] != true || got["why"] != "reclaim" || got["by"] != "demo-claude" {
		t.Fatalf("routed book end --force req = %#v", got)
	}

	// 3. Server `unchanged` reply prints cleanly and exits 0.
	code, stdout, stderr = captureRouted([]string{
		"book", "n002", "end", "--id", "b1796800000-gone00", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "not booked") {
		t.Fatalf("routed book end unchanged: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 4. `fab book --help` documents `end (--id B | --holder NAME)` without contacting fabd.
	mu.Lock()
	before := len(reqs)
	mu.Unlock()
	code, stdout, stderr = captureRouted([]string{"book", "--help"})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "end (--id B | --holder NAME)") {
		t.Fatalf("routed book --help: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	after := len(reqs)
	mu.Unlock()
	if after != before {
		t.Fatalf("book --help contacted fabd (%d extra RPCs)", after-before)
	}
}
