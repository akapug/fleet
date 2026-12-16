package main

import (
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// The job-path `fab land` text names an unobserved whole-command qualification before LANDED; an observed land says nothing extra.
func TestRunLandTextNamesWholeCommandQualification(t *testing.T) {
	for _, kind := range []string{"WHOLE_COMMAND_SUCCEEDED", ""} {
		t.Run(map[string]string{"WHOLE_COMMAND_SUCCEEDED": "whole", "": "observed"}[kind], func(t *testing.T) {
			repo := makeGitRepo(t)
			c := &canned{t: t, jobID: "job_land", project: "proj_env"}
			land := map[string]any{"target_ref": "refs/heads/main"}
			if kind != "" {
				land["qualification_kind"], land["test_execution"] = kind, "not-observed"
			}
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "job.wait" || op == "job.get" {
					return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED",
						map[string]any{"job_id": fields["job"], "tip": "abc", "land": land, "revision": 9})}
				}
				return c.handle(op, fields)
			})
			text, code := captureStdout(t, []string{"land", "--ref", "HEAD", "--repo", repo, "--quiet", "--key", "land-whole"})
			if code != 0 || !strings.Contains(text, "LANDED abc on refs/heads/main") {
				t.Fatalf("fab land = %q exit %d", text, code)
			}
			said := strings.Contains(text, "qualification WHOLE_COMMAND_SUCCEEDED (tests not observed)\nLANDED")
			if said != (kind != "") || strings.Contains(text, "TESTS_PASSED") {
				t.Fatalf("fab land qualification line = %q (kind %q)", text, kind)
			}
		})
	}
}
