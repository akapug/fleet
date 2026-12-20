package main

import (
	"fmt"
	"slices"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestFoldModulesPastTheArgvBound(t *testing.T) {
	var names []string
	for i := 0; i < 20; i++ {
		names = append(names, fmt.Sprintf("tests.test_m%03d", i))
	}
	head := []string{"python3.14", "-m", "tests"}
	cases := []struct {
		name    string
		command []string
		want    []string
	}{
		{"past the bound", append(slices.Clone(head), names...), append(slices.Clone(head), "--modules", strings.Join(names, " "))},
		{"within the bound", append(slices.Clone(head), names[:3]...), append(slices.Clone(head), names[:3]...)},
		{"another runner", append([]string{"python3.14", "-m", "unittest"}, names...), append([]string{"python3.14", "-m", "unittest"}, names...)},
		{"a flag among the names", append(append(slices.Clone(head), "-v"), names...), append(append(slices.Clone(head), "-v"), names...)},
	}
	for _, c := range cases {
		if got := foldModules(c.command, 10); !slices.Equal(got, c.want) {
			t.Errorf("%s: foldModules = %q, want %q", c.name, got, c.want)
		}
	}
	if fabd.ShippedArgvItems() < 64 {
		t.Fatalf("ShippedArgvItems = %d, want fabd/defaults.json's operation.max_argv_items", fabd.ShippedArgvItems())
	}
}

func TestSubmitFoldsLargeTestsModuleListIntoOneModulesWord(t *testing.T) {
	bound := fabd.ShippedArgvItems()
	var names []string
	for i := 0; i < bound+5; i++ {
		names = append(names, fmt.Sprintf("tests.test_m%04d", i))
	}
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_fold", project: "proj_env"}
	s := setupEnv(t, c.handle)
	argv := append([]string{"test", "--repo", repo, "--quiet", "--detach", "--", "python3.14", "-m", "tests"}, names...)
	if code := run(argv); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	var submitted []string
	for _, req := range s.Seen() {
		if req.Op == "job.submit" {
			raw, ok := req.Fields["argv"].([]any)
			if !ok {
				t.Fatalf("argv field = %T %v", req.Fields["argv"], req.Fields["argv"])
			}
			for _, item := range raw {
				submitted = append(submitted, item.(string))
			}
		}
	}
	want := []string{"python3.14", "-m", "tests", "--modules", strings.Join(names, " ")}
	if !slices.Equal(submitted, want) {
		t.Fatalf("submitted command len=%d got=%q want=%q", len(submitted), submitted[:min(5, len(submitted))], want[:4])
	}
}
