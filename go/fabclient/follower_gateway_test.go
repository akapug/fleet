package fabclient

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func TestOverlappingWaitFollowersShareOneGateway(t *testing.T) {
	door := newFakeDoor(t, nil)
	b := door.binding
	warmDials := len(door.lines(t, "dial"))
	t.Setenv(PatienceEnv, "1")
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(b.CloseWaitMux)

	jobs := []string{"job_aaaaaaaaaaaaaaaaaaaaaaaa", "job_bbbbbbbbbbbbbbbbbbbbbbbb"}
	states := []string{"QUEUED", "RUNNING", "SUCCEEDED"}
	type pendingWait struct {
		job  string
		seen int64
		doc  chan map[string]any
	}
	pending := make(chan pendingWait)
	deadline := time.Now().Add(15 * time.Second)
	cutoff := time.NewTimer(time.Until(deadline))
	defer cutoff.Stop()
	var bridges atomic.Int32
	stopPeer := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !openFollowerFixture(t, conn) {
			return
		}
		var writes sync.Mutex
		var members sync.WaitGroup
		defer members.Wait()
		ids := make(map[int64]bool)
		for {
			var fields map[string]any
			if ReadFrame(conn, &fields) != nil {
				return
			}
			id := NumInt(fields["id"])
			if fields["op"] != "wait" || len(fields) != 5 || id <= 0 || ids[id] || NumInt(fields["timeout_ms"]) != waitTimeoutMS {
				t.Errorf("invalid wait mux frame: %v", fields)
				return
			}
			ids[id] = true
			wait := pendingWait{Str(fields["job"]), NumInt(fields["seen_revision"]), make(chan map[string]any, 1)}
			members.Add(1)
			go func() {
				defer members.Done()
				select {
				case pending <- wait:
				case <-done:
					return
				}
				select {
				case doc := <-wait.doc:
					writes.Lock()
					defer writes.Unlock()
					WriteFrame(conn, okReply(map[string]any{"id": id, "job": doc}))
				case <-done:
				}
			}()
		}
	})

	var followers sync.WaitGroup
	t.Cleanup(func() {
		stopPeer()
		followers.Wait()
	})
	results := make(chan error, len(jobs))
	initial := make(map[string]int64, len(jobs))
	for i, job := range jobs {
		seen := int64((i + 1) * 10)
		initial[job] = seen
		followers.Add(1)
		go func() {
			defer followers.Done()
			for i, state := range states {
				reply, err := CallFollowing(b, Request{Op: "job.wait", Fields: map[string]any{
					"project": "proj", "job": job, "seen_revision": seen, "timeout_ms": waitTimeoutMS,
				}})
				if err != nil {
					results <- fmt.Errorf("%s after revision %d: %w", job, seen, err)
					return
				}
				doc, _ := reply["job"].(map[string]any)
				seen++
				if doc["job_id"] != job || NumInt(doc["revision"]) != seen || doc["state"] != state ||
					doc["node"] != "node_test" || doc["terminal"] != (i == len(states)-1) ||
					(i == len(states)-1 && (doc["exit_code"] == nil || NumInt(doc["exit_code"]) != 0)) {
					results <- fmt.Errorf("%s want its %s doc at revision %d, got %v", job, state, seen, doc)
					return
				}
			}
			results <- nil
		}()
	}

	// Hold every reply until all distinct jobs have reached this revision's wait. This proves overlap
	// at the peer, not merely that the client started two goroutines at about the same time.
	for i, state := range states {
		round := make(map[string]pendingWait, len(jobs))
		for len(round) < len(jobs) {
			select {
			case wait := <-pending:
				start, known := initial[wait.job]
				if _, duplicate := round[wait.job]; duplicate || !known || wait.seen != start+int64(i) {
					t.Fatalf("round %d: unexpected or duplicate job.wait for %q after revision %d", i, wait.job, wait.seen)
				}
				round[wait.job] = wait
			case err := <-results:
				t.Fatalf("round %d: follower returned before all %d waits overlapped: %v", i, len(jobs), err)
			case <-cutoff.C:
				t.Fatalf("round %d: only %d/%d jobs waiting at the peer", i, len(round), len(jobs))
			}
		}
		for _, wait := range round {
			wait.doc <- jobDoc(state, map[string]any{
				"job_id": wait.job, "revision": wait.seen + 1, "terminal": i == len(states)-1,
			})
		}
	}
	for range jobs {
		select {
		case err := <-results:
			if err != nil {
				t.Fatal(err)
			}
		case <-cutoff.C:
			t.Fatal("followers did not return all job docs")
		}
	}
	dials, accepts := len(door.lines(t, "dial"))-warmDials, bridges.Load()
	t.Logf("validated %d documents: %d overlapping jobs x %d revisions", len(jobs)*len(states), len(jobs), len(states))
	if dials != 1 || accepts != 1 {
		t.Fatalf("one binding started %d fake SSH processes and %d fake bridge connections; want one each", dials, accepts)
	}
}

