package main

import (
	"os"
	"path/filepath"
	"strings"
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
		settings := map[string]any{"node.drain_wait_s": 60, "node.drain_poll_s": 1, "node.return_probe": []any{"probe", "{node}"},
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

func fakeProbe(t *testing.T, exit int) *[][]string {
	t.Helper()
	ran := &[][]string{}
	old := nodeProbe
	nodeProbe = func(argv []string, gen string) (int, error) {
		*ran = append(*ran, append(argv, "gen="+gen))
		return exit, nil
	}
	t.Cleanup(func() { nodeProbe = old })
	oldSleep := nodeSleep
	nodeSleep = func(time.Duration) {}
	t.Cleanup(func() { nodeSleep = oldSleep })
	return ran
}

// A failed probe leaves the node held: no canary is placed and no return reaches fabd.
func TestNodeReturnProbeFailureLeavesTheHold(t *testing.T) {
	s := setupEnv(t, drainServer(t, "d1-aa", nil, "SUCCEEDED"))
	ran := fakeProbe(t, 3)
	if code := run([]string{"node", "return", "box-a"}); code == 0 {
		t.Fatal("a failed probe returned the node")
	}
	if len(*ran) != 1 || (*ran)[0][1] != "box-a" {
		t.Fatalf("probe ran %v", *ran)
	}
	for _, one := range s.Seen() {
		if one.Op == "job.submit" || (one.Op == "node.drain" && one.Fields["action"] == "return") {
			t.Fatalf("after a failed probe the client sent %s %+v", one.Op, one.Fields)
		}
	}
}

// A failed canary leaves the node held; a succeeded one returns it under the generation that holds it.
func TestNodeReturnNeedsASucceededCanary(t *testing.T) {
	for _, tc := range []struct {
		state    string
		returned bool
	}{{"FAILED", false}, {"SUCCEEDED", true}} {
		t.Run(tc.state, func(t *testing.T) {
			s := setupEnv(t, drainServer(t, "d1-aa", nil, tc.state))
			fakeProbe(t, 0)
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
	ran := fakeProbe(t, 0)
	if code := run([]string{"node", "return", "box-a", "--gen", "d1-aa"}); code == 0 {
		t.Fatal("a stale generation returned the node")
	}
	if len(*ran) != 0 || len(s.Seen()) != 1 {
		t.Fatalf("a stale return ran the probe %v or sent %+v", *ran, s.Seen())
	}
}

func TestNodeReturnOfAHoldUnderTheTopAsksNoProbeOrCanary(t *testing.T) {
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
			t.Fatalf("an under-hold return must not probe or canary: %s %+v", op, fields)
		}
		t.Fatalf("unexpected op %s %+v", op, fields)
		return nil
	}
	s := setupEnv(t, server)
	ran := fakeProbe(t, 0)
	if code := run([]string{"node", "return", "box-a", "--gen", "d1-bb"}); code != 0 {
		t.Fatalf("under-hold return exit %d", code)
	}
	if len(*ran) != 0 {
		t.Fatalf("the probe ran for a hold under the top: %v", *ran)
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
	fakeProbe(t, 0)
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

// The probe runs as the drain's own generation, so the fab jobs it submits pass the drain as that generation's canary,
// and a submit made under FAB_DRAIN_CANARY carries it (a field the caller set is never replaced).
func TestNodeReturnProbeJobsPassAsTheCanary(t *testing.T) {
	setupEnv(t, drainServer(t, "d1-aa", nil, "SUCCEEDED"))
	ran := fakeProbe(t, 0)
	if code := run([]string{"node", "return", "box-a"}); code != 0 {
		t.Fatalf("return exit %d", code)
	}
	if len(*ran) != 1 || (*ran)[0][len((*ran)[0])-1] != "gen=d1-aa" {
		t.Fatalf("probe ran %v, want it run as generation d1-aa", *ran)
	}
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

// The env the front's hop or caller leaves on fabc (FABD_CLIENT_ROOT, FABD_SOCKET, FABD_TOKEN_FILE, FABD_PROJECT,
// FABD_REPO, FABD_DIALECT, FABD_EXIT_UNKNOWN) must not reach the probe: inheriting FABD_CLIENT_ROOT or FABD_SOCKET
// makes `fab HOST ...` read itself as bound and skip the hop (REFUSED "missing or empty 'host'"); dropping only the
// root while keeping FABD_PROJECT/FABD_REPO (set by computeBind for box-root projects) or FABD_TOKEN_FILE triggers
// refuseUnbound's partial-binding refusal (exit 2). nodeProbe drops all of them before laying on FAB_FORCE=1 and
// FAB_DRAIN_CANARY=<gen>, while preserving unrelated caller env.
func TestNodeReturnProbeEnvBindsLikeAPlainShell(t *testing.T) {
	// This call's own bind still needs a readable fabd-client.json under FABD_CLIENT_ROOT; setupEnv also sets
	// FABD_SOCKET, FABD_TOKEN_FILE, FABD_PROJECT and FABD_REPO, which win over its fields.
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), []byte("{}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FABD_CLIENT_ROOT", root)
	t.Setenv("FABD_DIALECT", "runner")
	t.Setenv("FABD_EXIT_UNKNOWN", "90")
	t.Setenv("FAB_FORCE", "0")
	t.Setenv(drainCanaryEnv, "d0-stale")
	t.Setenv("PROBE_KEEP_ME", "ok")
	envFile := filepath.Join(t.TempDir(), "probe.env")
	inner := drainServer(t, "d1-aa", nil, "SUCCEEDED")
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		reply := inner(op, fields)
		if op == "node.drain" {
			if settings, ok := reply["settings"].(map[string]any); ok {
				settings["node.return_probe"] = []any{"sh", "-c", "env > \"$1\"", "probe", envFile}
			}
		}
		return reply
	})
	if code := run([]string{"node", "return", "box-a"}); code != 0 {
		t.Fatalf("return exit %d", code)
	}
	raw, err := os.ReadFile(envFile)
	if err != nil {
		t.Fatalf("the probe wrote no env file: %v", err)
	}
	env := map[string]string{}
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		name, value, _ := strings.Cut(line, "=")
		env[name] = value
	}
	for _, name := range []string{
		"FABD_CLIENT_ROOT", "FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO",
		"FABD_DIALECT", "FABD_EXIT_UNKNOWN",
	} {
		if value, set := env[name]; set {
			t.Fatalf("the probe inherited %s=%s: its own `fab HOST` submit either skips the hop or trips refuseUnbound", name, value)
		}
	}
	if env["FAB_FORCE"] != "1" || env[drainCanaryEnv] != "d1-aa" {
		t.Fatalf("probe env has FAB_FORCE=%q %s=%q, want FAB_FORCE=1 %s=d1-aa",
			env["FAB_FORCE"], drainCanaryEnv, env[drainCanaryEnv], drainCanaryEnv)
	}
	if env["PROBE_KEEP_ME"] != "ok" {
		t.Fatalf("probe env dropped unrelated PROBE_KEEP_ME=%q, want ok", env["PROBE_KEEP_ME"])
	}
	// Also verify probeEnv itself emits each mark once even when the caller had stale values.
	forceCount, canaryCount := 0, 0
	for _, kv := range probeEnv("d1-aa") {
		name, _, _ := strings.Cut(kv, "=")
		if name == "FAB_FORCE" {
			forceCount++
		}
		if name == drainCanaryEnv {
			canaryCount++
		}
	}
	if forceCount != 1 || canaryCount != 1 {
		t.Fatalf("probeEnv emitted FAB_FORCE=%d %s=%d entries, want 1 each", forceCount, drainCanaryEnv, canaryCount)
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
			ran := fakeProbe(t, 0)
			code := run([]string{"node", "return", "box-a"})
			sent := false
			for _, one := range s.Seen() {
				sent = sent || (one.Op == "node.drain" && one.Fields["action"] == "return")
			}
			if (code == 0) != tc.returned || sent != tc.returned || (len(*ran) == 1) != tc.returned {
				t.Fatalf("%s: exit %d, return sent %v, probe ran %v", tc.name, code, sent, *ran)
			}
		})
	}
}
