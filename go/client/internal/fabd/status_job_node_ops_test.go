package fabd

import (
	"encoding/json"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestStatusReadSendsLimitZeroAndProject(t *testing.T) {
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{
			"ok":        true,
			"now":       json.Number("1796800000"),
			"scope":     "all",
			"executors": []any{},
			"queued":    []any{},
		}, nil
	})
	zero := 0
	reply, err := StatusRead(b, StatusOptions{Limit: &zero})
	if err != nil {
		t.Fatalf("StatusRead(limit=0): %v", err)
	}
	if got["op"] != "status.read" || got["project"] != "p" {
		t.Fatalf("unexpected status.read op/project: %v", got)
	}
	if lim, ok := NumIntOK(got["limit"]); !ok || lim != 0 {
		t.Fatalf("status.read limit = %v (ok=%v), want 0", got["limit"], ok)
	}
	if got["live"] != false || got["history"] != false {
		t.Fatalf("status.read live/history = %v/%v, want false/false", got["live"], got["history"])
	}
	if Str(reply["scope"]) != "all" {
		t.Fatalf("reply scope = %v, want all", reply["scope"])
	}

	if _, err := StatusRead(b, StatusOptions{
		Project:      "sample",
		Host:         "n001",
		Job:          "job_0123456789abcdef012345",
		Live:         true,
		LimitDefault: true,
	}); err != nil {
		t.Fatalf("StatusRead(default limit): %v", err)
	}
	if got["project"] != "sample" || got["host"] != "n001" || got["job"] != "job_0123456789abcdef012345" ||
		got["live"] != true || got["limit"] != "default" {
		t.Fatalf("unexpected status.read fields: %v", got)
	}

	neg := -1
	if _, err := StatusRead(b, StatusOptions{Limit: &neg}); err == nil {
		t.Fatal("StatusRead accepted negative limit")
	}
	if _, err := StatusRead(b, StatusOptions{History: true, Limit: &zero}); err == nil {
		t.Fatal("StatusRead accepted history + limit together")
	}
}

func TestJobTopUsesExactJobFieldAndProject(t *testing.T) {
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{
			"ok":   true,
			"top":  map[string]any{"cores_used": 3.5},
			"text": "cores_used=3.5\n",
		}, nil
	})
	reply, err := JobTop(b, "demo-project", "job_abcdef0123456789abcdef01")
	if err != nil {
		t.Fatalf("JobTop: %v", err)
	}
	if got["op"] != "job.top" || got["project"] != "demo-project" || got["job"] != "job_abcdef0123456789abcdef01" {
		t.Fatalf("unexpected job.top request: %v", got)
	}
	top, ok := reply["top"].(map[string]any)
	if !ok || top["cores_used"] == nil {
		t.Fatalf("unexpected job.top reply: %v", reply)
	}
	if _, err := JobTop(b, "demo-project", ""); err == nil {
		t.Fatal("JobTop accepted empty job ID")
	}
}

func TestNodeHoldsListsActiveAndEnded(t *testing.T) {
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{
			"ok":        true,
			"holds":     []any{},
			"displaced": []any{},
			"read_at":   json.Number("1796800000"),
		}, nil
	})
	if _, err := NodeHolds(b, false, 0); err != nil {
		t.Fatalf("NodeHolds(active): %v", err)
	}
	if got["op"] != "node.holds" {
		t.Fatalf("op = %v, want node.holds", got["op"])
	}
	if _, hasEnded := got["ended"]; hasEnded {
		t.Fatalf("active NodeHolds unexpectedly sent ended: %v", got)
	}

	if _, err := NodeHolds(b, true, 24); err != nil {
		t.Fatalf("NodeHolds(ended): %v", err)
	}
	if got["ended"] != true {
		t.Fatalf("ended = %v, want true", got["ended"])
	}
	if h, ok := NumIntOK(got["hours"]); !ok || h != 24 {
		t.Fatalf("hours = %v (ok=%v), want 24", got["hours"], ok)
	}
	if _, err := NodeHolds(b, true, -1); err == nil {
		t.Fatal("NodeHolds accepted negative hours")
	}
}

