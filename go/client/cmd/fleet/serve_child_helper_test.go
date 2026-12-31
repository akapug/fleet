package main

import (
	"os"
	"os/exec"
	"strings"
	"testing"
)

// TestComputeChild is the child half of the compute tests: serve a fab call against the release COMPUTE_RELEASE names.
func TestComputeChild(t *testing.T) {
	release := os.Getenv("COMPUTE_RELEASE")
	if release == "" {
		return
	}
	args := strings.Split(os.Getenv("COMPUTE_ARGS"), "\x1f")
	verb := "fab " + args[0]
	table := &routeTable{Routes: map[string]string{verb: routeNew}, Wraps: map[string]string{"fab status": bindHopFile}}
	serve(release, table, "fab", verb, routeDomain{}, args)
	os.Exit(3) // serve returned: the call was declined, never handed on
}

// serveChild runs the test binary as a child with COMPUTE_RELEASE and COMPUTE_ARGS set.
func serveChild(t *testing.T, release string, env []string, args ...string) (string, int) {
	t.Helper()
	cmd := exec.Command(os.Args[0], "-test.run=^TestComputeChild$")
	cmd.Env = append(append(os.Environ(), env...), "COMPUTE_RELEASE="+release, "COMPUTE_ARGS="+strings.Join(args, "\x1f"))
	out, _ := cmd.CombinedOutput()
	return string(out), cmd.ProcessState.ExitCode()
}