func followerHello(t *testing.T, conn net.Conn, ack map[string]any) bool {
	t.Helper()
	var hello map[string]any
	if err := ReadFrame(conn, &hello); err != nil || hello["op"] != "hello" {
		t.Errorf("expected hello, got %v (%v)", hello, err)
		return false
	}
	return WriteFrame(conn, ack) == nil
}

func openFollowerFixture(t *testing.T, conn net.Conn) bool {
	t.Helper()
	if !followerHello(t, conn, okReply(map[string]any{"features": []string{"job-wait-mux/1"}})) {
		return false
	}
	var open map[string]any
	if err := ReadFrame(conn, &open); err != nil || open["op"] != "job.wait.mux" || open["project"] != "proj" || len(open) != 2 {
		t.Errorf("expected project-scoped mux opener, got %v (%v)", open, err)
		return false
	}
	return WriteFrame(conn, okReply(map[string]any{"max_jobs": 2})) == nil
}

// serveFollowerPeer counts forced bridge opens independently of fake SSH process starts.
func serveFollowerPeer(t *testing.T, deadline time.Time, bridges *atomic.Int32,
	serve func(net.Conn, <-chan struct{})) func() {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "fabc-waits-") // keep the Unix socket below sun_path
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	socket := filepath.Join(dir, "fabd.sock")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAKE_FABD", socket)
	ctx, stop := context.WithCancel(context.Background())
	var workers sync.WaitGroup
	workers.Add(1)
	go func() {
		defer workers.Done()
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			bridges.Add(1) // fakeSSH opens one socket for each forced bridge it stands in for.
			workers.Add(1)
			go func() {
				defer workers.Done()
				defer conn.Close()
				defer context.AfterFunc(ctx, func() { conn.Close() })()
				conn.SetDeadline(deadline)
				serve(conn, ctx.Done())
			}()
		}
	}()
	return func() {
		stop()
		listener.Close()
		workers.Wait()
	}
}

func TestWaitMuxLegacyAndRefusals(t *testing.T) {
	for _, tc := range []struct {
		name    string
		hello   map[string]any
		op      string
		answer  map[string]any
		refused string
	}{
		{"legacy", okReply(nil), "job.wait", okReply(map[string]any{"job": map[string]any{"revision": 11}}), ""},
		{"failed-hello", map[string]any{"ok": false, "error": "UNAUTHENTICATED"}, "", nil, "UNAUTHENTICATED"},
		{"refused-opener", okReply(map[string]any{"features": []string{"job-wait-mux/1"}}), "job.wait.mux", map[string]any{"ok": false, "error": "DENIED"}, "DENIED"},
		{"bad-opener", okReply(map[string]any{"features": []string{"job-wait-mux/1"}}), "job.wait.mux", okReply(map[string]any{"max_jobs": 0}), "INVALID"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			b := newFakeDoor(t, nil).binding
			if err := b.EnableWaitMux("proj"); err != nil {
				t.Fatal(err)
			}
			deadline := time.Now().Add(6 * time.Second)
			var bridges atomic.Int32
			stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
				if !followerHello(t, conn, tc.hello) {
					return
				}
				var request map[string]any
				err := ReadFrame(conn, &request)
				if tc.op == "" {
					if err == nil {
						t.Errorf("sent %v after failed hello", request)
					}
					return
				}
				if err != nil || request["op"] != tc.op || request["project"] != "proj" ||
					(tc.op == "job.wait" && NumInt(request["seen_revision"]) != 10) {
					t.Errorf("expected %s on the channel that said hello, got %v (%v)", tc.op, request, err)
					return
				}
				WriteFrame(conn, tc.answer)
				if ReadFrame(conn, &request) == nil {
					t.Errorf("sent unexpected second op %v", request)
				}
			})
			t.Cleanup(stop)
			t.Cleanup(b.CloseWaitMux)
			ctx, cancel := context.WithDeadline(context.Background(), deadline)
			defer cancel()
			doc, err := CallFollowingContext(ctx, b, fixtureWait("job_aaaaaaaaaaaaaaaaaaaaaaaa", 10))
			if tc.refused == "" {
				job, _ := doc["job"].(map[string]any)
				if err != nil || NumInt(job["revision"]) != 11 {
					t.Fatalf("expected legacy result, got %v (%v)", doc, err)
				}
			} else {
				var refused *Refused
				if !errors.As(err, &refused) || refused.Code != tc.refused {
					t.Fatalf("expected %s without fallback, got %v (%v)", tc.refused, doc, err)
				}
			}
			if got := bridges.Load(); got != 1 {
				t.Fatalf("expected one authenticated channel, got %d", got)
			}
		})
	}
}

