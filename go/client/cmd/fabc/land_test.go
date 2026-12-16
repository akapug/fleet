package main

import (
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestRunLandSubmitsTheHeldTip(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_land", project: "proj_env"}
	s := setupEnv(t, c.handle)
	if code := run([]string{"land", "--ref", "HEAD", "--repo", repo, "--quiet", "--key", "land-fixed", "--modules", "tests.a,tests.b"}); code != 0 {
		t.Fatalf("fab land exit = %d", code)
	}
	var submit map[string]any
	for _, r := range s.Seen() {
		if r.Op == "job.submit" {
			submit = r.Fields
		}
	}
	if submit == nil || submit["kind"] != "LAND" || submit["key"] != "land-fixed" || submit["tip"] == "" {
		t.Fatalf("submit = %v", submit)
	}
	if named, ok := submit["modules"].([]any); !ok || len(named) != 2 || named[1] != "tests.b" {
		t.Fatalf("modules = %v", submit["modules"])
	}
}

func TestRunLandDryRunOnlyRequestsBackendPlan(t *testing.T) {
	tip, base := strings.Repeat("a", 40), strings.Repeat("b", 40)
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.submit" || fields["dry_run"] != true || fields["kind"] != "LAND" || fields["key"] != nil {
			t.Fatalf("unexpected call %s %v", op, fields)
		}
		return map[string]any{"ok": true, "dry_run": true, "remote": "synthetic.git", "target_ref": "refs/heads/staging",
			"base": base, "tip": tip, "range": base + ".." + tip, "eligibility": "not evaluated"}
	})
	if code := run([]string{"land", "--tip", tip, "--dry-run", "--json"}); code != 0 {
		t.Fatalf("dry-run exit = %d", code)
	}
	if len(s.Seen()) != 1 {
		t.Fatalf("dry-run made %d calls", len(s.Seen()))
	}
}

func TestLandDryRunNoFallback(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": false, "error": "UNKNOWN_FIELD", "detail": "dry_run"}
	})
	if code := run([]string{"land", "--tip", strings.Repeat("a", 40), "--dry-run"}); code != 2 {
		t.Fatalf("unsupported server exit = %d", code)
	}
	if len(s.Seen()) != 1 || s.Seen()[0].Fields["dry_run"] != true {
		t.Fatalf("dry-run fell back: %v", s.Seen())
	}
	for _, extra := range [][]string{{"--key", "k"}, {"--detach"}, {"--modules", "tests.a"}, {"--host", "h"},
		{"--role", "r"}, {"--lane-ref", "refs/heads/lane"}} {
		args := append([]string{"land", "--tip", strings.Repeat("a", 40), "--dry-run"}, extra...)
		if code := run(args); code != 1 {
			t.Fatalf("%v exit = %d", args, code)
		}
	}
	if len(s.Seen()) != 1 {
		t.Fatal("mutation options reached the backend")
	}
}

func TestRunLandDryRunRejectsMalformedBackendPlan(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "job": "not-a-plan"}
	})
	if code := run([]string{"land", "--tip", strings.Repeat("a", 40), "--dry-run"}); code != 1 {
		t.Fatalf("malformed plan exit = %d", code)
	}
}

func TestRunLandNeedsExactlyOneOfRefAndTip(t *testing.T) {
	c := &canned{t: t, jobID: "job_land", project: "proj_env"}
	s := setupEnv(t, c.handle)
	for _, argv := range [][]string{{"land"}, {"land", "--ref", "HEAD", "--tip", "abc"}, {"land", "--ref", "--git-dir=/tmp"}} {
		if code := run(argv); code != 1 {
			t.Fatalf("%v exit = %d", argv, code)
		}
	}
	if seen := s.Seen(); len(seen) != 0 {
		t.Fatalf("invalid land argv reached fabd: %v", seen)
	}
}

// A --ref beginning with '-' is a git option, not a revision: the client refuses it by name before git runs, and the
// revision it does run carries --end-of-options (the same shape fabc/gateci.go's ship() uses) so no later ref can be read
// as an option either. The control below is the same call with an ordinary ref, which still lands.
func TestRunLandRefusesARefThatBeginsWithDash(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_land", project: "proj_env"}
	s := setupEnv(t, c.handle)
	code, out, stderr := captureLogCommand(t, "land", "--ref", "--git-dir=/tmp", "--repo", repo, "--quiet")
	if code != 1 || out != "" || !strings.Contains(stderr, "cannot begin with '-'") {
		t.Fatalf("option-shaped ref: exit=%d stdout=%q stderr=%q", code, out, stderr)
	}
	if seen := s.Seen(); len(seen) != 0 {
		t.Fatalf("an option-shaped ref reached fabd: %v", seen)
	}
	code, _, stderr = captureLogCommand(t, "land", "--ref", "HEAD", "--repo", repo, "--quiet")
	if code != 0 {
		t.Fatalf("control ref HEAD: exit=%d stderr=%q", code, stderr)
	}
}

