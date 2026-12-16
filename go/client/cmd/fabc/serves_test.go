package main

import (
	"os/exec"
	"reflect"
	"strings"
	"testing"
)

// F8d (task/12590): `fab test --serves NAME=VALUE` reaches fabd as the submit's `serves` object, the shape
// fabd/server.py _serves validates and fabd/client.py serves_words builds: land_base/land_head fold into serves.land, and
// the seat, session and lane the caller did not name come from this process's env and branch.
func submittedServes(t *testing.T, branch string, words ...string) (map[string]any, bool) {
	t.Helper()
	repo := makeGitRepo(t)
	checkout := []string{"-C", repo, "checkout", "-q", "--detach"} // no branch: no lane to name
	if branch != "" {
		checkout = []string{"-C", repo, "checkout", "-q", "-b", branch}
	}
	if out, err := exec.Command("git", checkout...).CombinedOutput(); err != nil {
		t.Fatalf("git checkout: %v\n%s", err, out)
	}
	c := &canned{t: t, jobID: "job_serves", project: "proj_env"}
	s := setupEnv(t, c.handle)
	argv := append([]string{"test", "--repo", repo, "--quiet", "--detach"}, words...)
	if code := run(append(argv, "--", "true")); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			serves, ok := request.Fields["serves"].(map[string]any)
			return serves, ok
		}
	}
	t.Fatal("no native submit")
	return nil, false
}

func TestServesFlagReachesTheSubmittedJob(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-env")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "session-env")
	base, head := strings.Repeat("a", 40), strings.Repeat("b", 40)
	serves, ok := submittedServes(t, "lane/serves",
		"--serves", "seat=keeper", "--serves", "pass=keeper-p1", "--serves", "land_base="+base, "--serves", "land_head="+head)
	if !ok {
		t.Fatal("the submit carried no serves although --serves named fields")
	}
	want := map[string]any{"seat": "keeper", "session": "session-env", "lane": "lane/serves", "pass": "keeper-p1",
		"land": map[string]any{"base": base, "head": head}}
	if !reflect.DeepEqual(serves, want) {
		t.Fatalf("serves=%v want %v", serves, want)
	}
}

func TestServesDefaultsFromEnvAndBranchAndIsAbsentWhenNothingIsKnown(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	if serves, ok := submittedServes(t, ""); ok {
		t.Fatalf("a detached HEAD with no seat or session still sent serves %v", serves)
	}
	t.Setenv("FLEET_CHAT_NAME", "seat-env")
	serves, ok := submittedServes(t, "lane/x")
	if !ok || !reflect.DeepEqual(serves, map[string]any{"seat": "seat-env", "lane": "lane/x"}) {
		t.Fatalf("serves=%v (sent %v)", serves, ok)
	}
}

func TestServesRefusesAMalformedWordBeforeSubmitting(t *testing.T) {
	for _, words := range [][]string{{"--serves", "seat"}, {"--serves", "=x"}, {"--serves", "seat="},
		{"--serves", "land_base=" + strings.Repeat("a", 40)}} {
		repo := makeGitRepo(t)
		c := &canned{t: t, jobID: "job_serves", project: "proj_env"}
		s := setupEnv(t, c.handle)
		argv := append(append([]string{"test", "--repo", repo, "--quiet", "--detach"}, words...), "--", "true")
		if code := run(argv); code != 1 {
			t.Fatalf("%v exit=%d want 1", words, code)
		}
		for _, request := range s.Seen() {
			if request.Op == "job.submit" {
				t.Fatalf("%v submitted %v", words, request.Fields)
			}
		}
	}
}

// An older fabd that does not know `serves` refuses it as UNKNOWN_FIELD and admits nothing: the client submits once more
// without it (submitRetrying), so a newer client never fails against an older server.
func TestOlderServerRefusingServesGetsOneSubmitWithoutIt(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_old", project: "proj_env"}
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if _, present := fields["serves"]; op == "job.submit" && present {
			return map[string]any{"ok": false, "error": "UNKNOWN_FIELD", "detail": "serves"}
		}
		return c.handle(op, fields)
	})
	code := run([]string{"test", "--repo", repo, "--quiet", "--detach", "--serves", "seat=s", "--", "true"})
	var submits []map[string]any
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			submits = append(submits, r.Fields)
		}
	}
	if code != 0 || len(submits) != 2 || submits[0]["serves"] == nil {
		t.Fatalf("refused serves: exit=%d submits=%v", code, submits)
	}
	if _, present := submits[1]["serves"]; present {
		t.Fatalf("the retry still carried serves: %v", submits[1])
	}
}
