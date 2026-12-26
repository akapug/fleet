package main

import (
	"encoding/json"
	"net"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/go/fabclient"
)

func TestStatusWaitsAsksTheWindowAndPrintsTheSummary(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var asked map[string]any
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "status.read" {
			return map[string]any{"ok": false, "error": map[string]any{"code": "BAD_REQUEST", "message": "unexpected op"}}, true
		}
		asked = req
		return map[string]any{"ok": true, "now": 1796749100.5, "scope": "all", "waits": map[string]any{
			"since": 1796745600, "until": 1796749200, "window_s": 3600, "window_default_s": 3600,
			"rows": []any{
				map[string]any{"job_id": "job_aaaaaaaaaaaaaaaaaaaaaaaa", "priority": "p0", "kind": "TEST", "state": "SUCCEEDED",
					"node": "n001", "submitted_at": 1796746000.0, "admitted_at": 1796746003.0, "started_at": 1796746014.0,
					"finished_at": 1796746100.0, "wait_s": 14.0, "submitted_by": "prn_bacbcf9eae8e0cf7fa5a1c46",
					"serves": map[string]any{"seat": "fleet", "lane": "neon"}},
				map[string]any{"job_id": "job_bbbbbbbbbbbbbbbbbbbbbbbb", "priority": "normal", "kind": nil, "state": "ACCEPTED",
					"node": nil, "submitted_at": 1796748000.0, "admitted_at": nil, "started_at": nil, "finished_at": nil,
					"wait_s": nil, "submitted_by": "fleet/other"},
			},
			"outside_view":     map[string]any{"jobs": 9, "paths": map[string]any{"/srv/data": map[string]any{"jobs": 2, "last_job": "job_aaaaaaaaaaaaaaaaaaaaaaaa"}}},
			"summary": map[string]any{
				"p0":     map[string]any{"jobs": 1, "started": 1, "unstarted": 0, "unstarted_oldest_s": nil, "wait_p50_s": 14.0, "wait_p95_s": 14.0, "wait_max_s": 14.0},
				"normal": map[string]any{"jobs": 1, "started": 0, "unstarted": 1, "unstarted_oldest_s": 1100.5, "wait_p50_s": nil, "wait_p95_s": nil, "wait_max_s": nil},
			},
		}}, true
	})
	code, out, errout := captureRun([]string{"status", "--waits", "--window-min", "60", "--until", "2026-12-08T17:00:00Z", "--client-root", rootDir})
	if code != 0 || errout != "" {
		t.Fatalf("code=%d out=%q err=%q", code, out, errout)
	}
	if asked["waits"] != true || fabclient.NumInt(asked["window_s"]) != 3600 || fabclient.NumInt(asked["until"]) != 1796749200 {
		t.Fatalf("asked %v", asked)
	}
	if _, named := asked["project"]; named {
		t.Fatalf("no --project asks every project the caller may read: %v", asked)
	}
	for _, want := range []string{
		"16:00:00Z .. 17:00:00Z, 2 jobs by submit time (scope all)",
		"p0         jobs=1 started=1 p50=14s p95=14s max=14s unstarted=0",
		"normal     jobs=1 started=0 p50=- p95=- max=- unstarted=1 (oldest 1101s)",
		"job_aaaaaaaaaaaaaaaaaaaaaaaa p0         TEST  SUCCEEDED n001     submitted=",
		"wait=14s serves=fleet/neon",
		"outside job.view /srv/data jobs=2 of 9 last=job_aaaaaaaaaaaaaaaaaaaaaaaa",
		"job_bbbbbbbbbbbbbbbbbbbbbbbb normal     -     ACCEPTED  -        submitted=",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("output lacks %q:\n%s", want, out)
		}
	}

	code, out, errout = captureRun([]string{"status", "--waits", "--json", "--project", "demo", "--client-root", rootDir})
	if code != 0 || errout != "" {
		t.Fatalf("json: code=%d out=%q err=%q", code, out, errout)
	}
	if asked["project"] != "demo" {
		t.Fatalf("--project names the project: %v", asked)
	}
	if _, has := asked["window_s"]; has {
		t.Fatalf("no --window-min leaves fabd's read.waits_window_s: %v", asked)
	}
	var doc map[string]any
	if err := json.Unmarshal([]byte(out), &doc); err != nil || doc["scope"] != "all" || doc["waits"] == nil {
		t.Fatalf("json doc %v (%v): %s", doc, err, out)
	}
}

