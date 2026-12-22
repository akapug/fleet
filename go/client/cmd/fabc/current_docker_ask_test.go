package main

import "testing"

// TestFabDockerFlagAsksForTheSocket: `fab test|build|run --docker` is the ask the fabd reads as the submit key "docker"
// (rust/crates/fleetd-fab/src/server.rs resolve_and_authorize_sandbox_caps). A project with fab.docker_requires_ask on
// gives a job the node's docker socket only when it asks, so before this flag the `fab` its seats run had no way to ask
// ("fab: unknown argument(s): --docker") and no project could turn the setting on. A job that does not ask sends no key.
func TestFabDockerFlagAsksForTheSocket(t *testing.T) {
	for _, c := range []struct {
		line []string
		want bool // the submit carries "docker": true; false: it carries no "docker" key at all
	}{
		{[]string{"test", "--docker", "--", "true"}, true},
		{[]string{"build", "--docker", "--", "make"}, true},
		{[]string{"run", "--docker", "--", "true"}, true},
		{[]string{"test", "--", "true"}, false},
	} {
		repo := makeGitRepo(t)
		s := setupEnv(t, (&canned{t: t, jobID: "job_docker", project: "proj_env"}).handle)
		argv := append([]string{c.line[0], "--repo", repo, "--quiet", "--key", "fabc-docker-fixture"}, c.line[1:]...)
		if code := run(argv); code != 0 {
			t.Fatalf("%v: exit = %d", c.line, code)
		}
		submitted := false
		for _, request := range s.Seen() {
			if request.Op != "job.submit" {
				continue
			}
			submitted = true
			v, ok := request.Fields["docker"]
			if c.want && v != true {
				t.Fatalf("%v: docker = %v (present %v), want true", c.line, v, ok)
			}
			if !c.want && ok {
				t.Fatalf("%v: a job that does not ask carried docker = %v", c.line, v)
			}
		}
		if !submitted {
			t.Fatalf("%v: no job.submit", c.line)
		}
	}
	// --docker is a boolean flag: a value after it is refused, never read as the job's ask.
	repo := makeGitRepo(t)
	setupEnv(t, (&canned{t: t, jobID: "job_docker", project: "proj_env"}).handle)
	if code := run([]string{"test", "--repo", repo, "--quiet", "--docker=yes", "--", "true"}); code == 0 {
		t.Fatal("--docker=yes must be refused, not read")
	}
}