func TestWaitMuxLateMemberCancelAndReconnect(t *testing.T) {
	b := newFakeDoor(t, nil).binding
	// When it reconnects is TestFollowersReconnectSpreadAfterFabdRestart's; here the reconnect itself.
	t.Cleanup(SetReconnectDraw(func(time.Duration) time.Duration { return time.Millisecond }))
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(10 * time.Second)
	ctx, stopCalls := context.WithDeadline(context.Background(), deadline)
	defer stopCalls()
	parkedCtx, cancelParked := context.WithCancel(ctx)
	defer cancelParked()
	const parked = "job_aaaaaaaaaaaaaaaaaaaaaaaa"
	const later = "job_bbbbbbbbbbbbbbbbbbbbbbbb"
	awaitParked := make(chan struct{})
	cancelSeen := make(chan struct{})
	var bridges, sessions atomic.Int32
	stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		session := sessions.Add(1)
		if !openFollowerFixture(t, conn) {
			return
		}
		read := func(op, job string, seen int64) (map[string]any, bool) {
			var doc map[string]any
			err := ReadFrame(conn, &doc)
			if err != nil || doc["op"] != op || Str(doc["job"]) != job || NumInt(doc["seen_revision"]) != seen {
				t.Errorf("session %d: expected %s %s after %d, got %v (%v)", session, op, job, seen, doc, err)
				return nil, false
			}
			return doc, true
		}
		answer := func(doc map[string]any, revision int) {
			WriteFrame(conn, okReply(map[string]any{"id": doc["id"], "job": map[string]any{"job_id": later, "revision": revision}}))
		}
		switch session {
		case 1:
			p, ok := read("wait", parked, 10)
			if !ok {
				return
			}
			close(awaitParked)
			if doc, ok := read("wait", later, 20); ok {
				answer(doc, 21) // later finishes while the first wait is still parked
			} else {
				return
			}
			if doc, ok := read("cancel", "", 0); !ok || doc["id"] != p["id"] || len(doc) != 2 {
				t.Errorf("cancel must retire only ID %v, got %v", p["id"], doc)
				return
			}
			// A response racing a cancel is allowed, but can never satisfy another ID.
			WriteFrame(conn, okReply(map[string]any{"id": p["id"], "job": map[string]any{"job_id": parked, "revision": 11}}))
			close(cancelSeen)
			read("wait", later, 21) // lose this read, not the job or its prior revision
		case 2:
			if doc, ok := read("wait", later, 21); ok {
				answer(doc, 22)
			} else {
				return
			}
			if doc, ok := read("wait", later, 22); ok {
				// A correlated refusal is fabd's answer; a full one is no answer (TestWaitMuxFollowRidesThroughAFullFabd).
				WriteFrame(conn, map[string]any{"ok": false, "id": doc["id"], "error": "DENIED", "detail": "job is not visible"})
			}
		default:
			t.Errorf("unexpected session %d", session)
		}
	})
	t.Cleanup(stop)
	t.Cleanup(b.CloseWaitMux)
	parkedResult := make(chan error, 1)
	go func() {
		_, err := CallFollowingContext(parkedCtx, b, fixtureWait(parked, 10))
		parkedResult <- err
	}()
	select {
	case <-awaitParked:
	case <-ctx.Done():
		t.Fatal("first member never parked")
	}
	check := func(seen int64) {
		t.Helper()
		doc, err := CallFollowingContext(ctx, b, fixtureWait(later, seen))
		job, _ := doc["job"].(map[string]any)
		if err != nil || job["job_id"] != later || NumInt(job["revision"]) != seen+1 {
			t.Fatalf("expected later job's revision %d, got %v (%v)", seen+1, doc, err)
		}
	}
	check(20)
	cancelParked()
	select {
	case err := <-parkedResult:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("parked wait did not report cancellation: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("local cancellation did not release the wait")
	}
	select {
	case <-cancelSeen:
	case <-ctx.Done():
		t.Fatal("peer did not see the member cancel")
	}
	check(21)
	_, err := CallFollowingContext(ctx, b, fixtureWait(later, 22))
	var refused *Refused
	if !errors.As(err, &refused) || refused.Code != "DENIED" || refused.Detail != "job is not visible" || NumInt(refused.Reply["id"]) != 2 {
		t.Fatalf("expected exact correlated refusal, not another negotiation: %v", err)
	}
	if got := bridges.Load(); got != 2 {
		t.Fatalf("expected one bridge and one read-only reconnect, got %d", got)
	}
}