func TestStatusWaitsSaysTheWindowIsCut(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		return map[string]any{"ok": true, "now": 1797969380.5, "scope": "all", "waits": map[string]any{
			"since": 1797882980, "until": 1797969380, "window_s": 86400, "held_since": 1797918980.25, "rows": []any{}, "summary": map[string]any{},
		}}, true
	})
	want := "fab status --waits: cut: fabd's record lists finished jobs submitted since 2026-12-22T05:56:21Z, and this window starts at 2026-12-21T19:56:20Z\n"
	for _, more := range [][]string{nil, {"--json"}} {
		code, out, errout := captureRun(append([]string{"status", "--waits", "--window-min", "1440", "--client-root", rootDir}, more...))
		if code != 0 || errout != want {
			t.Fatalf("%v: code=%d out=%q err=%q", more, code, out, errout)
		}
	}
}

// fab status --pass-overs: fabd's placement pass-over table, summed by rule and node with the longest wait first,
// or one job's own stretches.
func TestStatusPassOversNamesTheRuleAndNodeJobsWaitedOn(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var asked map[string]any
	row := func(job, rule string, host any, first, last int) map[string]any {
		return map[string]any{"job": job, "rule": rule, "host": host, "cores_short": 0, "first_ms": first, "last_ms": last, "passes": 3}
	}
	startFakeServer(t, rootDir, "demo", "repo", func(c net.Conn, req map[string]any) (map[string]any, bool) {
		asked = req
		return map[string]any{"ok": true, "now": 1796749100, "window_s": 3600, "scope": "all", "pass_overs": map[string]any{
			"rows": []any{
				row("job_a", "insufficient_cores", "n001", 1_000_000, 1_030_000),
				row("job_a", "disk_blocked", "n002", 1_000_000, 1_060_000),
				row("job_b", "disk_blocked", "n002", 1_000_000, 1_090_000),
				row("job_b", "dispatch.max_inflight", nil, 1_000_000, 1_000_000),
			}, "by_rule": map[string]any{},
		}}, true
	})
	code, out, errout := captureRun([]string{"status", "--pass-overs", "--window-min", "60", "--client-root", rootDir})
	if code != 0 || errout != "" || asked["pass_overs"] != true || fabclient.NumInt(asked["window_s"]) != 3600 {
		t.Fatalf("code=%d err=%q asked=%v", code, errout, asked)
	}
	want := "4 stretches of waiting in the last 3600 s (scope all); a job waits on several nodes at once\n" +
		"      2.5 min  disk_blocked                 n002       2 jobs\n" +
		"      0.5 min  insufficient_cores           n001       1 jobs\n" +
		"      0.0 min  dispatch.max_inflight        -          1 jobs\n"
	if !strings.HasSuffix(out, want) {
		t.Fatalf("got:\n%s\nwant the end:\n%s", out, want)
	}
	code, out, _ = captureRun([]string{"status", "--pass-overs", "--job", "job_a", "--json", "--client-root", rootDir})
	if code != 0 || strings.Contains(out, "job_b") || strings.Count(out, "job_a") != 2 {
		t.Fatalf("one job's stretches: code=%d %s", code, out)
	}
}

func TestStatusWaitsRefusesBadFlagsBeforeCallingFabd(t *testing.T) {
	for _, args := range [][]string{
		{"status", "--pass-overs", "--waits"},
		{"status", "--pass-overs", "--window-min", "0"},
		{"status", "--window-min", "60"},
		{"status", "--waits", "--window-min", "0"},
		{"status", "--waits", "--window-min", "x"},
		{"status", "--waits", "--until", "yesterday"},
		{"status", "--history", "--limit", "5"},
		{"status", "--limit", "-1"},
	} {
		code, _, errout := captureRun(args)
		if code == 0 || errout == "" {
			t.Fatalf("%v: code=%d err=%q", args, code, errout)
		}
	}
}

func TestStatusWaitsWindowMinRoundsToAWholeSecondInRange(t *testing.T) {
	for _, v := range []string{"0.001", "1e308", "1.6e17"} {
		code, _, errout := captureRun([]string{"status", "--waits", "--window-min", v})
		if code == 0 || !strings.Contains(errout, "--window-min needs") {
			t.Fatalf("--window-min %s: code=%d err=%q", v, code, errout)
		}
	}
}

// A waits read with both its value flags names no job, so the router serves it as a node read, never a job read.
func TestStatusWaitsFlagValuesNameNoJob(t *testing.T) {
	if fabclient.NamesAJob([]string{"status", "--waits", "--window-min", "30", "--until", "1796749200"}) {
		t.Fatal("--window-min and --until values read as job words")
	}
}