// The revision land resolves is asked of git as `rev-parse --verify --end-of-options REF^{commit}`, the exact shape
// fabc/gateci.go's ship() uses: everything after --end-of-options is a revision, never an option. A git on PATH logs
// each start, so the guard is read from the argv git actually got rather than inferred from a ref that already passed
// the leading-dash refusal.
func TestRunLandAsksGitWithEndOfOptions(t *testing.T) {
	repo := makeGitRepo(t)
	real, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	dir := t.TempDir()
	logPath := filepath.Join(dir, "argv")
	script := "#!/bin/sh\necho \"$*\" >> " + logPath + "\nexec " + real + " \"$@\"\n"
	if err := os.WriteFile(filepath.Join(dir, "git"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	c := &canned{t: t, jobID: "job_land", project: "proj_env"}
	setupEnv(t, c.handle)
	if code := run([]string{"land", "--ref", "HEAD", "--repo", repo, "--quiet"}); code != 0 {
		t.Fatalf("fab land exit = %d", code)
	}
	logged, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("no git start was logged: %v", err)
	}
	if !strings.Contains(string(logged), "rev-parse --verify --end-of-options HEAD^{commit}") {
		t.Fatalf("land did not guard the revision with --end-of-options; git got:\n%s", logged)
	}
}

func TestRunLandLogRejectsPartialNumbersBeforeCalling(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "counts": map[string]any{}, "rows": []any{}}
	})
	for _, argv := range [][]string{{"land", "log", "--limit", "3abc"}, {"land", "log", "--since", "x1"}} {
		if code := run(argv); code != 1 {
			t.Fatalf("%v exit = %d", argv, code)
		}
	}
	if seen := s.Seen(); len(seen) != 0 {
		t.Fatalf("invalid land log argv reached fabd: %v", seen)
	}
}

func TestRunLandRefusedExit2(t *testing.T) {
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_land", project: "proj_env"}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.submit" {
			return map[string]any{"ok": false, "error": "AGREEMENT_REQUIRED", "detail": "no record for this tip"}
		}
		return c.handle(op, fields)
	})
	if code := run([]string{"land", "--ref", "HEAD", "--repo", repo, "--quiet"}); code != 2 {
		t.Fatalf("fab land exit = %d", code)
	}
}

func TestRunLandLogAsksForTheBoundRepo(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "land.log" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		return map[string]any{"ok": true, "counts": map[string]any{"LANDED": 2},
			"rows": []any{map[string]any{"at": 5, "outcome": "LANDED", "tip": strings.Repeat("a", 40), "detail": ""}}}
	})
	if code := run([]string{"land", "log", "--since", "7", "--limit", "3"}); code != 0 {
		t.Fatalf("fab land log exit = %d", code)
	}
	fields := s.Seen()[0].Fields
	if fields["repo"] != "repo_env" || fields["project"] != "proj_env" || fields["since"] != float64(7) || fields["limit"] != float64(3) {
		t.Fatalf("fields = %v", fields)
	}
}

func TestRunLandLogEmptyLedgerSaysSo(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "land.log" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		return map[string]any{"ok": true, "counts": map[string]any{}, "rows": []any{}}
	})
	capture := func(argv []string) (string, int) {
		old := os.Stdout
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		os.Stdout = w
		code := run(argv)
		w.Close()
		os.Stdout = old
		buf, _ := io.ReadAll(r)
		r.Close()
		return string(buf), code
	}
	text, code := capture([]string{"land", "log"})
	if code != 0 || !strings.Contains(text, "no lands") {
		t.Fatalf("empty land log = %q (exit %d), want a plain no-lands line", text, code)
	}
	asJSON, code := capture([]string{"land", "log", "--json"})
	if code != 0 || !strings.Contains(asJSON, `"rows": []`) || !strings.Contains(asJSON, `"counts": {}`) || strings.Contains(asJSON, "null") {
		t.Fatalf("empty land log --json = %q (exit %d), want empty rows and counts, not nulls", asJSON, code)
	}
}

