package main

import (
	"strings"
	"testing"
)

func TestATestNameAndACommandIsRefusedBeforeAnythingIsShipped(t *testing.T) {
	repo := makeGitRepo(t)
	const probe = "deploy/edge-staging/test-net-probe.py"
	addProgram(t, repo, probe, "#!/bin/sh\nexit 0\n")
	c := &canned{t: t, jobID: "job_name_and_cmd", project: "proj_env"}
	s := setupEnv(t, c.handle)

	stderr, code := captureStderr(t, []string{"test", probe, "--repo", repo, "--", "bash", "-c", "echo hi"})
	if code == 0 {
		t.Fatalf("the call went on: exit %d", code)
	}
	for _, op := range s.Seen() {
		if op.Op == "job.submit" {
			t.Fatalf("a job was submitted: %v", op.Fields)
		}
	}
	for _, want := range []string{
		probe + " names a test and the words after -- are a command: take one",
		"fab test " + probe + " runs that test",
		"fab test -- bash -c 'echo hi' runs the command",
		"Nothing was submitted",
	} {
		if !strings.Contains(stderr, want) {
			t.Fatalf("said %q, want it to hold %q", stderr, want)
		}
	}
}

func TestTheTwoSingleFormsStillGo(t *testing.T) {
	repo := makeGitRepo(t)
	const probe = "deploy/edge-staging/test-net-probe.py"
	addProgram(t, repo, probe, "#!/bin/sh\nexit 0\n")
	for _, args := range [][]string{
		{"test", "--repo", repo, "--quiet", "--detach", "--", probe},
		{"test", "--repo", repo, "--quiet", "--detach", "--", "bash", "-c", "echo hi"},
	} {
		c := &canned{t: t, jobID: "job_one_form", project: "proj_env"}
		s := setupEnv(t, c.handle)
		stderr, code := captureStderr(t, args)
		if code != 0 {
			t.Fatalf("%v exit = %d: %s", args, code, stderr)
		}
		submits := 0
		for _, op := range s.Seen() {
			if op.Op == "job.submit" {
				submits++
			}
		}
		if submits != 1 {
			t.Fatalf("%v submitted %d jobs, want 1 (%s)", args, submits, stderr)
		}
	}
}
