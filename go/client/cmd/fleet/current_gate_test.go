package main

import "testing"

// fab gate's run, joins, imports and reconcile are the front's: one cli.run carrying the words, never a release script.
func TestFabGateRunsGoToTheFront(t *testing.T) {
	answers := []map[string]any{{"ok": true, "data": map[string]any{"lines": []string{}, "notes": []string{"fab-gate: RECEIPT IMPORTED and READ BACK"}, "rc": 0}}}
	path, requests := attemptFront(t, answers)
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	answer, err := landServiceCall(path, []string{"gate", "run", "--detach"})
	if err != nil || answer.RC != 0 {
		t.Fatalf("answer %+v err %v", answer, err)
	}
	req := <-requests
	words, _ := req["words"].([]any)
	if req["op"] != "cli.run" || len(words) != 3 || words[0] != "gate" || words[1] != "run" {
		t.Fatalf("the gate asked %v", req)
	}
	if cwd, _ := req["cwd"].(string); cwd == "" {
		t.Fatal("the gate's ask carries no cwd: the front could not find the checkout")
	}
}

func TestFabGateListAndShowStayTheCompiledClients(t *testing.T) {
	for _, args := range [][]string{{"list"}, {"list", "--json"}, {"show", "abc"}} {
		if !gateReadsLedger(args) {
			t.Fatalf("%v went to the front", args)
		}
	}
	for _, args := range [][]string{{}, {"run"}, {"--join", "job_x"}, {"reconcile"}, {"import", "x"}, {"--help"}} {
		if gateReadsLedger(args) {
			t.Fatalf("%v stayed in the client", args)
		}
	}
}
