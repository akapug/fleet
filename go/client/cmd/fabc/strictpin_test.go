package main

import "testing"

// Pin preference (fabd/testoptions.rst): a --host pin is a preference fabd overrides after node.pin_patience_s;
// --strict WHY makes it hard and rides the submit as placement.strict, as fabd/client.py sends it.
func submittedArgs(t *testing.T, args ...string) (map[string]any, int) {
	t.Helper()
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_strict", project: "proj_env"}
	s := setupEnv(t, c.handle)
	t.Setenv("FAB_EXCLUDE_HOSTS", "")
	code := run(append(append([]string{"test", "--repo", repo, "--quiet", "--detach"}, args...), "--", "true"))
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			placement, _ := request.Fields["placement"].(map[string]any)
			return placement, code
		}
	}
	return nil, code
}

func TestStrictPinCarriesItsReason(t *testing.T) {
	placement, code := submittedArgs(t, "--host", "node-a", "--strict", "hardware A/B")
	if code != 0 || placement["host"] != "node-a" || placement["strict"] != "hardware A/B" {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

func TestPlainPinSendsNoStrict(t *testing.T) {
	placement, code := submittedArgs(t, "--host", "node-a")
	if _, ok := placement["strict"]; code != 0 || ok {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

func TestStrictWithoutHostIsRefusedBeforeSubmit(t *testing.T) {
	placement, code := submittedArgs(t, "--strict", "why")
	if code == 0 || placement != nil {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
}

// Pin fallback (fabd/testoptions.rst): under node.pin_fallback queue a --host pin waits for its node; --fallback lets
// this job's pin move after node.pin_patience_s and rides the submit as placement.fallback, as fabd/client.py sends it.
func TestFallbackRidesThePin(t *testing.T) {
	placement, code := submittedArgs(t, "--host", "node-a", "--fallback")
	if code != 0 || placement["host"] != "node-a" || placement["fallback"] != true {
		t.Fatalf("exit=%d placement=%v", code, placement)
	}
	placement, code = submittedArgs(t, "--host", "node-a")
	if _, ok := placement["fallback"]; code != 0 || ok {
		t.Fatalf("a plain pin sent fallback: exit=%d placement=%v", code, placement)
	}
}

func TestFallbackWithoutHostOrWithStrictIsRefusedBeforeSubmit(t *testing.T) {
	for _, args := range [][]string{{"--fallback"}, {"--host", "node-a", "--strict", "A/B", "--fallback"}} {
		placement, code := submittedArgs(t, args...)
		if code == 0 || placement != nil {
			t.Fatalf("%v: exit=%d placement=%v", args, code, placement)
		}
	}
}
