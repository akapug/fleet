package fabd

import (
	"bytes"
	"io"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// captureErr runs fn with os.Stderr on a pipe and returns what it wrote (errLine's one "fab: ..." lines).
func captureErr(t *testing.T, fn func()) string {
	t.Helper()
	orig := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	var buf bytes.Buffer
	done := make(chan struct{})
	go func() {
		_, _ = io.Copy(&buf, r)
		close(done)
	}()
	fn()
	_ = w.Close()
	<-done
	_ = r.Close()
	os.Stderr = orig
	return buf.String()
}

func TestSilentSaysSpeaksOncePerIntervalWithCoreSeconds(t *testing.T) {
	if got := silentJobEvery(nil); got != 5*time.Minute {
		t.Fatalf("silentJobEvery(nil) = %v, want the shipped 5m", got)
	}
	s := newSilentSays(time.Minute)
	t0 := time.Now()
	job := map[string]any{"busy": map[string]any{"cores": 2.0}}
	s.observe(job, t0, true) // the follow's opening state line is news
	for i := 1; i <= 5; i++ {
		now := t0.Add(time.Duration(i) * 10 * time.Second)
		s.observe(job, now, false)
		if s.due(now) {
			t.Fatalf("due after only %ds of silence", i*10)
		}
	}
	now := t0.Add(time.Minute)
	s.observe(job, now, false)
	if !s.due(now) {
		t.Fatal("a minute of silence is not due")
	}
	var said string
	said = captureErr(t, func() { s.word("job_silent01", now) })
	// Six 10 s intervals at 2 cores since the opening line: 120 core-s.
	if want := "fab: job job_silent01: still running, no change of state for 1m0s; 120.0 core-s used since the last word\n"; said != want {
		t.Fatalf("the silent line = %q, want %q", said, want)
	}
	if said = captureErr(t, func() { s.word("job_silent01", now) }); !strings.Contains(said, "its CPU use is not known") {
		t.Fatalf("with no reading since the last word: %q", said)
	}
	if s.due(now.Add(59 * time.Second)) {
		t.Fatal("due again inside the next interval")
	}
	if !s.due(now.Add(time.Minute)) {
		t.Fatal("not due a minute after the word")
	}
	// A state line is news: it re-arms the clock and the next word's core-seconds start over.
	s.observe(job, now.Add(5*time.Second), true)
	if s.due(now.Add(64 * time.Second)) {
		t.Fatal("a news doc did not re-arm the clock")
	}
	if !s.due(now.Add(65 * time.Second)) {
		t.Fatal("not due a minute after the news")
	}
}

// The same through the follow itself: quiet or not, a RUNNING job whose docs carry busy.cores and no state
// change earns the line on stderr once per interval until it ends.
// danger: reached-people: a silent job is how a hang hides; the line is the follow's only word that it is still there.
func TestFollowSilentJobPrintsTheLineUntilItEnds(t *testing.T) {
	const asked = "job_silent02"
	var calls int
	wait := func(_ *Binding, request proto.Request) (map[string]any, error) {
		calls++
		doc := map[string]any{
			"job_id": asked, "revision": calls, "node": "node-a",
			"state": "RUNNING", "terminal": false,
			"busy": map[string]any{"cores": 4.0},
		}
		if calls >= 30 {
			doc["state"], doc["terminal"] = "SUCCEEDED", true
			delete(doc, "busy")
		}
		time.Sleep(15 * time.Millisecond)
		return map[string]any{"job": doc}, nil
	}
	var job map[string]any
	var err error
	out := captureErr(t, func() {
		job, err = followViaEvery(nil, "p", asked, true, nil, wait, time.Time{}, 60*time.Millisecond)
	})
	if err != nil {
		t.Fatalf("follow: %v", err)
	}
	if job == nil || Str(job["state"]) != "SUCCEEDED" {
		t.Fatalf("the follow ended on %v", job)
	}
	words := 0
	for _, line := range strings.Split(out, "\n") {
		if !strings.Contains(line, "no change of state for") {
			continue
		}
		words++
		if !strings.Contains(line, asked) || !strings.Contains(line, "60ms") || !strings.Contains(line, "core-s") {
			t.Fatalf("a silent line reads %q", line)
		}
	}
	// ~450 ms of silence at a 60 ms interval: several words, never one per doc.
	if words < 2 || words > calls {
		t.Fatalf("%d silent lines over %d docs; want several, never per doc", words, calls)
	}
}

func TestSilentSaysNamesTheHungTest(t *testing.T) {
	const asked = "job_silent03"
	s := newSilentSays(time.Minute)
	t0 := time.Now()
	job := map[string]any{"busy": map[string]any{"cores": 2.0}}
	s.observe(job, t0, true)
	s.tail = func() string {
		return "test a_runner_that_ends_fails_the_call_with_its_words ... \n" +
			"test some_other_test ... ok\n"
	}
	now := t0.Add(time.Minute)
	s.observe(job, now, false)
	if !s.due(now) {
		t.Fatal("a minute of silence is not due")
	}
	var said string
	said = captureErr(t, func() { s.word(asked, now) })
	if !strings.Contains(said, "a_runner_that_ends_fails_the_call_with_its_words") {
		t.Fatalf("the silent line does not name the hanging test: %q", said)
	}
	if !strings.Contains(said, "no change of state for") {
		t.Fatalf("the silent line lost the silence: %q", said)
	}
	// The shape a parallel cargo run leaves: pretty.rs writes the start line only single-threaded, so a hung test is
	// known only by the watchdog's line at 60 s, exactly as the cut log of job_7567b6a7687ef9cd9b868b3e ends.
	s.tail = func() string {
		return "test config::anchor_settings_default_to_the_fixed_values ... ok\n" +
			"test runtime_tests::a_fresh_start_that_fails has been running for over 60 seconds\n"
	}
	now = now.Add(time.Minute) // another minute of silence since the last word
	s.observe(job, now, false)
	if !s.due(now) {
		t.Fatal("a minute of silence is not due")
	}
	if said = captureErr(t, func() { s.word(asked, now) }); !strings.Contains(said, "runtime_tests::a_fresh_start_that_fails") {
		t.Fatalf("the silent line does not name the test libtest says is still running: %q", said)
	}
	// The control: that same test ended after its warning, so its name must not be spoken.
	s3 := newSilentSays(time.Minute)
	s3.observe(job, t0, true)
	s3.tail = func() string {
		return "test runtime_tests::a_fresh_start_that_fails has been running for over 60 seconds\n" +
			"test runtime_tests::a_fresh_start_that_fails ... ok\n"
	}
	now3 := t0.Add(time.Minute)
	s3.observe(job, now3, false)
	var said3 string
	said3 = captureErr(t, func() { s3.word(asked, now3) })
	if strings.Contains(said3, "names it:") {
		t.Fatalf("a test that ended after its warning must not be named: %q", said3)
	}
	if !strings.Contains(said3, "no change of state for") {
		t.Fatalf("the silent line lost the silence: %q", said3)
	}
	// A parallel run warns of several at once and ends one of them: the one still hanging is named, and the one that
	// ended is not (the shape job_7567b6a7687ef9cd9b868b3e left, three warned, none ended).
	s4 := newSilentSays(time.Minute)
	s4.observe(job, t0, true)
	s4.tail = func() string {
		return "test runtime_tests::a_phone_keeps_its_base_over_restarts has been running for over 60 seconds\n" +
			"test runtime_tests::a_watched_member_stores_the_same_rows has been running for over 60 seconds\n" +
			"test runtime_tests::a_watched_member_stores_the_same_rows ... ok\n"
	}
	now4 := t0.Add(time.Minute)
	s4.observe(job, now4, false)
	var said4 string
	said4 = captureErr(t, func() { s4.word(asked, now4) })
	if !strings.Contains(said4, "runtime_tests::a_phone_keeps_its_base_over_restarts") {
		t.Fatalf("the test still hanging is not named: %q", said4)
	}
	if strings.Contains(said4, "a_watched_member_stores_the_same_rows") {
		t.Fatalf("the test that ended is still named: %q", said4)
	}
	// A log that names no test leaves the silence as it was.
	s2 := newSilentSays(time.Minute)
	s2.observe(job, t0, true)
	s2.tail = func() string { return "fabd-node: checkout bound at /tmp\n" }
	now2 := t0.Add(time.Minute)
	s2.observe(job, now2, false)
	var said2 string
	said2 = captureErr(t, func() { s2.word(asked, now2) })
	if strings.Contains(said2, "names it:") {
		t.Fatalf("a log that names no test must not add the name: %q", said2)
	}
	if !strings.Contains(said2, "no change of state for") {
		t.Fatalf("the silent line lost the silence: %q", said2)
	}
}
