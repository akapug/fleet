package main

import (
	"reflect"
	"testing"
)

// fleet/682: the seat's FAB_EXCLUDE_HOSTS must ride a native `fab test`
// submit as placement.exclude_hosts, read exactly as fabd/client.py reads it.
func TestExcludeHostsReadsLikeThePythonClient(t *testing.T) {
	for raw, want := range map[string][]string{
		"":                            {},
		" , ":                         {},
		"bravo":                       {"bravo"},
		"bravo,charlie  bravo\talpha": {"alpha", "bravo", "charlie"},
	} {
		if got := excludeHosts(raw); !reflect.DeepEqual(got, want) {
			t.Fatalf("excludeHosts(%q)=%v want %v", raw, got, want)
		}
	}
}

func submittedPlacement(t *testing.T, exclude string) (map[string]any, bool) {
	t.Helper()
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_excl", project: "proj_env"}
	s := setupEnv(t, c.handle)
	t.Setenv("FAB_EXCLUDE_HOSTS", exclude)
	if code := run([]string{"test", "--repo", repo, "--quiet", "--detach", "--", "true"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			placement, ok := request.Fields["placement"].(map[string]any)
			return placement, ok
		}
	}
	t.Fatal("no native submit")
	return nil, false
}

func TestExcludeHostsReachesNativeSubmit(t *testing.T) {
	placement, ok := submittedPlacement(t, "charlie, alpha")
	if !ok {
		t.Fatal("submit carried no placement although FAB_EXCLUDE_HOSTS names hosts")
	}
	got, _ := placement["exclude_hosts"].([]any)
	if len(got) != 2 || got[0] != "alpha" || got[1] != "charlie" {
		t.Fatalf("placement.exclude_hosts=%v", placement["exclude_hosts"])
	}
}

func TestNoExcludeHostsSendsNoPlacement(t *testing.T) {
	if placement, ok := submittedPlacement(t, ""); ok {
		t.Fatalf("an unset FAB_EXCLUDE_HOSTS still sent placement %v", placement)
	}
}
