package main

import (
	"testing"
	"time"
)

// drainServer answers node.drain as fabd does for one drained node: the generation it holds, the running jobs left,
// and the drain settings; job.submit and job.get answer one canary ending canaryState.
func drainServer(t *testing.T, gen string, running []any, canaryState string) func(string, map[string]any) map[string]any {
	return drainServerKind(t, gen, "drain", running, canaryState)
}

// drainServerKind is drainServer for a hold of that kind (drain, maintain or red).
func drainServerKind(t *testing.T, gen, kind string, running []any, canaryState string) func(string, map[string]any) map[string]any {
	return func(op string, fields map[string]any) map[string]any {
		// An older fabd still names a probe: a return runs none, so one that would fail keeps no node held.
		settings := map[string]any{"node.drain_wait_s": 60, "node.drain_poll_s": 1, "node.return_probe": []any{"false", "{node}"},
			"node.return_canary_command": []any{"bash", "-c", "true"}, "node.return_canary_cores": 1, "node.return_canary_wait_s": 60}
		switch op {
		case "node.drain":
			switch fields["action"] {
			case "drain", "maintain", "status", "red-hold":
				return map[string]any{"ok": true, "node": fields["node"], "gen": gen, "running": running, "settings": settings,
					"hold": map[string]any{"holder": "root", "gen": gen, "kind": kind, "reason": "ram"}}
			case "return":
				if fields["gen"] != gen {
					t.Fatalf("return sent generation %v, holding %s", fields["gen"], gen)
				}
				return map[string]any{"ok": true, "released": true}
			}
		case "job.submit":
			if fields["drain_canary"] != gen || fields["placement"].(map[string]any)["host"] != "box-a" {
				t.Fatalf("canary submit = %+v", fields)
			}
			return map[string]any{"ok": true, "job": "job_canary"}
		case "job.get":
			return map[string]any{"ok": true, "job": map[string]any{"terminal": true, "state": canaryState, "exit_code": 0}}
		}
		t.Fatalf("unexpected op %s %+v", op, fields)
		return nil
	}
}

func noSleep(t *testing.T) {
	t.Helper()
	old := nodeSleep
	nodeSleep = func(time.Duration) {}
	t.Cleanup(func() { nodeSleep = old })
}

// A failed canary leaves the node held; a succeeded one returns it under the generation that holds it, and nothing
// else is asked before.
func TestNodeReturnNeedsASucceededCanary(t *testing.T) {
	for _, tc := range []struct {
		state    string
		returned bool
	}{{"FAILED", false}, {"SUCCEEDED", true}} {
		t.Run(tc.state, func(t *testing.T) {
			s := setupEnv(t, drainServer(t, "d1-aa", nil, tc.state))
			noSleep(t)
			code := run([]string{"node", "return", "box-a"})
			sent := false
			for _, one := range s.Seen() {
				sent = sent || (one.Op == "node.drain" && one.Fields["action"] == "return")
			}
			if sent != tc.returned || (code == 0) != tc.returned {
				t.Fatalf("canary %s: exit %d, return sent %v", tc.state, code, sent)
			}
		})
	}
}

// A return naming a generation that no longer holds the node is refused before anything runs.
func TestNodeReturnStaleGenerationRefused(t *testing.T) {
	s := setupEnv(t, drainServer(t, "d2-bb", nil, "SUCCEEDED"))
	noSleep(t)
	if code := run([]string{"node", "return", "box-a", "--gen", "d1-aa"}); code == 0 {
		t.Fatal("a stale generation returned the node")
	}
	if len(s.Seen()) != 1 {
		t.Fatalf("a stale return sent %+v", s.Seen())
	}
}

