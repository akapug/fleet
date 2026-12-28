package main

import (
	"reflect"
	"testing"
)

func TestExpectFromEnvReadsLikeThePythonClient(t *testing.T) {
	for _, c := range []struct {
		wall, times, speeds string
		want                map[string]any
	}{
		{"", "2", "", nil},
		{"0", "2", "a=1", nil},
		{"soon", "", "", nil},
		{"312.4", "", "", map[string]any{"wall_s": 312}},
		{"312.5", "1.5", "", map[string]any{"wall_s": 312, "replace_x_milli": 1500}},
		{"9", "-1", "", map[string]any{"wall_s": 9}},
		{"9", "2", "node-d=0.18, node-g=0.3725 bad node-s=-1 x=1_0 node-l=0 node-o=.55 -a=1",
			map[string]any{"wall_s": 9, "replace_x_milli": 2000,
				"speeds_milli": map[string]any{"node-d": 180, "node-g": 372, "node-o": 550}}},
	} {
		if got := expectFromEnv(c.wall, c.times, c.speeds); !reflect.DeepEqual(got, c.want) {
			t.Fatalf("expectFromEnv(%q, %q, %q)=%v want %v", c.wall, c.times, c.speeds, got, c.want)
		}
	}
}

func TestExpectReachesNativeSubmit(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_expect", project: "proj_env"}
	s := setupEnv(t, c.handle)
	t.Setenv("FAB_EXPECT_S", "120")
	t.Setenv("FAB_REPLACE_X", "2")
	if code := run([]string{"test", "--repo", repo, "--quiet", "--detach", "--", "true"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			ask, _ := request.Fields["expect"].(map[string]any)
			if ask["wall_s"] != float64(120) || ask["replace_x_milli"] != float64(2000) {
				t.Fatalf("expect=%v", request.Fields["expect"])
			}
			return
		}
	}
	t.Fatal("no native submit")
}

// A detached submit's id is all its caller has of the job.
func TestADetachedSubmitSaysItsJobAloneOnStdout(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_detached", project: "proj_env"}
	setupEnv(t, c.handle)
	for _, flags := range [][]string{{"--quiet", "--detach"}, {"--detach"}} {
		argv := append(append([]string{"test", "--repo", repo}, flags...), "--", "true")
		if code, out, errs := captureLogCommand(t, argv...); code != 0 || out != "job_detached\n" {
			t.Fatalf("%v: exit %d, stdout %q, stderr %q", flags, code, out, errs)
		}
	}
}