func TestWaitMuxLegacyCancelClosesOnlyThatRead(t *testing.T) {
	b := newFakeDoor(t, nil).binding
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(8 * time.Second)
	ctx, cancel := context.WithDeadline(context.Background(), deadline)
	defer cancel()
	var bridges atomic.Int32
	accepted := make(chan struct{})
	peerEOF := make(chan error, 1)
	stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !followerHello(t, conn, okReply(nil)) {
			return
		}
		var doc map[string]any
		if err := ReadFrame(conn, &doc); err != nil || doc["op"] != "job.wait" {
			t.Errorf("expected legacy job.wait, got %v (%v)", doc, err)
			return
		}
		close(accepted)
		peerEOF <- ReadFrame(conn, &doc)
	})
	t.Cleanup(stop)
	t.Cleanup(b.CloseWaitMux)
	result := make(chan error, 1)
	go func() {
		_, err := CallFollowingContext(ctx, b, fixtureWait("job_aaaaaaaaaaaaaaaaaaaaaaaa", 10))
		result <- err
	}()
	select {
	case <-accepted:
		cancel()
	case <-ctx.Done():
		t.Fatal("legacy wait never reached peer")
	}
	select {
	case err := <-result:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled legacy read returned %v", err)
		}
	case <-time.After(4 * time.Second):
		t.Fatal("legacy cancellation did not interrupt read")
	}
	select {
	case err := <-peerEOF:
		if !errors.Is(err, io.EOF) {
			t.Fatalf("legacy cancellation sent another frame or failed to close the channel: %v", err)
		}
	case <-time.After(4 * time.Second):
		t.Fatal("legacy peer did not see channel close")
	}
	if got := bridges.Load(); got != 1 {
		t.Fatalf("legacy cancellation unexpectedly opened %d channels", got)
	}
}

// TestFollowRidesOneGatewayChannel is the per-call cost of a follow: every job.wait of one job's revisions rides
// one gateway channel, so N revisions start one ssh client and one forced door bridge, never one per revision. The
// peer serves both forms (legacy job.wait, one per channel, and the job.wait.mux stream), so a follow that dials
// per wait still finishes and the count alone says which it did.
func TestFollowRidesOneGatewayChannel(t *testing.T) {
	t.Run("follow-feature", func(t *testing.T) { followChannels(t, []string{"job-wait-mux/1", WaitMuxFollowFeature}, 1) })
	// A fabd that offers only the push rung's stream still charges its connection to the principal: a stream per
	// follower there would fill the key's count, so each wait stays a channel of its own.
	t.Run("rung-only-feature", func(t *testing.T) { followChannels(t, []string{"job-wait-mux/1"}, 6) })
}

func followChannels(t *testing.T, features []string, want int32) {
	door := newFakeDoor(t, nil)
	b := door.binding
	warmDials := len(door.lines(t, "dial"))
	const job = "job_cccccccccccccccccccccccc"
	const revisions = 6
	doc := func(revision int64) map[string]any {
		state := "RUNNING"
		if revision >= revisions {
			state = "SUCCEEDED"
		}
		return jobDoc(state, map[string]any{"job_id": job, "revision": revision, "terminal": revision >= revisions})
	}
	deadline := time.Now().Add(15 * time.Second)
	var bridges atomic.Int32
	stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !followerHello(t, conn, okReply(map[string]any{"features": features})) {
			return
		}
		var first map[string]any
		if ReadFrame(conn, &first) != nil {
			return
		}
		switch first["op"] {
		case "job.wait": // legacy: one wait, one answer, the channel ends
			WriteFrame(conn, okReply(map[string]any{"job": doc(NumInt(first["seen_revision"]) + 1)}))
			return
		case "job.wait.mux":
			if first["project"] != "proj" || WriteFrame(conn, okReply(map[string]any{"max_jobs": 2})) != nil {
				t.Errorf("bad mux opener %v", first)
				return
			}
		default:
			t.Errorf("unexpected first op %v", first)
			return
		}
		for {
			var wait map[string]any
			if ReadFrame(conn, &wait) != nil {
				return
			}
			if wait["op"] != "wait" || wait["job"] != job {
				t.Errorf("unexpected mux frame %v", wait)
				return
			}
			WriteFrame(conn, okReply(map[string]any{"id": wait["id"], "job": doc(NumInt(wait["seen_revision"]) + 1)}))
		}
	})
	t.Cleanup(stop)

	final, err := Follow(b, "proj", job, true)
	if err != nil || NumInt(final["revision"]) != revisions || !Truthy(final["terminal"]) {
		t.Fatalf("follow want terminal revision %d, got %v (%v)", revisions, final, err)
	}
	if b.waitMux != nil {
		t.Fatal("a follow's scope leaked onto the caller's binding")
	}
	dials, accepts := len(door.lines(t, "dial"))-warmDials, bridges.Load()
	t.Logf("%d revisions followed: %d ssh starts, %d door bridges", revisions, dials, accepts)
	if int32(dials) != want || accepts != want {
		t.Fatalf("a follow of %d revisions started %d ssh clients and %d door bridges; want %d each", revisions, dials, accepts, want)
	}
}