func TestNodeReturnOfAHoldUnderTheTopAsksNoCanary(t *testing.T) {
	status := map[string]any{"ok": true, "node": "box-a", "gen": "d1-aa", "running": []any{},
		"settings": map[string]any{"node.drain_wait_s": 60, "node.drain_poll_s": 1},
		"hold":     map[string]any{"holder": "seat-a", "gen": "d1-aa", "kind": "drain", "reason": "owner: seat-a's window"},
		"holds": []any{
			map[string]any{"holder": "seat-a", "gen": "d1-aa", "kind": "drain", "reason": "owner: seat-a's window"},
			map[string]any{"holder": "seat-b", "gen": "d1-bb", "kind": "drain", "reason": "ram swap"},
		}}
	server := func(op string, fields map[string]any) map[string]any {
		switch op {
		case "node.drain":
			if fields["action"] == "status" {
				return status
			}
			if fields["action"] == "return" {
				if fields["gen"] != "d1-bb" || fields["canary_job"] != "none" {
					t.Fatalf("under-hold return = %+v", fields)
				}
				return map[string]any{"ok": true, "released": true}
			}
		case "job.submit", "job.get":
			t.Fatalf("an under-hold return must not canary: %s %+v", op, fields)
		}
		t.Fatalf("unexpected op %s %+v", op, fields)
		return nil
	}
	s := setupEnv(t, server)
	if code := run([]string{"node", "return", "box-a", "--gen", "d1-bb"}); code != 0 {
		t.Fatalf("under-hold return exit %d", code)
	}
	sent := false
	for _, one := range s.Seen() {
		if one.Op == "node.drain" && one.Fields["action"] == "return" {
			sent = true
		}
	}
	if !sent {
		t.Fatalf("no return reached fabd: %+v", s.Seen())
	}
}

// drain sends its action and reason, and with nothing running says the node is drained.
func TestNodeDrainSendsTheHold(t *testing.T) {
	s := setupEnv(t, drainServer(t, "d1-aa", nil, "SUCCEEDED"))
	noSleep(t)
	if code := run([]string{"node", "maintain", "box-a", "--reason", "new RAM"}); code != 0 {
		t.Fatalf("maintain exit %d", code)
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Fields["action"] != "maintain" || seen[0].Fields["reason"] != "new RAM" || seen[0].Fields["node"] != "box-a" {
		t.Fatalf("seen = %+v", seen)
	}
	if code := run([]string{"node", "drain", "box-a", "--red-hold", "--reason", "node-red: gate", "--no-wait"}); code != 0 {
		t.Fatalf("red hold exit %d", code)
	}
	seen = s.Seen()
	if len(seen) != 2 || seen[1].Op != "node.drain" || seen[1].Fields["action"] != "red-hold" || seen[1].Fields["reason"] != "node-red: gate" {
		t.Fatalf("selective hold must not send an ordinary drain: %+v", seen)
	}
}

// A submit made under FAB_DRAIN_CANARY carries it, so a check run by hand passes the drain as that generation's canary
// (a field the caller set is never replaced).
func TestASubmitUnderFabDrainCanaryIsThatDrainsCanary(t *testing.T) {
	t.Setenv(drainCanaryEnv, "d1-aa")
	if got := withDrainCanary(map[string]any{})["drain_canary"]; got != "d1-aa" {
		t.Fatalf("a submit under %s carries drain_canary %v", drainCanaryEnv, got)
	}
	if got := withDrainCanary(map[string]any{"drain_canary": "d0-own"})["drain_canary"]; got != "d0-own" {
		t.Fatalf("withDrainCanary replaced the caller's drain_canary: %v", got)
	}
	t.Setenv(drainCanaryEnv, "")
	if _, set := withDrainCanary(map[string]any{})["drain_canary"]; set {
		t.Fatal("a submit with no FAB_DRAIN_CANARY carries drain_canary")
	}
}

// A land row, or a row with no land field (a fabd that names none), still keeps it held, and any other hold waits
// on every job.
func TestNodeReturnOfARedHoldWaitsOnlyOnLandWork(t *testing.T) {
	ordinary := func(job string) map[string]any {
		return map[string]any{"job": job, "state": "RUNNING", "project": "p", "by": "b", "cores": 2, "land": false}
	}
	for _, tc := range []struct {
		name, kind string
		running    []any
		returned   bool
	}{
		{"red, ordinary work only", "red", []any{ordinary("job_a"), ordinary("job_b")}, true},
		{"red, a land row", "red", []any{ordinary("job_a"), map[string]any{"job": "job_g", "state": "RUNNING", "land": true}}, false},
		{"red, a row with no land field", "red", []any{map[string]any{"job": "job_o", "state": "RUNNING"}}, false},
		{"drain, ordinary work", "drain", []any{ordinary("job_a"), ordinary("job_b")}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := setupEnv(t, drainServerKind(t, "d1-aa", tc.kind, tc.running, "SUCCEEDED"))
			noSleep(t)
			code := run([]string{"node", "return", "box-a"})
			sent := false
			for _, one := range s.Seen() {
				sent = sent || (one.Op == "node.drain" && one.Fields["action"] == "return")
			}
			if (code == 0) != tc.returned || sent != tc.returned {
				t.Fatalf("%s: exit %d, return sent %v", tc.name, code, sent)
			}
		})
	}
}
