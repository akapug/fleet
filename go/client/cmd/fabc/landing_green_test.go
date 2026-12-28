package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)


// landingSettings writes <fleet home>/_global/settings.json's two land.next keys.
func landingSettings(t *testing.T, fleetHome string, on []string, projects []string) {
	t.Helper()
	dir := filepath.Join(fleetHome, "_global")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	doc, _ := json.Marshal(map[string]any{"land.next.on": on, "land.next.projects": projects})
	if err := os.WriteFile(filepath.Join(dir, "settings.json"), doc, 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestLandingGreenNamesTimeAndCommand(t *testing.T) {
	line := fabd.LandingGreen(map[string]any{
		"finished_at": 1767225600.0,
		"argv":        []any{"cargo", "test", "-p", "fabclient"},
	})
	want := "green at 2026-01-01T00:00:00Z by cargo test -p fabclient; main runs the rest behind your landing: fleet land enter"
	if line != want {
		t.Fatalf("landingGreen = %q, want %q", line, want)
	}
	// finished_ms wins when the doc carries it.
	line = fabd.LandingGreen(map[string]any{
		"finished_ms": json.Number("1767225600123"),
		"argv":        []any{"make", "check"},
	})
	if !strings.HasPrefix(line, "green at 2026-01-01T00:00:00Z by make check;") {
		t.Fatalf("finished_ms fabd.LandingGreen = %q", line)
	}
}

// Without the line a green hand run's lane looks unfinished and main's owed tests never get said;
// the settings rewrites prove both halves of the landing membership the line asks.
func TestGreenHandRunInLandingProjectPrintsTheLine(t *testing.T) {
	fleetHome := t.TempDir()
	t.Setenv("FLEET_HOME", fleetHome)
	row := `proj_env={"url":"git@example.invalid:org/proj-env.git","trunk":"main"}`
	landingSettings(t, fleetHome, []string{"proj_env"}, []string{row})
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_green", project: "proj_env"}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		reply := c.handle(op, fields)
		if op == "job.wait" {
			if job, ok := reply["job"].(map[string]any); ok {
				job["finished_at"] = 1767225600.0
				job["argv"] = []any{"bash", "-lc", "true"}
				job["tests_ran"] = 1
			}
		}
		return reply
	})
	out, code := captureStdout(t, []string{"test", "--repo", repo, "--quiet", "--", "true"})
	if code != 0 {
		t.Fatalf("fab test exit = %d\n%s", code, out)
	}
	want := "green at 2026-01-01T00:00:00Z by bash -lc true; main runs the rest behind your landing: fleet land enter"
	if !strings.Contains(out, want) {
		t.Fatalf("a green hand run in a landing project printed no %q:\n%s", want, out)
	}
	// Either half of the membership going ends it: a row without the name, then the name without the row.
	for _, variant := range []struct {
		on, projects []string
	}{
		{nil, []string{row}},        // the row without its land.next.on name
		{[]string{"proj_env"}, nil}, // the name without its projects row
	} {
		landingSettings(t, fleetHome, variant.on, variant.projects)
		out, code = captureStdout(t, []string{"test", "--repo", repo, "--quiet", "--", "true"})
		if code != 0 {
			t.Fatalf("fab test exit = %d\n%s", code, out)
		}
		if strings.Contains(out, "fleet land enter") {
			t.Fatalf("a green run outside the landing still said (on=%v projects=%v):\n%s",
				variant.on, variant.projects, out)
		}
	}
}

func TestFailedOrWarnedJobNeverPrintsGreen(t *testing.T) {
	fleetHome := t.TempDir()
	t.Setenv("FLEET_HOME", fleetHome)
	landingSettings(t, fleetHome, []string{"proj_env"},
		[]string{`proj_env={"url":"git@example.invalid:org/proj-env.git","trunk":"main"}`})
	cases := []struct {
		name     string
		jobDoc   map[string]any
		wantCode int
	}{
		{
			name: "failed_with_trial_stamp",
			jobDoc: map[string]any{
				"state": "FAILED", "node": "node_test", "exit_code": 101, "terminal": true, "revision": 2,
				"fabtest_trial": map[string]any{"v": 1, "lane": "lane/x", "side": "even", "on": true},
			},
			wantCode: 101,
		},
		{
			name: "succeeded_with_warning_reason",
			jobDoc: map[string]any{
				"state": "SUCCEEDED", "node": "node_test", "exit_code": 0, "terminal": true, "revision": 2,
				"reason":        "no test ran (count 0): a filter that matched nothing runs nothing and ends 0, so this job proved nothing",
				"test_summary":  "0 tests in fleetd-planner",
				"tests_ran":     0,
				"fabtest_trial": map[string]any{"v": 1, "lane": "lane/x", "side": "even", "on": true},
			},
			wantCode: 0,
		},
		{
			name: "no_test_counted", // `fab test -- ls`: ends 0, ran no test
			jobDoc: map[string]any{
				"state": "SUCCEEDED", "node": "node_test", "exit_code": 0, "terminal": true, "revision": 2,
				"finished_at": 1767225600.0, "argv": []any{"ls"},
			},
			wantCode: 0,
		},
		{
			name: "zero_tests_ran_without_reason",
			jobDoc: map[string]any{
				"state": "SUCCEEDED", "node": "node_test", "exit_code": 0, "terminal": true, "revision": 2,
				"test_summary":  "0 tests in 18 crates",
				"tests_ran":     0,
				"fabtest_trial": map[string]any{"v": 1, "lane": "lane/x", "side": "even", "on": true},
				"finished_at":   1767225600.0,
				"argv":          []any{"cargo", "test"},
			},
			wantCode: 0,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			repo := makeGitRepo(t)
			c := &canned{t: t, jobID: "job_red", project: "proj_env"}
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "job.wait" {
					doc := map[string]any{"job_id": fields["job"], "revision": 2}
					for k, v := range tc.jobDoc {
						doc[k] = v
					}
					return map[string]any{"ok": true, "job": doc}
				}
				return c.handle(op, fields)
			})
			out, code := captureStdout(t, []string{"test", "--repo", repo, "--quiet", "--", "true"})
			if code != tc.wantCode {
				t.Fatalf("exit = %d, want %d\n%s", code, tc.wantCode, out)
			}
			if strings.Contains(out, "Green.") || strings.Contains(out, "green at ") {
				t.Fatalf("must never print Green/green over %s:\n%s", tc.name, out)
			}
		})
	}
}
