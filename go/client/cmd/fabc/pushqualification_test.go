package main

import (
	"encoding/json"
	"testing"
)

func TestPushQualificationReachesNativeSubmit(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_push", project: "proj_env"}
	s := setupEnv(t, c.handle)
	scope := `{"v":1,"base":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}`
	if code := run([]string{"test", "--repo", repo, "--quiet", "--detach", "--push-qualification-json", scope}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	found := false
	for _, request := range s.Seen() {
		if request.Op != "job.submit" {
			continue
		}
		found = true
		raw, err := json.Marshal(request.Fields["push_qualification"])
		if err != nil || string(raw) != `{"base":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","v":1}` {
			t.Fatalf("push scope=%s error=%v", raw, err)
		}
		if _, present := request.Fields["argv"]; present {
			t.Fatalf("caller supplied argv: %v", request.Fields)
		}
	}
	if !found {
		t.Fatal("no native submit")
	}
}

func TestPushQualificationCompactReadReachesJobOwner(t *testing.T) {
	c := &canned{t: t, jobID: "job_push", project: "proj_env"}
	s := setupEnv(t, c.handle)
	if code := run([]string{"job", "get", "job_push", "--push-qualification-only"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	found := false
	for _, request := range s.Seen() {
		if request.Op == "job.get" {
			found = true
			if request.Fields["push_qualification_only"] != true {
				t.Fatalf("read fields=%v", request.Fields)
			}
		}
	}
	if !found {
		t.Fatal("no native job read")
	}
}