// Naive r9 task 8: a ledger row printed its raw epoch (`1794017915 LANDED a5727494fac0 LANDED`). It reads in local time now,
// and a detail that only repeats the outcome is left off.
func TestLandLogRowsReadInLocalTime(t *testing.T) {
	at := int64(1794017915)
	if got, want := landLogTime(float64(at)), time.Unix(at, 0).Local().Format("2006-01-02 15:04:05 MST"); got != want {
		t.Fatalf("landLogTime = %q, want %q", got, want)
	}
	if got := landLogTime("soon"); got != "soon" {
		t.Fatalf("a time that is not a number = %q, want it as sent", got)
	}
}

func TestRunAgreementPublishCarriesTheSignedRecord(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "state": "AGREED", "tip": "t", "agreement_ref": "agr", "replayed": false}
	})
	path := filepath.Join(t.TempDir(), "record.json")
	body, _ := json.Marshal(map[string]string{"record": "r", "signature": "s"})
	if err := os.WriteFile(path, body, 0o600); err != nil {
		t.Fatal(err)
	}
	if code := run([]string{"agreement", "publish", "--file", path}); code != 0 {
		t.Fatalf("fab agreement publish exit = %d", code)
	}
	seen := s.Seen()[0]
	if seen.Op != "agreement.publish" || seen.Fields["record"] != "r" || seen.Fields["signature"] != "s" || seen.Fields["repo"] != "repo_env" {
		t.Fatalf("seen = %v", seen)
	}
	if code := run([]string{"agreement", "publish", "--file", path + ".missing"}); code == 0 {
		t.Fatal("a missing file published")
	}
}

func TestLandDryRunAndBranches(t *testing.T) {
	dir := t.TempDir()
	for _, args := range [][]string{{"init", "-b", "main"}, {"config", "user.email", "t@t"}, {"config", "user.name", "t"}} {
		cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	if err := os.WriteFile(filepath.Join(dir, "x.txt"), []byte("x\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"add", "."}, {"commit", "-m", "x"}, {"branch", "lane-a"}} {
		cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	held, err := exec.Command("git", "-C", dir, "rev-parse", "HEAD").Output()
	if err != nil {
		t.Fatal(err)
	}
	tip, base := strings.TrimSpace(string(held)), strings.Repeat("b", 40)
	// A preview needs the bound backend's actual target/range, never a local guess.
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.submit" || fields["dry_run"] != true || fields["kind"] != "LAND" || fields["tip"] != tip || fields["key"] != nil {
			t.Fatalf("unexpected dry-run call %s %v", op, fields)
		}
		return map[string]any{"ok": true, "dry_run": true, "remote": "synthetic.git", "target_ref": "refs/heads/staging",
			"base": base, "tip": tip, "range": base + ".." + tip, "eligibility": "not evaluated"}
	})
	text, code := captureStdout(t, []string{"land", "--dry-run", "--repo", dir, "--ref", "HEAD"})
	if code != 0 || !strings.Contains(text, "dry run: would push") || !strings.Contains(text, "nothing pushed") {
		t.Fatalf("dry-run = %q exit %d", text, code)
	}
	if !strings.Contains(text, "synthetic.git refs/heads/staging") || !strings.Contains(text, base+".."+tip) || !strings.Contains(text, "not evaluated") {
		t.Fatalf("dry-run did not name the backend's actual target/range: %q", text)
	}
	// naive r11 #3: the branch line says what the land does to the target, where the target is.
	if !strings.Contains(text, "branch refs/heads/staging: fast-forwards it on the forge from "+base[:12]+" to "+tip[:12]) {
		t.Fatalf("dry-run did not say it fast-forwards the target: %q", text)
	}
	for _, mode := range []string{"--branches", "--list-branches"} {
		text, code = captureStdout(t, []string{"land", mode, "--repo", dir})
		if code != 0 || !strings.Contains(text, "branch main "+tip) || !strings.Contains(text, "branch lane-a") {
			t.Fatalf("branches = %q exit %d", text, code)
		}
	}
	for _, extra := range [][]string{{"--dry-run"}, {"--tip", tip}, {"--ref", "HEAD"}, {"--env", "staging"},
		{"--detach"}, {"--key", "k"}, {"--lane-ref", "refs/heads/lane"}, {"--modules", "tests.a"},
		{"--host", "h"}, {"--role", "r"}, {"--json"}, {"--quiet"}, {"extra"}} {
		args := append([]string{"land", "--branches", "--repo", dir}, extra...)
		text, code = captureStdout(t, args)
		if code != 1 || text != "" {
			t.Fatalf("conflicting branch options %v = %q exit %d", extra, text, code)
		}
	}
	if len(s.Seen()) != 1 {
		t.Fatalf("branch listing or conflicting options reached the backend: %v", s.Seen())
	}
}