func fixtureWait(job string, seen int64) Request {
	return Request{Op: "job.wait", Fields: map[string]any{
		"project": "proj", "job": job, "seen_revision": seen, "timeout_ms": waitTimeoutMS,
	}}
}

func TestFollowersReconnectSpreadAfterFabdRestart(t *testing.T) {
	const followers, terminalAt = 6, 4
	const windowMS, leadMS = 600, 100
	door := newFakeDoor(t, map[string]any{"follow_reconnect_window_ms": windowMS, "follow_reconnect_lead_ms": leadMS})
	b := door.binding
	var drawMu sync.Mutex
	var windows []time.Duration
	// Each draw is a distinct slice of its window, so the arrivals say whether the drawn wait was slept.
	t.Cleanup(SetReconnectDraw(func(window time.Duration) time.Duration {
		drawMu.Lock()
		defer drawMu.Unlock()
		k := len(windows)
		windows = append(windows, window)
		return window * time.Duration(k%followers) / followers
	}))
	jobs := make([]string, followers)
	for i := range jobs {
		jobs[i] = fmt.Sprintf("job_%024d", i)
	}
	leadJob := jobs[0]
	doc := func(job string, revision int64) map[string]any {
		state, kind := "RUNNING", "TEST"
		if revision >= terminalAt {
			state = "SUCCEEDED"
		}
		if job == leadJob {
			kind = "LAND"
		}
		return jobDoc(state, map[string]any{"job_id": job, "kind": kind, "revision": revision, "terminal": revision >= terminalAt})
	}
	var mu sync.Mutex
	restarted := make(chan struct{})
	var restartAt time.Time
	parked := 0
	arrivals := map[string]time.Time{}
	// answer is one wait's reply; false parks it until every follower is parked, then the restart cuts them all.
	answer := func(job string, seen int64) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		if seen == 1 && restartAt.IsZero() {
			if parked++; parked == followers {
				restartAt = time.Now()
				close(restarted)
			}
			return nil, false
		}
		if _, ok := arrivals[job]; !ok && seen == 1 {
			arrivals[job] = time.Now()
		}
		return doc(job, seen+1), true
	}
	deadline := time.Now().Add(20 * time.Second)
	var bridges atomic.Int32
	stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !followerHello(t, conn, okReply(map[string]any{"features": []string{WaitMuxFeature, WaitMuxFollowFeature}})) {
			return
		}
		var first map[string]any
		if ReadFrame(conn, &first) != nil {
			return
		}
		if first["op"] == "job.wait" { // legacy: one wait on this channel
			if reply, ok := answer(Str(first["job"]), NumInt(first["seen_revision"])); ok {
				WriteFrame(conn, okReply(map[string]any{"job": reply}))
				return
			}
			select { // the restart drops this channel
			case <-restarted:
			case <-done:
			}
			return
		}
		if first["op"] != "job.wait.mux" || WriteFrame(conn, okReply(map[string]any{"max_jobs": 2})) != nil {
			t.Errorf("bad first op %v", first)
			return
		}
		for {
			var wait map[string]any
			if ReadFrame(conn, &wait) != nil {
				return
			}
			reply, ok := answer(Str(wait["job"]), NumInt(wait["seen_revision"]))
			if !ok {
				select { // the restart drops this stream and every wait on it
				case <-restarted:
				case <-done:
				}
				return
			}
			WriteFrame(conn, okReply(map[string]any{"id": wait["id"], "job": reply}))
		}
	})
	t.Cleanup(stop)

	results := make(chan error, followers)
	for _, job := range jobs {
		go func() {
			final, err := Follow(b, "proj", job, true)
			if err == nil && (NumInt(final["revision"]) != terminalAt || !Truthy(final["terminal"])) {
				err = fmt.Errorf("%s ended at %v", job, final)
			}
			results <- err
		}()
	}
	for range jobs {
		select {
		case err := <-results:
			if err != nil {
				t.Fatal(err)
			}
		case <-time.After(time.Until(deadline)):
			t.Fatal("followers did not finish after the restart")
		}
	}
	drawMu.Lock()
	defer drawMu.Unlock()
	mu.Lock()
	defer mu.Unlock()
	var leads, normals int
	for _, w := range windows {
		switch w {
		case leadMS * time.Millisecond:
			leads++
		case windowMS * time.Millisecond:
			normals++
		default:
			t.Errorf("a reconnect drew over %s; want client.follow_reconnect_window_ms %d ms or its lead %d ms", w, windowMS, leadMS)
		}
	}
	if leads != 1 || normals != followers-1 {
		t.Fatalf("reconnect windows %v: want one lead (%d ms) and %d over the window (%d ms)", windows, leadMS, followers-1, windowMS)
	}
	var first, last time.Time
	for _, job := range jobs[1:] {
		at := arrivals[job]
		if first.IsZero() || at.Before(first) {
			first = at
		}
		if at.After(last) {
			last = at
		}
	}
	spread := last.Sub(first)
	t.Logf("restart at %s; %d followers back over %s; %d door bridges", restartAt.Format("15:04:05.000"), followers, spread, bridges.Load())
	if spread < windowMS*time.Millisecond/3 {
		t.Fatalf("followers came back within %s of each other; want them spread over the %d ms window", spread, windowMS)
	}
	if got := bridges.Load(); got != 2*followers {
		t.Fatalf("%d followers through one restart opened %d door bridges; want %d, one stream each before and after", followers, got, 2*followers)
	}
}

