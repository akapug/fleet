package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// The child half of the compute tests: serve a fab call against the release CURRENT_COMPUTE_RELEASE names, as runRouted does.
func TestCurrentComputeChild(t *testing.T) {
	release := os.Getenv("CURRENT_COMPUTE_RELEASE")
	if release == "" {
		return
	}
	args := strings.Split(os.Getenv("CURRENT_COMPUTE_ARGS"), "\x1f")
	verb := "fab " + args[0]
	table := &routeTable{Routes: map[string]string{verb: routeNew}, Wraps: map[string]string{"fab status": bindHopFile}}
	serve(release, table, "fab", verb, routeDomain{}, args)
	os.Exit(3) // serve returned: the call was declined, never handed on
}

func currentComputeRelease(t *testing.T, fabclient bool) (string, string) {
	t.Helper()
	release := t.TempDir()
	record := filepath.Join(t.TempDir(), "argv")
	if err := os.MkdirAll(filepath.Join(release, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(release, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	catalog := `{"keys":{"fabd_route.unknown_exit":{"type":"int","default":90,"min":1,"max":255}}}`
	if err := os.WriteFile(filepath.Join(release, "fleetd", "defaults.json"), []byte(catalog), 0o644); err != nil {
		t.Fatal(err)
	}
	stub := func(name, mark string) {
		body := "#!/bin/sh\n{ echo " + mark + "; for a in \"$@\"; do echo \"$a\"; done; } >" + record + "\n"
		if err := os.WriteFile(filepath.Join(release, "bin", name), []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	stub("fabc", "PYTHON")
	stub("fabc-client", "PRIOR")
	if fabclient {
		stub("fabclient", "CURRENT")
	}
	return release, record
}

func serveChild(t *testing.T, release string, env []string, args ...string) (string, int) {
	t.Helper()
	cmd := exec.Command(os.Args[0], "-test.run=^TestCurrentComputeChild$")
	cmd.Env = append(append(os.Environ(), env...), "CURRENT_COMPUTE_RELEASE="+release, "CURRENT_COMPUTE_ARGS="+strings.Join(args, "\x1f"))
	out, _ := cmd.CombinedOutput()
	return string(out), cmd.ProcessState.ExitCode()
}

func TestComputeCallsPriorSentToPythonRunCurrentFabClientAndTheRestStayCompiled(t *testing.T) {
	bound := []string{"FABD_CLIENT_ROOT=/nonexistent/client-root", "FABD_SOCKET="}
	tree := "0123456789abcdef0123456789abcdef01234567"
	for _, c := range []struct {
		env  []string
		line []string
		mark string
	}{
		{bound, []string{"test", "--tree", tree, "--min-core-speed", "0.5", "--", "true"}, "CURRENT"},
		{bound, []string{"test", "--input", "/x", "--", "true"}, "CURRENT"},
		{bound, []string{"test", "--artifact", "out", "--", "true"}, "CURRENT"},
		{bound, []string{"test", "--patch", "-", "--", "true"}, "CURRENT"},
		{bound, []string{"test", "--patch=-", "--", "true"}, "CURRENT"},
		{bound, []string{"test", "--", "true", "--patch=-"}, "PRIOR"},
		{append(bound, "FAB_MIN_CORE_SPEED=0.5"), []string{"test", "--", "true"}, "CURRENT"},
		{bound, []string{"status", "--waits"}, "CURRENT"},
		{[]string{"FABD_CLIENT_ROOT=", "FABD_SOCKET=", "FABD_TOKEN_FILE=", "FABD_PROJECT=", "FABD_REPO=", "FAB_HOME=" + t.TempDir()},
			[]string{"status", "--pass-overs", "--json", "--client-root", "/nonexistent/client-root"}, "CURRENT"},
		{bound, []string{"test", "--tree", tree, "--", "true"}, "PRIOR"},
		{bound, []string{"status"}, "PRIOR"},
		{bound, []string{"status", "job_0123456789abcdef01234567"}, "PRIOR"},
		{bound, []string{"kill", "job_0123456789abcdef01234567"}, "PRIOR"},
		{bound, []string{"artifacts", "job_0123456789abcdef01234567"}, "PRIOR"},
		{bound, []string{"capacity", "--json"}, "PRIOR"},
		{nil, []string{"test", "--help"}, "PRIOR"},
		{nil, []string{"kill", "-h"}, "PRIOR"},
		{nil, []string{"vitest", "--help"}, "PRIOR"},
	} {
		release, record := currentComputeRelease(t, true)
		out, code := serveChild(t, release, c.env, c.line...)
		got, err := os.ReadFile(record)
		if err != nil {
			t.Fatalf("fab %v: nothing ran (exit %d): %s", c.line, code, out)
		}
		want := c.mark + "\n" + strings.Join(c.line, "\n") + "\n"
		if string(got) != want || code != 0 {
			t.Fatalf("fab %v: ran %q (exit %d, %s), want %q", c.line, got, code, out, want)
		}
	}
}

func TestWithoutCurrentFabClientThePythonOnlyCallKeepsPriorsAnswer(t *testing.T) {
	release, record := currentComputeRelease(t, false)
	out, _ := serveChild(t, release, []string{"FABD_CLIENT_ROOT=/nonexistent/client-root"}, "test", "--min-core-speed", "0.5", "--", "true")
	if got, _ := os.ReadFile(record); !strings.HasPrefix(string(got), "PYTHON\n") || !strings.Contains(out, "runs the Python client") {
		t.Fatalf("ran %q: %s", got, out)
	}
}

// P1-1: fab status --waits --window-min 30 --until 1700000000 carries flag values, not two positional job words, so
// namesAJob returns false and an unbound computeServe routes it to nodeRead -> bin/fabclient instead of exit 2.
func TestStatusWaitsWindowFlagsAreNotJobNames(t *testing.T) {
	if namesAJob([]string{"status", "--waits", "--window-min", "30", "--until", "1700000000"}) {
		t.Fatal("namesAJob treated --window-min / --until values as job names")
	}
	if !namesAJob([]string{"status", "--job", "job_0123456789abcdef01234567"}) {
		t.Fatal("namesAJob missed --job")
	}
	if !namesAJob([]string{"status", "proj", "job_0123456789abcdef01234567"}) {
		t.Fatal("namesAJob missed second positional job word")
	}
}

// P1-2: computeAsksHelp stays on bin/fabc-client (even with status --waits or FAB_MIN_CORE_SPEED), and
// FAB_MIN_CORE_SPEED only moves compute dispatch verbs (test, run, build) onto bin/fabclient.
func TestComputeRoutingEdgeCases(t *testing.T) {
	withSpeed := []string{"FABD_CLIENT_ROOT=/nonexistent/client-root", "FABD_SOCKET=", "FAB_MIN_CORE_SPEED=0.5"}
	onlySpeed := []string{"FAB_MIN_CORE_SPEED=0.5"}
	jobID := "job_0123456789abcdef01234567"
	for _, c := range []struct {
		env  []string
		line []string
		mark string
	}{
		{withSpeed, []string{"test", "--", "true"}, "CURRENT"},
		{withSpeed, []string{"run", "--", "true"}, "CURRENT"},
		{withSpeed, []string{"build", "--", "true"}, "CURRENT"},
		{withSpeed, []string{"test", "--", "--help"}, "CURRENT"},
		{withSpeed, []string{"status", "--waits", "--window-min", "30", "--until", "1700000000"}, "CURRENT"},
		{withSpeed, []string{"status"}, "PRIOR"},
		{withSpeed, []string{"kill", jobID}, "PRIOR"},
		{withSpeed, []string{"artifacts", jobID}, "PRIOR"},
		{withSpeed, []string{"capacity", "--json"}, "PRIOR"},
		{withSpeed, []string{"nodes"}, "PRIOR"},
		{withSpeed, []string{"job", "get", jobID}, "PRIOR"},
		{withSpeed, []string{"job", "log", jobID, "--offset", "7"}, "PRIOR"},
		{nil, []string{"log", jobID}, "CURRENT"},
		{nil, []string{"tail", jobID, "-f"}, "CURRENT"},
		{nil, []string{"job", "log", jobID, "--offset", "7", "--follow"}, "CURRENT"},
		{withSpeed, []string{"jest", "--", "true"}, "PRIOR"},
		{withSpeed, []string{"js", "--", "true"}, "PRIOR"},
		{withSpeed, []string{"vitest", "--", "true"}, "PRIOR"},
		{onlySpeed, []string{"test", "--help"}, "PRIOR"},
		{onlySpeed, []string{"run", "-h"}, "PRIOR"},
		{nil, []string{"status", "--waits", "--help"}, "PRIOR"},
		{onlySpeed, []string{"status", "--waits", "--help"}, "PRIOR"},
	} {
		release, record := currentComputeRelease(t, true)
		out, code := serveChild(t, release, c.env, c.line...)
		got, err := os.ReadFile(record)
		if err != nil {
			t.Fatalf("fab %v: nothing ran (exit %d): %s", c.line, code, out)
		}
		want := c.mark + "\n" + strings.Join(c.line, "\n") + "\n"
		if string(got) != want || code != 0 {
			t.Fatalf("fab %v: ran %q (exit %d, %s), want %q", c.line, got, code, out, want)
		}
	}
}

// P1-3: routes unbuilt checks bin/fabclient presence for native compute verbs and currentFabClientVerb (fab book).
func TestUnbuiltChecksCurrentFabClient(t *testing.T) {
	table := &routeTable{Routes: map[string]string{"fab test": routeNew, "fab status": routeNew, "fab book": routeNew}}
	withBoth, _ := currentComputeRelease(t, true)
	if rows := table.unbuilt(withBoth); len(rows) != 0 {
		t.Fatalf("release with bin/fabc-client and bin/fabclient reported unbuilt: %+v", rows)
	}
	withoutCurrent, _ := currentComputeRelease(t, false)
	rows := table.unbuilt(withoutCurrent)
	if len(rows) != 3 {
		t.Fatalf("release without bin/fabclient: got %+v, want 3 unbuilt rows", rows)
	}
	for _, row := range rows {
		if row.Reason != "no executable "+currentFabClient {
			t.Fatalf("unexpected unbuilt row %+v, want reason %q", row, "no executable "+currentFabClient)
		}
	}
}

func TestFabBookRoutesToCurrentFabClientBoundUnboundAndHelp(t *testing.T) {
	bound := []string{"FABD_CLIENT_ROOT=/nonexistent/client-root", "FABD_SOCKET="}
	unbound := []string{"FABD_CLIENT_ROOT=", "FABD_SOCKET=", "FABD_TOKEN_FILE=", "FABD_PROJECT=", "FABD_REPO="}
	for _, c := range []struct {
		env  []string
		line []string
		mark string
	}{
		{bound, []string{"book", "host-a", "end", "--id", "b1796800000-12ab34"}, "CURRENT"},
		{bound, []string{"book", "host-a", "end", "--holder", "builder-seat", "--force", "--why", "reclaim", "--by", "builder-seat"}, "CURRENT"},
		{bound, []string{"book", "host-a", "yield", "--id", "b1796800000-12ab34", "--why", "land"}, "CURRENT"},
		{bound, []string{"book", "list", "--ended", "--hours", "24"}, "CURRENT"},
		{bound, []string{"book", "host-a", "purpose", "--id", "b1796800000-12ab34", "cards=b70-0"}, "CURRENT"},
		{bound, []string{"book", "list"}, "CURRENT"},
		{unbound, []string{"book", "host-a", "end", "--id", "b1796800000-12ab34", "--client-root", "/nonexistent/client-root"}, "CURRENT"},
		{unbound, []string{"book", "--help"}, "CURRENT"},
		{bound, []string{"whoami"}, "PRIOR"},
		{bound, []string{"maint"}, "PRIOR"},
		{bound, []string{"gc", "host-a"}, "PRIOR"},
	} {
		release, record := currentComputeRelease(t, true)
		out, code := serveChild(t, release, c.env, c.line...)
		got, err := os.ReadFile(record)
		if err != nil {
			t.Fatalf("fab %v: nothing ran (exit %d): %s", c.line, code, out)
		}
		want := c.mark + "\n" + strings.Join(c.line, "\n") + "\n"
		if string(got) != want || code != 0 {
			t.Fatalf("fab %v: ran %q (exit %d, %s), want %q", c.line, got, code, out, want)
		}
	}

	// Unbound computeBind path (`bindHop` -> `computeBind` -> `fabClientBinary`): resolve --project demo and exec bin/fabclient.
	const fabCatalog = `{"keys":{"fabd.route":{"type":"choice","scope":"project","default":"test","choices":["test","land"]},"fabd.client_root":{"type":"text","scope":"project","default":"","empty_ok":true},"fabd.box_client_root":{"type":"text","default":"","empty_ok":true}}}`
	fabHome := t.TempDir()
	clientDir := filepath.Join(fabHome, "demo", "fabd-client")
	if err := os.MkdirAll(clientDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(clientDir, "fabd-client.json"), []byte("{}"), 0o600); err != nil {
		t.Fatal(err)
	}
	bindEnv := append(append([]string{}, unbound...), "FAB_HOME="+fabHome, "FLEET_HOME="+fabHome)
	for _, c := range []struct {
		line []string
		mark string
	}{
		{[]string{"book", "host-a", "end", "--id", "b1796800000-12ab34", "--project", "demo"}, "CURRENT"},
		{[]string{"book", "list", "--ended", "--hours", "12", "--project", "demo"}, "CURRENT"},
		{[]string{"maint", "reboot", "host-a", "--ack-drop", "fleet-foo.service", "--project", "demo"}, "CURRENT"},
		{[]string{"whoami", "--project", "demo"}, "PRIOR"},
	} {
		release, record := currentComputeRelease(t, true)
		if err := os.WriteFile(filepath.Join(release, "fleetd", "fab-defaults.json"), []byte(fabCatalog), 0o644); err != nil {
			t.Fatal(err)
		}
		out, code := serveChild(t, release, bindEnv, c.line...)
		got, err := os.ReadFile(record)
		if err != nil {
			t.Fatalf("unbound fab %v: nothing ran (exit %d): %s", c.line, code, out)
		}
		want := c.mark + "\n" + strings.Join(c.line, "\n") + "\n"
		if string(got) != want || code != 0 {
			t.Fatalf("unbound fab %v: ran %q (exit %d, %s), want %q", c.line, got, code, out, want)
		}
	}

	// Release without bin/fabclient falls back cleanly to bin/fabc-client.
	release, record := currentComputeRelease(t, false)
	line := []string{"book", "host-a", "end", "--id", "b1796800000-12ab34"}
	out, code := serveChild(t, release, bound, line...)
	got, err := os.ReadFile(record)
	if err != nil {
		t.Fatalf("fallback fab %v: nothing ran (exit %d): %s", line, code, out)
	}
	want := "PRIOR\n" + strings.Join(line, "\n") + "\n"
	if string(got) != want || code != 0 {
		t.Fatalf("fallback fab %v: ran %q (exit %d, %s), want %q", line, got, code, out, want)
	}
}

func TestPostPinFlagsRouteToCurrentFabClientAndPlainCallsStayCompiled(t *testing.T) {
	bound := []string{"FABD_CLIENT_ROOT=/nonexistent/client-root", "FABD_SOCKET="}
	jobID := "job_0123456789abcdef01234567"
	tree := "0123456789abcdef0123456789abcdef01234567"

	for _, c := range []struct {
		line []string
		mark string
	}{
		// The pinned client silently ignores --pass-overs and returns ordinary status.
		{[]string{"status", "--pass-overs", "--json"}, "CURRENT"},
		{[]string{"status", "--window-min", "30", "--pass-overs", "--job", jobID}, "CURRENT"},
		{[]string{"status", "--", "--pass-overs"}, "PRIOR"},

		// 1. fab job list --submitted-by, --before, --json
		{[]string{"job", "list", "--submitted-by", "fleet/seat"}, "CURRENT"},
		{[]string{"job", "list", "--submitted-by=fleet/seat"}, "CURRENT"},
		{[]string{"job", "list", "--before", "42"}, "CURRENT"},
		{[]string{"job", "list", "--before=42"}, "CURRENT"},
		{[]string{"job", "list", "--json"}, "CURRENT"},
		{[]string{"job", "list", "--running", "--limit", "5", "--submitted-by", "fleet/seat", "--before", "42", "--json"}, "CURRENT"},
		{[]string{"job", "list"}, "PRIOR"},
		{[]string{"job", "list", "--running", "--limit", "5"}, "PRIOR"},
		{[]string{"job", "top", jobID, "--json"}, "PRIOR"},
		{[]string{"job", "list", "--json", "--help"}, "PRIOR"},

		// 2. fab job cancel --reason
		{[]string{"job", "cancel", jobID, "--reason", "superseded"}, "CURRENT"},
		{[]string{"job", "cancel", jobID, "--reason=superseded"}, "CURRENT"},
		{[]string{"job", "cancel", "--reason", "superseded", jobID}, "CURRENT"},
		{[]string{"job", "cancel", jobID}, "PRIOR"},
		{[]string{"job", "cancel", jobID, "--reason", "superseded", "--help"}, "PRIOR"},

		// 3. fab kill --reason
		{[]string{"kill", jobID, "--reason", "superseded"}, "CURRENT"},
		{[]string{"kill", jobID, "--reason=superseded"}, "CURRENT"},
		{[]string{"kill", "host-a", jobID, "--reason", "superseded"}, "CURRENT"},
		{[]string{"kill", jobID}, "PRIOR"},
		{[]string{"kill", jobID, "--reason", "superseded", "-h"}, "PRIOR"},

		// 4. fab test|build|run --isolated-network, --no-snapshot, --snapshot, --repo-id
		{[]string{"test", "--isolated-network", "none", "--", "true"}, "CURRENT"},
		{[]string{"test", "--isolated-network=none", "--", "true"}, "CURRENT"},
		{[]string{"build", "--isolated-network", "none", "--", "true"}, "CURRENT"},
		{[]string{"run", "--isolated-network=none", "--", "true"}, "CURRENT"},
		{[]string{"test", "--no-snapshot", "--", "true"}, "CURRENT"},
		{[]string{"build", "--no-snapshot", "--", "true"}, "CURRENT"},
		{[]string{"run", "--no-snapshot", "--", "true"}, "CURRENT"},
		{[]string{"test", "--snapshot", "--", "true"}, "CURRENT"},
		{[]string{"build", "--snapshot", "--", "true"}, "CURRENT"},
		{[]string{"run", "--snapshot", "--", "true"}, "CURRENT"},
		{[]string{"test", "--repo-id", "demo", "--", "true"}, "CURRENT"},
		{[]string{"test", "--repo-id=demo", "--", "true"}, "CURRENT"},
		{[]string{"test", "--tree", tree, "--", "true"}, "PRIOR"},
		{[]string{"build", "--", "true"}, "PRIOR"},
		{[]string{"run", "--", "true"}, "PRIOR"},
		{[]string{"test", "--", "echo", "--isolated-network", "none", "--no-snapshot", "--snapshot", "--repo-id", "demo"}, "PRIOR"},
		{[]string{"test", "--isolated-network", "none", "--help"}, "PRIOR"},

		// 5. fab agreement --repo-id
		{[]string{"agreement", "publish", "--file", "/tmp/a.json", "--repo-id", "demo"}, "CURRENT"},
		{[]string{"agreement", "publish", "--file", "/tmp/a.json", "--repo-id=demo"}, "CURRENT"},
		{[]string{"agreement", "publish", "--file", "/tmp/a.json", "--fabd-repo", "demo"}, "PRIOR"},
		{[]string{"agreement", "publish", "--repo-id", "demo", "--help"}, "PRIOR"},

		// 6. fab maint reboot --ack-drop
		{[]string{"maint", "reboot", "host-a", "--when-idle", "--ack-drop", "fleet-foo.service"}, "CURRENT"},
		{[]string{"maint", "reboot", "host-a", "--when-idle", "--ack-drop=fleet-foo.service"}, "CURRENT"},
		{[]string{"maint", "reboot", "host-a", "--ack-drop", "fleet-foo.service"}, "CURRENT"},
		{[]string{"maint", "--client-root", "/nonexistent/client-root", "reboot", "host-a", "--ack-drop", "fleet-foo.service"}, "CURRENT"},
		{[]string{"maint", "reboot", "host-a", "--when-idle", "--reason", "kernel"}, "PRIOR"},
		{[]string{"maint", "reboot", "host-a", "cancel"}, "PRIOR"},
		{[]string{"maint", "reboot", "--ack-drop", "fleet-foo.service", "--help"}, "PRIOR"},
		{[]string{"maint", "host-a", "1", "--", "reboot", "--ack-drop", "fleet-foo.service"}, "PRIOR"},
	} {
		release, record := currentComputeRelease(t, true)
		out, code := serveChild(t, release, bound, c.line...)
		got, err := os.ReadFile(record)
		if err != nil {
			t.Fatalf("fab %v: nothing ran (exit %d): %s", c.line, code, out)
		}
		want := c.mark + "\n" + strings.Join(c.line, "\n") + "\n"
		if string(got) != want || code != 0 {
			t.Fatalf("fab %v: ran %q (exit %d, %s), want %q", c.line, got, code, out, want)
		}
	}

	// Fallback on releases without bin/fabclient: every post-pin flag family stays on bin/fabc-client.
	for _, line := range [][]string{
		{"job", "list", "--submitted-by", "fleet/seat"},
		{"job", "cancel", jobID, "--reason", "superseded"},
		{"kill", jobID, "--reason", "superseded"},
		{"test", "--isolated-network", "none", "--", "true"},
		{"agreement", "publish", "--file", "/tmp/a.json", "--repo-id", "demo"},
		{"maint", "reboot", "host-a", "--ack-drop", "fleet-foo.service"},
	} {
		release, record := currentComputeRelease(t, false)
		out, code := serveChild(t, release, bound, line...)
		got, err := os.ReadFile(record)
		if err != nil {
			t.Fatalf("fallback fab %v: nothing ran (exit %d): %s", line, code, out)
		}
		want := "PRIOR\n" + strings.Join(line, "\n") + "\n"
		if string(got) != want || code != 0 {
			t.Fatalf("fallback fab %v: ran %q (exit %d, %s), want %q", line, got, code, out, want)
		}
	}
}
