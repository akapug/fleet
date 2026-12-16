package main

import "testing"

// Synthetic metadata only: no provider activation or credential values.
func TestRunSecretNamesAreExplicitSubmitMetadata(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_sub", project: "proj_env"}
	s := setupEnv(t, c.handle)
	if code := run([]string{"run", "--repo", repo, "--quiet", "--key", "fabc-secret-fixture", "--secret", "TOKEN", "--secret", "SECOND", "--", "true"}); code != 0 {
		t.Fatalf("run exit = %d", code)
	}
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			names, ok := request.Fields["secrets"].([]any)
			if !ok || len(names) != 2 || names[0] != "TOKEN" || names[1] != "SECOND" {
				t.Fatalf("secret names = %v", request.Fields["secrets"])
			}
			return
		}
	}
	t.Fatal("no job.submit")
}
