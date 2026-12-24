package main

import (
	"reflect"
	"testing"
)

// --exclude-host joins FAB_EXCLUDE_HOSTS as placement.exclude_hosts on every compute verb; FAB_AVOID_HOSTS is its own field.
// danger: false-green: the flag is dropped on its way and the job runs on the node it excludes
func TestExcludeHostFlagAndAvoidReachTheSubmit(t *testing.T) {
	for _, verb := range []string{"test", "build", "run"} {
		repo := makeGitRepo(t)
		s := setupEnv(t, (&canned{t: t, jobID: "job_excl", project: "proj_env"}).handle)
		t.Setenv("FAB_EXCLUDE_HOSTS", "node-c")
		t.Setenv("FAB_AVOID_HOSTS", "node-d")
		if code := run([]string{verb, "--repo", repo, "--quiet", "--detach", "--exclude-host", "node-b,node-a", "--exclude-host", "node-c", "--", "true"}); code != 0 {
			t.Fatalf("%s: exit = %d", verb, code)
		}
		submitted := false
		for _, request := range s.Seen() {
			if request.Op != "job.submit" {
				continue
			}
			submitted = true
			placement, _ := request.Fields["placement"].(map[string]any)
			if !reflect.DeepEqual(placement["exclude_hosts"], []any{"node-a", "node-b", "node-c"}) || !reflect.DeepEqual(placement["avoid_hosts"], []any{"node-d"}) {
				t.Fatalf("%s: placement = %v", verb, placement)
			}
		}
		if !submitted {
			t.Fatalf("%s: no job.submit", verb)
		}
	}
	repo := makeGitRepo(t)
	setupEnv(t, (&canned{t: t, jobID: "job_excl", project: "proj_env"}).handle)
	if code := run([]string{"test", "--repo", repo, "--quiet", "--exclude-host", ",", "--", "true"}); code == 0 {
		t.Fatal("an --exclude-host that names no node was accepted")
	}
}