func TestNodeBookYieldSetEndStarted(t *testing.T) {
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{"ok": true, "host": req["node"]}, nil
	})
	callerFields := map[string]any{
		"id":  "b1796800000-abcdef",
		"why": "land wait 120s",
		"by":  "box-booking",
	}
	if _, err := NodeBook(b, "n001", "yield", callerFields); err != nil {
		t.Fatalf("NodeBook(yield): %v", err)
	}
	if got["op"] != "node.book" || got["node"] != "n001" || got["host"] != "n001" || got["action"] != "yield" ||
		got["id"] != "b1796800000-abcdef" || got["why"] != "land wait 120s" || got["by"] != "box-booking" {
		t.Fatalf("unexpected node.book request: %v", got)
	}
	if _, mutated := callerFields["node"]; mutated {
		t.Fatal("NodeBook mutated callerFields map")
	}
	if _, err := NodeBook(b, "", "yield", nil); err == nil {
		t.Fatal("NodeBook accepted empty host")
	}
}

func TestNodeHoldSetAndGuardedClear(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "sess-a")
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{"ok": true, "host": req["node"]}, nil
	})
	if _, err := NodeHold(b, "n002", 0, "", "game-mode:"); err != nil {
		t.Fatalf("NodeHold(clear): %v", err)
	}
	if got["op"] != "admin.node.hold" || got["node"] != "n002" || got["host"] != "n002" ||
		got["release"] != true || got["if_reason_prefix"] != "game-mode:" {
		t.Fatalf("unexpected admin.node.hold clear request: %v", got)
	}
	if h, ok := NumIntOK(got["hours"]); !ok || h != 0 {
		t.Fatalf("clear hours = %v (ok=%v), want 0", got["hours"], ok)
	}
	if _, hasReason := got["reason"]; hasReason {
		t.Fatalf("clear unexpectedly sent reason: %v", got)
	}

	if _, err := NodeHold(b, "n002", 4, "game-mode: gaming", "game-mode:"); err != nil {
		t.Fatalf("NodeHold(set): %v", err)
	}
	if got["op"] != "admin.node.hold" || got["reason"] != "game-mode: gaming" || got["if_reason_prefix"] != "game-mode:" {
		t.Fatalf("unexpected admin.node.hold set request: %v", got)
	}
	if h, ok := NumIntOK(got["hours"]); !ok || h != 4 {
		t.Fatalf("set hours = %v (ok=%v), want 4", got["hours"], ok)
	}
	if _, hasRelease := got["release"]; hasRelease {
		t.Fatalf("set unexpectedly sent release: %v", got)
	}
	from, _ := got["from"].(map[string]any)
	if from["seat"] != "seat-a" || from["session"] != "sess-a" {
		t.Fatalf("set sent no from: %v", got)
	}

	if _, err := NodeHold(b, "n002", -1, "bad", ""); err == nil {
		t.Fatal("NodeHold accepted negative hours")
	}
	if _, err := NodeHold(b, "", 1, "bad", ""); err == nil {
		t.Fatal("NodeHold accepted empty host")
	}
}

func TestNodeMaintenanceStartedAndValidation(t *testing.T) {
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{"ok": true, "node": req["node"]}, nil
	})
	if _, err := NodeMaintenance(b, "n001", "started", "", 0); err != nil {
		t.Fatalf("NodeMaintenance(started): %v", err)
	}
	if got["op"] != "node.maintenance" || got["action"] != "started" || got["node"] != "n001" || got["host"] != "n001" {
		t.Fatalf("unexpected node.maintenance started request: %v", got)
	}

	if _, err := NodeMaintenance(b, "n001", "share", "sample-claude", 2); err != nil {
		t.Fatalf("NodeMaintenance(share): %v", err)
	}
	if got["action"] != "share" || got["target"] != "sample-claude" {
		t.Fatalf("unexpected node.maintenance share request: %v", got)
	}
	if h, ok := NumIntOK(got["hours"]); !ok || h != 2 {
		t.Fatalf("share hours = %v (ok=%v), want 2", got["hours"], ok)
	}

	if _, err := NodeMaintenance(b, "n001", "bogus", "", 0); err == nil {
		t.Fatal("NodeMaintenance accepted unknown action")
	}
	if _, err := NodeMaintenance(b, "", "started", "", 0); err == nil {
		t.Fatal("NodeMaintenance accepted empty host")
	}
}

