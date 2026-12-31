package fabclient

import (
	"encoding/json"
	"maps"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)


func writeLandingSettings(t *testing.T, fleetHome string, on []string, projects []string) {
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

// danger: reached-people: without the line a green hand run's lane looks unfinished and main's owed tests never get said;
// the settings rewrites prove both halves of the landing membership the line asks.
func TestGreenHandRunInLandingProjectPrintsTheLine(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	fleetHome := t.TempDir()
	t.Setenv("FLEET_HOME", fleetHome)
	row := `proj-a={"url":"git@example.invalid:org/proj-a.git","trunk":"main"}`
	writeLandingSettings(t, fleetHome, []string{"proj-a"}, []string{row})
	repoDir, tree := initGitBranchRepo(t, "main")
	var mu sync.Mutex
	var submits int
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "proj-a", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			submits++
			id := "job_green" + string(rune('0'+submits))
			return map[string]any{"ok": true, "job": id, "project_id": "proj-a", "state": "ACCEPTED",
				"receipt": `{"outcome":"ACCEPTED","receipt_id":"rcpt_green","commit_seq":1}`, "replayed": false}, true
		case "job.wait":
			id, _ := req["job"].(string)
			return map[string]any{"ok": true, "job": map[string]any{
				"job_id": id, "state": "SUCCEEDED", "node": "node-a", "exit_code": 0,
				"terminal": true, "revision": 2, "finished_at": 1767225600.0,
				"argv": []any{"bash", "-lc", "true"}, "tests_ran": 1,
			}}, true
		case "job.log":
			return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0, "stored": 0}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
	})
	fabTest := func() string {
		args := []string{"test", "--isolated-home", "--client-root", rootDir, "--repo", repoDir,
			"--tree", tree, "--cores", "4", "--cancel-on-exit", "--", "bash", "-lc", "true"}
		code, out := captureMerged(args)
		if code != 0 {
			t.Fatalf("fab test exit = %d\n%s", code, out)
		}
		return out
	}
	want := "green at 2026-01-01T00:00:00Z by bash -lc true; main runs the rest behind your landing: fleet land enter"
	if out := fabTest(); !strings.Contains(out, want) {
		t.Fatalf("a green hand run in a landing project printed no %q:\n%s", want, out)
	}
	// Either half of the membership going ends it: a row without the name, then the name without the row.
	for _, variant := range []struct{ on, projects []string }{
		{nil, []string{row}},      // the row without its land.next.on name
		{[]string{"proj-a"}, nil}, // the name without its projects row
	} {
		writeLandingSettings(t, fleetHome, variant.on, variant.projects)
		if out := fabTest(); strings.Contains(out, "fleet land enter") {
			t.Fatalf("a green run outside the landing still said (on=%v projects=%v):\n%s",
				variant.on, variant.projects, out)
		}
	}
}

