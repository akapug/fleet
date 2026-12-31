package main

import (
	"encoding/json"
	"reflect"
	"regexp"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestExpectFromEnvReadsLikeThePythonClient(t *testing.T) {
	for _, c := range []struct {
		wall, times, speeds string
		want                map[string]any
	}{
		{"", "2", "", nil},
		{"0", "2", "a=1", nil},
		{"soon", "", "", nil},
		{"312.4", "", "", map[string]any{"wall_s": 312}},
		{"312.5", "1.5", "", map[string]any{"wall_s": 312, "replace_x_milli": 1500}},
		{"9", "-1", "", map[string]any{"wall_s": 9}},
		{"9", "2", "node-d=0.18, node-g=0.3725 bad node-s=-1 x=1_0 node-l=0 node-o=.55 -a=1",
			map[string]any{"wall_s": 9, "replace_x_milli": 2000,
				"speeds_milli": map[string]any{"node-d": 180, "node-g": 372, "node-o": 550}}},
	} {
		if got := expectFromEnv(c.wall, c.times, c.speeds); !reflect.DeepEqual(got, c.want) {
			t.Fatalf("expectFromEnv(%q, %q, %q)=%v want %v", c.wall, c.times, c.speeds, got, c.want)
		}
	}
}

func TestExpectReachesNativeSubmit(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_expect", project: "proj_env"}
	s := setupEnv(t, c.handle)
	t.Setenv("FAB_EXPECT_S", "120")
	t.Setenv("FAB_REPLACE_X", "2")
	if code := run([]string{"test", "--repo", repo, "--quiet", "--detach", "--", "true"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			ask, _ := request.Fields["expect"].(map[string]any)
			if ask["wall_s"] != float64(120) || ask["replace_x_milli"] != float64(2000) {
				t.Fatalf("expect=%v", request.Fields["expect"])
			}
			return
		}
	}
	t.Fatal("no native submit")
}

// A detached submit's id is all its caller has of the job.
func TestADetachedSubmitSaysItsJobAloneOnStdout(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_detached", project: "proj_env"}
	setupEnv(t, c.handle)
	for _, flags := range [][]string{{"--quiet", "--detach"}, {"--detach"}} {
		argv := append(append([]string{"test", "--repo", repo}, flags...), "--", "true")
		if code, out, errs := captureLogCommand(t, argv...); code != 0 || out != "job_detached\n" {
			t.Fatalf("%v: exit %d, stdout %q, stderr %q", flags, code, out, errs)
		}
	}
}

func TestADetachedSubmitSaysItsJobOneLineUnderTheHopToo(t *testing.T) {
	const id = "job_17982detachedline"
	banner := regexp.MustCompile(`(?m)^fab: id=([A-Za-z0-9][A-Za-z0-9._-]{0,191})  LOG: fab job log ([^ ]+)  \(it runs on ([A-Za-z0-9][A-Za-z0-9._-]{0,191});`)
	for _, tc := range []struct {
		name string
		hop  bool
		json bool
	}{
		{"hop", true, false},
		{"hop json", true, true},
		{"plain", false, false},
		{"plain json", false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			repo := makeGitRepo(t)
			if tc.hop {
				t.Setenv(fabd.DialectEnv, "runner")
			}
			c := &canned{t: t, jobID: id, project: "proj_env"}
			setupEnv(t, c.handle)
			flags := []string{"test", "--repo", repo, "--quiet", "--detach"}
			if tc.json {
				flags = append(flags, "--json")
			}
			code, out, errs := captureLogCommand(t, append(flags, "--", "true")...)
			if code != 0 {
				t.Fatalf("exit %d: %q", code, out)
			}
			lines := strings.Split(strings.TrimRight(out, "\n"), "\n")
			if tc.json {
				// One object and nothing else: the runner's lines do not follow it.
				if len(lines) != 1 {
					t.Fatalf("stdout carried %d lines, want one JSON object: %q", len(lines), out)
				}
				var doc map[string]any
				if err := json.Unmarshal([]byte(lines[0]), &doc); err != nil {
					t.Fatalf("stdout is not one JSON object %q: %v", out, err)
				}
				if fabd.Str(doc["job"]) != id {
					t.Fatalf("json job = %v, want %s: %q", doc["job"], id, out)
				}
				return
			}
			if tc.hop {
				// The hop's own words stand beside the job line (the banner and its `fab-run: JOB sha=`), so the proof
				// is the first line: it names the job, and nothing of the job's is left off stdout.
				if len(lines) < 1 || lines[0] == "" {
					t.Fatalf("stdout carried no first line: %q", out)
				}
				m := banner.FindStringSubmatch(lines[0])
				if m == nil || m[1] != id || m[2] != id {
					t.Fatalf("the hop's banner does not name the job: %q", lines[0])
				}
				return
			}
			if len(lines) != 1 {
				t.Fatalf("stdout carried %d lines, want the one job line: %q", len(lines), out)
			}
			if lines[0] != id {
				t.Fatalf("stdout = %q, want the id alone %q", lines[0], id)
			}
			if errs != "" && strings.Contains(errs, "fab: id=") {
				t.Fatalf("the job line went to stderr: %q", errs)
			}
		})
	}
}

func TestQuietWithoutDetachIsAsToday(t *testing.T) {
	const id = "job_17982attachedline"
	for _, hop := range []bool{false, true} {
		name := "plain"
		if hop {
			name = "hop"
		}
		t.Run(name, func(t *testing.T) {
			repo := makeGitRepo(t)
			if hop {
				t.Setenv(fabd.DialectEnv, "runner")
			}
			c := &canned{t: t, jobID: id, project: "proj_env"}
			setupEnv(t, c.handle)
			code, out, _ := captureLogCommand(t, "test", "--repo", repo, "--quiet", "--", "true")
			if code != 0 {
				t.Fatalf("exit %d: %q", code, out)
			}
			if !strings.Contains(out, "fab: exit=0") {
				t.Fatalf("--quiet without --detach lost the run's exit footer: %q", out)
			}
			if strings.Contains(out, "submitted") {
				t.Fatalf("--quiet without --detach added a submit line: %q", out)
			}
		})
	}
}