func okReply(fields map[string]any) map[string]any {
	out := map[string]any{"ok": true}
	for k, v := range fields {
		out[k] = v
	}
	return out
}

// jobDoc is a job.wait job document in state, with fields over it; SUCCEEDED carries exit_code 0.
func jobDoc(state string, fields map[string]any) map[string]any {
	doc := map[string]any{"job_id": "job_test", "state": state, "node": "node_test", "revision": 1, "terminal": false}
	if state == "SUCCEEDED" {
		doc["exit_code"] = 0
	}
	for k, v := range fields {
		doc[k] = v
	}
	return doc
}

func FakeSSH(args []string) int {
	opts := map[string]string{}
	stop := false
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-o":
			if i+1 < len(args) {
				key, value, _ := strings.Cut(args[i+1], "=")
				opts[key] = value
				i++
			}
		case "-p", "-F":
			i++
		case "-O":
			stop = i+1 < len(args) && args[i+1] == "stop"
			i++
		}
	}
	path := opts["ControlPath"]
	if logf, err := os.OpenFile(os.Getenv("FAKE_SSH_LOG"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600); err == nil {
		if stop {
			fmt.Fprintf(logf, "stop %s\n", path)
		} else {
			fmt.Fprintf(logf, "dial pid=%d path=%s\n", os.Getpid(), path)
		}
		logf.Close()
	}
	if stop {
		os.Remove(path)
		return 0
	}
	if opts["ControlMaster"] == "auto" && path != "" && path != "none" {
		if _, err := os.Stat(path); err != nil {
			if err := os.WriteFile(path, []byte("live"), 0o600); err != nil {
				fmt.Fprintln(os.Stderr, "fake ssh:", err)
				return 255
			}
		} else if fakeSharedRefused() {
			return 255 // a channel the door's sshd refused on a full master: ssh exits 255 at once and says nothing
		}
	}
	conn, err := net.Dial("unix", os.Getenv("FAKE_FABD"))
	if err != nil {
		fmt.Fprintln(os.Stderr, "ssh: connect to host door.example: Connection refused")
		return 255
	}
	go io.Copy(conn, os.Stdin)
	io.Copy(os.Stdout, conn)
	return 0
}

type fakeDoor struct {
	binding *Binding
	log     string
}

// newFakeDoor binds a gateway door whose ssh is FakeSSH (this test binary) and whose masters live in a scratch control
// directory; door names extra fields of fabd-client.json's gateway.
func newFakeDoor(t *testing.T, door map[string]any) *fakeDoor {
	t.Helper()
	base, err := os.MkdirTemp("/tmp", "fabc-ctl-") // a short root: a control path holds 107 bytes
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(base) })
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "id.pub"), []byte("ssh-ed25519 AAAAfixturekey fixture\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	gw := map[string]any{"host": "door.example", "port": 8724, "user": "u", "identity": "id", "known_hosts": "kh",
		"ssh_persist_s": 30, "ssh_connect_timeout_s": 2}
	for k, v := range door {
		gw[k] = v
	}
	data, _ := json.Marshal(map[string]any{"gateway": gw, "project": "proj"})
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), data, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO", PatienceEnv} {
		t.Setenv(name, "")
	}
	os.Unsetenv(PatienceEnv)
	log := filepath.Join(root, "ssh.log")
	t.Setenv("FABC_FAKE_SSH", "1")
	t.Setenv("FAKE_SSH_LOG", log)
	t.Setenv("FAKE_FABD", filepath.Join(root, "no-fabd.sock"))
	savedSSH, savedBase, savedRoute, savedUnit := sshPath, controlBase, routeSource, masterUnit
	sshPath, controlBase, masterUnit = os.Args[0], base, func() []string { return nil }
	routeSource = func(host, port string) string { return "wire" }
	t.Cleanup(func() { sshPath, controlBase, routeSource, masterUnit = savedSSH, savedBase, savedRoute, savedUnit })
	b, err := Bind(root)
	if err != nil {
		t.Fatalf("Bind: %v", err)
	}
	if b.Gateway == nil {
		t.Fatalf("binding has no gateway: %+v", b)
	}
	return &fakeDoor{binding: b, log: log}
}

