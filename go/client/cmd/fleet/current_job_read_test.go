package main

import (
	"os"
	"strings"
	"testing"
)

func TestJobReadThisClientMissesRunsCurrentFabClient(t *testing.T) {
	home := t.TempDir()
	env := []string{"FAB_HOME=" + home, "FLEET_HOME=" + home, "HOME=" + home,
		"FABD_CLIENT_ROOT=", "FABD_SOCKET=", "FABD_TOKEN_FILE=", "FABD_PROJECT=", "FABD_REPO="}
	job := "job_0123456789abcdef01234567"
	for _, line := range [][]string{{"job", "get", job}, {"kill", job}, {"job", "wait", job}, {"job", "log", job}, {"status", "--job", job}} {
		release, record := currentComputeRelease(t, true)
		out, code := serveChild(t, release, env, line...)
		got, err := os.ReadFile(record)
		want := "CURRENT\n" + strings.Join(line, "\n") + "\n"
		if err != nil || string(got) != want || code != 0 {
			t.Fatalf("fab %v: ran %q (exit %d, %s), want %q", line, got, code, out, want)
		}
	}
	release, record := currentComputeRelease(t, false)
	out, code := serveChild(t, release, env, "job", "get", job)
	if got, err := os.ReadFile(record); err == nil || code != 90 || !strings.Contains(out, "UNKNOWN: no enrolled fabd client root could read "+job) {
		t.Fatalf("without bin/fabclient: ran %q (exit %d): %s", got, code, out)
	}
}
