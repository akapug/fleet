package fabd

import (
	"io"
	"os"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// Pin fallback (fabd/testoptions.rst): a job that ran on a node other than its pin carries placement_note, and a
// following client prints it once on stderr, quiet or not (fabd/client.py's follow).
func TestFollowSaysOnceWhereAMovedPinRan(t *testing.T) {
	const note = "ran on node-b, not node-a (preference fell back after 61 s: node-a is held; node.pin_patience_s 60, --fallback)"
	var waits atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.wait" {
			return okReply(nil)
		}
		switch waits.Add(1) {
		case 1:
			return okReply(map[string]any{"job": fabdtest.Job("RUNNING", map[string]any{
				"revision": 1, "terminal": false, "node": "node-b", "placement_note": note})})
		case 2:
			return okReply(map[string]any{"job": fabdtest.Job("RUNNING", map[string]any{
				"revision": 2, "terminal": false, "node": "node-b", "phase": "exec", "placement_note": note})})
		}
		return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{
			"revision": 3, "node": "node-b", "placement_note": note})})
	})
	old := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	done := make(chan []byte)
	go func() { buf, _ := io.ReadAll(r); done <- buf }()
	_, ferr := Follow(testBinding(t, s), "proj", "job_1", true)
	w.Close()
	os.Stderr = old
	said := string(<-done)
	if ferr != nil {
		t.Fatalf("Follow: %v", ferr)
	}
	if want := "fab: job job_1: " + note + "\n"; said != want {
		t.Fatalf("stderr = %q, want once %q", said, want)
	}
	if strings.Count(said, "preference fell back") != 1 {
		t.Fatalf("stderr = %q", said)
	}
}

// The fallback line comes before the state line naming the node (11-21: three fallback runs were read as if they ran
// on the named node, the note one line under "RUNNING node-b"): the first line that names a node says it is not the pin.
func TestFollowSaysAFallbackBeforeTheNodeItRanOn(t *testing.T) {
	const note = "ran on node-b, not node-a (preference fell back after 61 s: node-a is held; node.pin_patience_s 60, --fallback)"
	var waits atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.wait" {
			return okReply(nil)
		}
		switch waits.Add(1) {
		case 1:
			return okReply(map[string]any{"job": fabdtest.Job("ACCEPTED", map[string]any{
				"revision": 1, "terminal": false, "node": nil})})
		case 2:
			return okReply(map[string]any{"job": fabdtest.Job("RUNNING", map[string]any{
				"revision": 2, "terminal": false, "node": "node-b", "placement_note": note})})
		}
		return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{
			"revision": 3, "node": "node-b", "placement_note": note})})
	})
	old := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	done := make(chan []byte)
	go func() { buf, _ := io.ReadAll(r); done <- buf }()
	_, ferr := Follow(testBinding(t, s), "proj", "job_1", false)
	w.Close()
	os.Stderr = old
	said := string(<-done)
	if ferr != nil {
		t.Fatalf("Follow: %v", ferr)
	}
	for _, line := range strings.Split(said, "\n") {
		if strings.Contains(line, "node-b") {
			if line != "fab: job job_1: "+note {
				t.Fatalf("first line naming node-b = %q, want the fallback line; stderr:\n%s", line, said)
			}
			break
		}
	}
	if strings.Count(said, "preference fell back") != 1 {
		t.Fatalf("stderr = %q, want the fallback line once", said)
	}
}