func (d *fakeDoor) lines(t *testing.T, word string) []string {
	t.Helper()
	data, err := os.ReadFile(d.log)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		t.Fatal(err)
	}
	var out []string
	for _, line := range strings.Split(string(bytes.TrimSpace(data)), "\n") {
		if strings.HasPrefix(line, word+" ") {
			out = append(out, line)
		}
	}
	return out
}

// TestWaitMuxFollowRidesThroughAFullFabd: a follow's job.wait on the wait mux reads fabd refusing it as full
// (connectionsFull) as no answer, as CallFollowing's legacy read does, and asks again within
// client.follow_patience_s, whether the refusal answers the hello or a member wait (the per-principal count); the
// job.wait.mux opener's (fabd's wait pool full: AdmissionSlot.park) is TestWaitMuxFullRefusalIsNoAnswer's.
func TestWaitMuxFollowRidesThroughAFullFabd(t *testing.T) {
	full := map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"}
	principalFull := map[string]any{"ok": false, "error": "BACKPRESSURE",
		"detail": "stream.max_connections_per_principal: principal=fab held=64 limit=64 job=job_aaaaaaaaaaaaaaaaaaaaaaaa"}
	answerWait := func(t *testing.T, conn net.Conn, reply func(id any) map[string]any) bool {
		var doc map[string]any
		if err := ReadFrame(conn, &doc); err != nil || doc["op"] != "wait" || NumInt(doc["seen_revision"]) != 10 {
			t.Errorf("expected the member wait, got %v (%v)", doc, err)
			return false
		}
		return WriteFrame(conn, reply(doc["id"])) == nil
	}
	answer := func(id any) map[string]any {
		return okReply(map[string]any{"id": id, "job": map[string]any{"revision": 11}})
	}
	for _, tc := range []struct {
		name    string
		bridges int32
		serve   func(t *testing.T, conn net.Conn, session int32)
	}{
		{"hello", 3, func(t *testing.T, conn net.Conn, session int32) {
			if session <= 2 {
				followerHello(t, conn, full)
				return
			}
			if openFollowerFixture(t, conn) {
				answerWait(t, conn, answer)
			}
		}},
		{"member", 1, func(t *testing.T, conn net.Conn, session int32) {
			if !openFollowerFixture(t, conn) {
				return
			}
			for _, refusal := range []map[string]any{full, principalFull} {
				if !answerWait(t, conn, func(id any) map[string]any { return mergeID(refusal, id) }) {
					return
				}
			}
			answerWait(t, conn, answer)
			var more map[string]any
			ReadFrame(conn, &more) // hold the stream until the client closes it
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			b := newFakeDoor(t, nil).binding
			t.Cleanup(SetReconnectDraw(func(time.Duration) time.Duration { return time.Millisecond }))
			if err := b.EnableWaitMux("proj"); err != nil {
				t.Fatal(err)
			}
			deadline := time.Now().Add(8 * time.Second)
			var bridges, sessions atomic.Int32
			stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
				tc.serve(t, conn, sessions.Add(1))
			})
			t.Cleanup(stop)
			t.Cleanup(b.CloseWaitMux)
			ctx, cancel := context.WithDeadline(context.Background(), deadline)
			defer cancel()
			doc, err := CallFollowingContext(ctx, b, fixtureWait("job_aaaaaaaaaaaaaaaaaaaaaaaa", 10))
			job, _ := doc["job"].(map[string]any)
			if err != nil || NumInt(job["revision"]) != 11 {
				t.Fatalf("a full fabd is no answer to a follow: want the answer after two full refusals, got %v (%v)", doc, err)
			}
			if got := bridges.Load(); got != tc.bridges {
				t.Fatalf("expected %d door bridges, got %d", tc.bridges, got)
			}
		})
	}
}