func TestASlowNodeGcPassAnswersOnceWithItsInventory(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond})) // node.gc is ResendSafe: a cut would be asked again at once
	bound := nodeGCPassBound
	nodeGCPassBound = 2 * time.Second // the bound this test runs under, so it costs seconds and not half an hour
	t.Cleanup(func() { nodeGCPassBound = bound })
	// A pass inside the bound answers with its inventory, once.
	inventory := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		time.Sleep(1500 * time.Millisecond)
		return map[string]any{"ok": true, "report": "== fab gc ==\n3 thing(s) to take\n", "exit_code": json.Number("0")}, nil
	})
	days := 7
	got, err := NodeGC(inventory, "node-a", true, &days, "gc-key-2")
	if err != nil {
		t.Fatalf("a gc pass inside its bound: %v (%T); want its inventory", err, err)
	}
	if !strings.Contains(Str(got["report"]), "3 thing(s) to take") {
		t.Fatalf("gc answer = %#v; want its inventory", got)
	}
	// A pass slower than the bound: the ask that started it may still be running there, and asking again meets it.
	var arrivals atomic.Int32 // this test's own: a package var carries the first run's arrival into the next -count run
	busy := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		if arrivals.Add(1) == 2 { // the ask meeting the pass the first one started
			return map[string]any{"ok": false, "error": "gc: busy: another gc pass is running"}, nil
		}
		time.Sleep(4 * time.Second)
		return map[string]any{"ok": true, "report": "== fab gc ==\n3 thing(s) to take\n", "exit_code": json.Number("0")}, nil
	})
	if _, err := NodeGC(busy, "node-a", true, &days, "gc-key-3"); err == nil {
		t.Fatal("a gc pass slower than its bound answered; want no answer")
	}
	if n := arrivals.Load(); n != 1 {
		t.Fatalf("node.gc arrived %d times; want once", n)
	}
	var dropped atomic.Int32
	cut := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		if dropped.Add(1) == 2 { // the ask sent again, meeting the pass the first one started
			return map[string]any{"ok": false, "error": "gc: busy: another gc pass is running"}, nil
		}
		return nil, nil // the connection drops after the request went out: no answer goes back
	})
	if _, err := NodeGC(cut, "node-a", true, &days, "gc-key-4"); err == nil {
		t.Fatal("a gc pass whose connection dropped answered; want no answer")
	}
	if n := dropped.Load(); n != 1 {
		t.Fatalf("node.gc arrived %d times after a dropped connection; want once", n)
	}
	named := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		time.Sleep(3 * time.Second) // past the 2 s the compiled bound was shortened to, inside the 6 s the settings name
		return map[string]any{"ok": true, "report": "== fab gc ==\n3 thing(s) to take\n", "exit_code": json.Number("0")}, nil
	})
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "run"), 0o700); err != nil {
		t.Fatal(err)
	}
	wider := *inventory
	wider.Socket = filepath.Join(root, "run", "fabd.sock")
	if err := os.Symlink(named.Socket, wider.Socket); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "settings.json"), []byte(`{"node.gc_timeout_s": 6}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := NodeGC(&wider, "node-a", true, &days, "gc-key-5"); err != nil {
		t.Fatalf("a gc pass inside the bound its settings name: %v (%T); want its inventory", err, err)
	}
}

func TestNodeGCWireShape(t *testing.T) {
	var got map[string]any
	b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
		got = req
		return map[string]any{"ok": true, "report": "== fab gc ==\n", "exit_code": json.Number("0")}, nil
	})
	days := 7
	if _, err := NodeGC(b, "n003", true, &days, "gc-key-1"); err != nil {
		t.Fatalf("NodeGC: %v", err)
	}
	if got["op"] != "node.gc" || got["host"] != "n003" || got["node"] != "n003" ||
		got["dry"] != true || got["key"] != "gc-key-1" {
		t.Fatalf("unexpected node.gc request: %v", got)
	}
	if d, ok := NumIntOK(got["days"]); !ok || d != 7 {
		t.Fatalf("node.gc days = %v (ok=%v), want 7", got["days"], ok)
	}

	neg := -1
	if _, err := NodeGC(b, "n003", false, &neg, ""); err == nil {
		t.Fatal("NodeGC accepted negative days")
	}
	if _, err := NodeGC(b, "", false, nil, ""); err == nil {
		t.Fatal("NodeGC accepted empty host")
	}
}

func TestFormatBookLineAndMaintLineMatchParsers(t *testing.T) {
	bookLineRe := regexp.MustCompile(`^BOOKED (\S+)\s+(\S+)\s+holder=(\S+) until .*?\(in (\d+)h(\d+)m\) prio=\S+ book=(\S+)` +
		`( cores=\d+)?( mem=\d+GB)?( started)?( yielded)?(?:  purpose: (.*))?$`)
	maintLineRe := regexp.MustCompile(`^MAINT (\S+)\s+expires in \S+\s+reason: (.*)$`)

	moment := int64(1796800000)
	until := moment + 3*3600 + 33*60

	book := map[string]any{
		"state":   "ACTIVE",
		"holder":  "demo-local-claude",
		"prio":    json.Number("0"),
		"id":      "b1796800000-12ab34",
		"cores":   json.Number("2"),
		"mem_gb":  json.Number("16"),
		"started": json.Number("1796800010"),
		"yielded": map[string]any{"by": "box-booking"},
		"purpose": "cards=b70-0,b70-1 inkling eval",
	}
	bLine := FormatBookLine("n001", until, moment, book)
	m := bookLineRe.FindStringSubmatch(bLine)
	if m == nil {
		t.Fatalf("FormatBookLine(%q) did not match the fabbook.py BOOK_LINE regex", bLine)
	}
	if m[1] != "n001" || m[2] != "ACTIVE" || m[3] != "demo-local-claude" || m[4] != "3" || m[5] != "33" ||
		m[6] != "b1796800000-12ab34" || m[7] != " cores=2" || m[8] != " mem=16GB" ||
		m[9] != " started" || m[10] != " yielded" || m[11] != "cards=b70-0,b70-1 inkling eval" {
		t.Fatalf("FormatBookLine groups mismatch: %q -> %#v", bLine, m)
	}

	mLine := FormatMaintLine("n002", until, moment, "game-mode: gaming")
	mm := maintLineRe.FindStringSubmatch(mLine)
	if mm == nil || mm[1] != "n002" || mm[2] != "game-mode: gaming" {
		t.Fatalf("FormatMaintLine(%q) did not match box-booking maint_reasons regex: %#v", mLine, mm)
	}

	emptyReason := FormatMaintLine("n003", until, moment, "")
	if !strings.Contains(emptyReason, "reason: (none)") {
		t.Fatalf("FormatMaintLine empty reason = %q, want (none)", emptyReason)
	}
}

// The one line that says why a job waits says too what it has left of its declared wall, as fabd's own reply spells it.
func TestAWaitingJobSaysWhatItHasLeftOfItsWall(t *testing.T) {
	n := func(s string) json.Number { return json.Number(s) }
	line := func(extra map[string]any) string {
		doc := map[string]any{"state": "ACCEPTED", "job_id": "job", "reason": "node_loaded: a", "queue": map[string]any{"waited_s": n("2783")}}
		for k, v := range extra {
			doc[k] = v
		}
		return QueueSummary(doc)
	}
	sentBack := line(map[string]any{"declared_wall_ms": n("2400000"), "yield_wall_left_ms": n("2334789")})
	if want := "queued age 2783s since submission; wall 2334 of 2400 s left, not running while it waits; "; !strings.Contains(sentBack, want) {
		t.Fatalf("missing %q in %q", want, sentBack)
	}
	if got, want := line(map[string]any{"declared_wall_ms": n("900000")}), "wall 900 of 900 s left"; !strings.Contains(got, want) {
		t.Fatalf("a job that never started: missing %q in %q", want, got)
	}
	if got := line(nil); strings.Contains(got, "wall") {
		t.Fatalf("no wall was declared: %q", got)
	}
}