// TestLandDryRunSaysItCreatesOnlyATargetThatIsAbsent: naive r11 #3. A held copy with no main previews "creates it", and says the
// checkout's own main (which --branches lists) is not the target; one that holds main previews a fast-forward from its base.
func TestLandDryRunSaysItCreatesOnlyATargetThatIsAbsent(t *testing.T) {
	dir := t.TempDir()
	for _, args := range [][]string{{"init", "-b", "main"}, {"config", "user.email", "t@t"}, {"config", "user.name", "t"},
		{"commit", "--allow-empty", "-m", "x"}} {
		if out, err := exec.Command("git", append([]string{"-C", dir}, args...)...).CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	held, err := exec.Command("git", "-C", dir, "rev-parse", "HEAD").Output()
	if err != nil {
		t.Fatal(err)
	}
	tip, base := strings.TrimSpace(string(held)), strings.Repeat("b", 40)
	absent := true
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		reply := map[string]any{"ok": true, "dry_run": true, "remote": "", "forge": "none", "target_ref": "refs/heads/main",
			"tip": tip, "eligibility": "not evaluated"}
		if absent {
			reply["creates_target"], reply["base"], reply["range"] = true, "", tip
		} else {
			reply["creates_target"], reply["base"], reply["range"] = false, base, base+".."+tip
		}
		return reply
	})
	text, code := captureStdout(t, []string{"land", "--dry-run", "--repo", dir, "--ref", "HEAD"})
	want := "branch refs/heads/main: creates it at " + tip[:12] + " in fabd's held copy, which has no such branch yet"
	if code != 0 || !strings.Contains(text, want) || !strings.Contains(text, "in your checkout is not the target") {
		t.Fatalf("dry-run of an absent target = %q exit %d, want %q", text, code, want)
	}
	absent = false
	text, code = captureStdout(t, []string{"land", "--dry-run", "--repo", dir, "--ref", "HEAD"})
	want = "branch refs/heads/main: fast-forwards it in fabd's held copy from " + base[:12] + " to " + tip[:12]
	if code != 0 || !strings.Contains(text, want) || strings.Contains(text, "creates it") {
		t.Fatalf("dry-run of a held target = %q exit %d, want %q", text, code, want)
	}
}

func TestAgreementPublishRefusalNamesFormat(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "state": "AGREED", "tip": "t", "agreement_ref": "agr", "replayed": false}
	})
	path := filepath.Join(t.TempDir(), "bad.json")
	if err := os.WriteFile(path, []byte("{}"), 0o600); err != nil {
		t.Fatal(err)
	}
	if code := run([]string{"agreement", "publish", "--file", path}); code == 0 {
		t.Fatal("empty agreement published")
	}
	if err := os.WriteFile(path, []byte("not json"), 0o600); err != nil {
		t.Fatal(err)
	}
	if code := run([]string{"agreement", "publish", "--file", path}); code == 0 {
		t.Fatal("non-JSON agreement published")
	}
	// The format+example text is checked via the constant the refusal prints.
	if !strings.Contains(agreementFormat, "example:") || !strings.Contains(agreementFormat, "\"record\"") || !strings.Contains(agreementFormat, "\"signature\"") {
		t.Fatalf("agreementFormat = %q", agreementFormat)
	}
}

func captureStdout(t *testing.T, argv []string) (string, int) {
	t.Helper()
	old := os.Stdout
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout = w
	code := run(argv)
	w.Close()
	os.Stdout = old
	buf, _ := io.ReadAll(r)
	r.Close()
	return string(buf), code
}

// One spelling (naive r7 task 8): the remedies and the help say `fab land` whichever front ran this client. fleet/naive5 had
// the `land` front echo itself, which gave the guide, a review's next step and the help two spellings between them.
func TestLandRemediesNameTheOneSpelling(t *testing.T) {
	saved := os.Args[0]
	defer func() { os.Args[0] = saved }()
	for _, front := range []string{"/release/bin/land", "/release/bin/fabc-client"} {
		os.Args[0] = front
		if landSpelling() != "fab land" || !strings.Contains(landHelp(), "usage: fab land (") || strings.Contains(landHelp(), "usage: land") {
			t.Fatalf("as %s: spelling %q help %q", front, landSpelling(), landHelp())
		}
	}
}

// naive r6 task 8: `fab land --help` was refused as an unexpected argument. It prints the usage and exits 0.
func TestLandHelpIsHelp(t *testing.T) {
	for _, word := range []string{"--help", "-h", "help"} {
		text, code := captureStdout(t, []string{"land", word})
		if code != 0 || !strings.Contains(text, "--dry-run") {
			t.Fatalf("land %s = %q exit %d", word, text, code)
		}
	}
}