func TestFailedOrWarnedJobNeverPrintsGreen(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	fleetHome := t.TempDir()
	t.Setenv("FLEET_HOME", fleetHome)
	writeLandingSettings(t, fleetHome, []string{"proj-a"}, []string{`proj-a={"url":"git@example.invalid:org/proj-a.git","trunk":"main"}`})
	repoDir, tree := initGitBranchRepo(t, "main")
	cases := []struct {
		name     string
		jobDoc   map[string]any
		wantCode int
	}{
		{
			name: "failed_with_trial_stamp",
			jobDoc: map[string]any{
				"state": "FAILED", "node": "node-a", "exit_code": 101, "terminal": true, "revision": 2,
				"fabtest_trial": map[string]any{"v": 1, "lane": "lane/x", "side": "even", "on": true},
			},
			wantCode: 101,
		},
		{
			name: "no_test_counted", // `fab test -- ls`: ends 0, ran no test
			jobDoc: map[string]any{
				"state": "SUCCEEDED", "node": "node-a", "exit_code": 0, "terminal": true, "revision": 2,
				"finished_at": 1767225600.0, "argv": []any{"ls"},
			},
			wantCode: 0,
		},
		{
			name: "succeeded_with_warning_reason",
			jobDoc: map[string]any{
				"state": "SUCCEEDED", "node": "node-a", "exit_code": 0, "terminal": true, "revision": 2,
				"reason":        "no test ran (count 0): a filter that matched nothing runs nothing and ends 0, so this job proved nothing",
				"test_summary":  "0 tests in fleetd-planner",
				"tests_ran":     0,
				"fabtest_trial": map[string]any{"v": 1, "lane": "lane/x", "side": "even", "on": true},
			},
			wantCode: 0,
		},
		{
			name: "zero_tests_ran_without_reason",
			jobDoc: map[string]any{
				"state": "SUCCEEDED", "node": "node-a", "exit_code": 0, "terminal": true, "revision": 2,
				"test_summary":  "0 tests in 18 crates",
				"tests_ran":     0,
				"fabtest_trial": map[string]any{"v": 1, "lane": "lane/x", "side": "even", "on": true},
			},
			wantCode: 0,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rootDir := filepath.Join(t.TempDir(), "client-root")
			startFakeServer(t, rootDir, "proj-a", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
				switch req["op"] {
				case "source.check":
					return map[string]any{"ok": true, "held": true, "tree": tree}, true
				case "job.submit":
					return map[string]any{"ok": true, "job": "job_red1", "project_id": "proj-a", "state": "ACCEPTED",
						"receipt": `{"outcome":"ACCEPTED","receipt_id":"rcpt_red","commit_seq":1}`, "replayed": false}, true
				case "job.wait":
					doc := map[string]any{"job_id": "job_red1"}
					maps.Copy(doc, tc.jobDoc)
					return map[string]any{"ok": true, "job": doc}, true
				case "job.log":
					return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0, "stored": 0}, true
				default:
					return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
				}
			})
			code, out := captureMerged([]string{"test", "--isolated-home", "--client-root", rootDir, "--repo", repoDir,
				"--tree", tree, "--cores", "4", "--cancel-on-exit", "--", "bash", "-lc", "true"})
			if code != tc.wantCode {
				t.Fatalf("exit = %d, want %d\n%s", code, tc.wantCode, out)
			}
			if strings.Contains(out, "Green.") || strings.Contains(out, "green at ") {
				t.Fatalf("must never print Green/green over %s:\n%s", tc.name, out)
			}
			if want, _ := tc.jobDoc["test_summary"].(string); want != "" && !strings.Contains(out, "fab: tests: "+want) {
				t.Fatalf("missing test summary %q in output:\n%s", want, out)
			}
		})
	}
}

func TestVerdictPrintsCrateTestSummaryAboveExitFooter(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	fleetHome := t.TempDir()
	t.Setenv("FLEET_HOME", fleetHome)
	writeLandingSettings(t, fleetHome, []string{"proj-a"}, []string{`proj-a={"url":"git@example.invalid:org/proj-a.git","trunk":"main"}`})
	repoDir, tree := initGitBranchRepo(t, "main")
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "proj-a", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			return map[string]any{"ok": true, "job": "job_sum1", "project_id": "proj-a", "state": "ACCEPTED",
				"receipt": `{"outcome":"ACCEPTED","receipt_id":"rcpt_sum","commit_seq":1}`, "replayed": false}, true
		case "job.wait":
			return map[string]any{"ok": true, "job": map[string]any{
				"job_id": "job_sum1", "state": "SUCCEEDED", "node": "node-a", "exit_code": 0,
				"terminal": true, "revision": 2, "finished_at": 1767225600.0,
				"argv":         []any{"cargo", "test", "--test", "suite", "--", "pace::"},
				"tests_ran":    1,
				"test_summary": "1 test in fleetd-land; 0 in 21 crates",
			}}, true
		case "job.log":
			return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0, "stored": 0}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
	})
	code, out := captureMerged([]string{"test", "--isolated-home", "--client-root", rootDir, "--repo", repoDir,
		"--tree", tree, "--cores", "4", "--cancel-on-exit", "--", "bash", "-lc", "true"})
	if code != 0 {
		t.Fatalf("exit = %d\n%s", code, out)
	}
	wantSummary := "fab: tests: 1 test in fleetd-land; 0 in 21 crates"
	wantFooter := "fab: exit=0  LOG: node-a:fabd/job_sum1  id=job_sum1"
	si := strings.Index(out, wantSummary)
	fi := strings.Index(out, wantFooter)
	if si < 0 || fi < 0 || si >= fi {
		t.Fatalf("want %q before %q in output:\n%s", wantSummary, wantFooter, out)
	}
}