// TestWaitMuxScopeLeavesAFullSubmitAnAnswer: the scope's follow retry is for reads; a submit on the same scoped binding
// that fabd refuses as full comes back as that refusal from one call (CallRetrying's own bounded backoff is the submit's).
func TestWaitMuxScopeLeavesAFullSubmitAnAnswer(t *testing.T) {
	b := newFakeDoor(t, nil).binding
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(6 * time.Second)
	var bridges atomic.Int32
	stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		followerHello(t, conn, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
	})
	t.Cleanup(stop)
	t.Cleanup(b.CloseWaitMux)
	_, err := callAnswered(b, Request{Op: "job.submit", Fields: map[string]any{"project": "proj"}}, "")
	if full := connectionsFull(err); full == nil {
		t.Fatalf("a full submit must stay fabd's answer, got %v", err)
	}
	if got := bridges.Load(); got != 1 {
		t.Fatalf("a refused submit is one call, got %d door bridges", got)
	}
}

func mergeID(doc map[string]any, id any) map[string]any {
	out := map[string]any{"id": id}
	for k, v := range doc {
		out[k] = v
	}
	return out
}

// fakeSharedRefused: FAKE_SSH_REFUSE_SHARED names a file holding how many more channels on a standing master the door
// refuses, as an sshd at MaxSessions does ("no more sessions"); each refusal takes one.
func fakeSharedRefused() bool {
	path := os.Getenv("FAKE_SSH_REFUSE_SHARED")
	if path == "" {
		return false
	}
	data, err := os.ReadFile(path)
	left, _ := strconv.Atoi(strings.TrimSpace(string(data)))
	if err != nil || left <= 0 {
		return false
	}
	return os.WriteFile(path, []byte(strconv.Itoa(left-1)), 0o600) == nil
}

// TestSharedChannelEndedBeforeHello: a channel on a standing shared master that ends before fabd's hello, ssh
// saying nothing, sent nothing. A read asks again at once on a connection of its own; a write stays one call, and
// its error says nothing was sent. The master is told to stop, never to exit: it keeps its other channels, and the
// next call makes a new one.
func TestSharedChannelEndedBeforeHello(t *testing.T) {
	door := newFakeDoor(t, nil)
	b := door.binding
	var bridges atomic.Int32
	stop := serveFollowerPeer(t, time.Now().Add(8*time.Second), &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !followerHello(t, conn, okReply(nil)) {
			return
		}
		var request map[string]any
		if ReadFrame(conn, &request) == nil {
			WriteFrame(conn, okReply(map[string]any{"said": request["op"]}))
		}
	})
	t.Cleanup(stop)
	if _, err := Call(b, Request{Op: "ping"}, "", 5*time.Second); err != nil {
		t.Fatalf("warm the shared master: %v", err)
	}
	refuse := filepath.Join(t.TempDir(), "refuse")
	t.Setenv("FAKE_SSH_REFUSE_SHARED", refuse)
	if err := os.WriteFile(refuse, []byte("1"), 0o600); err != nil {
		t.Fatal(err)
	}
	reply, err := Call(b, Request{Op: "job.list", Fields: map[string]any{"project": "proj"}}, "", 5*time.Second)
	if err != nil || reply["said"] != "job.list" {
		t.Fatalf("a read whose shared channel ended before hello must ask again on its own connection: %v (%v)", reply, err)
	}
	if _, err := Call(b, Request{Op: "admin.node.return", Fields: map[string]any{"node": "n1"}}, "", 5*time.Second); err != nil {
		t.Fatalf("the call after a full master makes a fresh one: %v", err)
	}
	if err := os.WriteFile(refuse, []byte("1"), 0o600); err != nil {
		t.Fatal(err)
	}
	_, err = Call(b, Request{Op: "admin.node.hold", Fields: map[string]any{"node": "n1"}}, "", 5*time.Second)
	var un *Unreachable
	if !errors.As(err, &un) || !un.Unsent || !un.SharedEnd || !strings.Contains(un.Msg, "nothing was sent") {
		t.Fatalf("a write whose shared channel ended before hello is one call that says nothing was sent, got %v", err)
	}
	if got := bridges.Load(); got != 3 {
		t.Fatalf("want the warm ping, the read's own connection and the write on a fresh master at fabd, got %d", got)
	}
	if own := door.lines(t, "dial"); len(own) != 5 {
		t.Fatalf("want 5 ssh starts (warm, refused read, its own connection, fresh master, refused write), got %d: %v", len(own), own)
	}
	if stops := door.lines(t, "stop"); len(stops) != 2 {
		t.Fatalf("want each full master retired once, got %v", stops)
	}
}
