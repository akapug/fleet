package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func byNameRepo(t *testing.T) string {
	t.Helper()
	repo := t.TempDir()
	for name, body := range map[string]string{
		"rust/Cargo.toml":                             "[workspace]\nmembers = [\"crates/a\"]\n",
		"rust/crates/a/Cargo.toml":                    "[package]\nname = \"a\"\nautotests = false\n\n[[test]]\nname = \"suite\"\npath = \"tests/suite.rs\"\n\n[[test]]\nname = \"alone\"\npath = \"tests/alone.rs\"\n",
		"rust/crates/a/src/lib.rs":                    "#[cfg(test)]\nmod tests {\n    #[test]\n    fn inline_one() {}\n}\nfn helper() {}\n",
		"rust/crates/a/tests/suite.rs":                "// modules\n",
		"rust/crates/a/tests/alone.rs":                "#[test]\nfn stands_alone() {}\n",
		"rust/crates/a/tests/duty2_seat_mood.rs":      "// a module of the suite\n",
		"rust/crates/a/tests/one_copy.rs":             "// a module of the suite\n",
		"rust/crates/a/tests/truthy_one_copy.rs":      "// its name ends like one_copy's\n",
		"rust/crates/a/tests/settings_prior_parity.rs": "// a module of the suite\n",
		"rust/crates/a/tests/repeat_web.rs":           "#[tokio::test(flavor = \"multi_thread\")]\n#[ignore]\nasync fn a_row_is_refused() {}\n",
		"ledger/test_ledger.py":                       "import unittest\n\nclass TestRows(unittest.TestCase):\n    def test_a_row_holds(self):\n        pass\n\nif __name__ == \"__main__\":\n    unittest.main()\n",
		"checks/go.mod":                               "module checks\n\ngo 1.22\n",
		"checks/rows_test.go":                         "package checks\n\nimport \"testing\"\n\nfunc TestLedgerRows(t *testing.T) {}\n",
		"scripts/land-door-test":                      "#!/bin/sh\necho ok\n",
	} {
		full := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	for _, args := range [][]string{{"init", "-q"}, {"add", "."}, {"-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "t"}} {
		cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	return repo
}

func TestByNameBuildsTheRunnersCommand(t *testing.T) {
	repo := byNameRepo(t)
	const a = "cargo test --manifest-path rust/crates/a/Cargo.toml "
	for _, tc := range []struct{ word, prefix, want string }{
		{"a_row_is_refused", "", a + "--test suite -- a_row_is_refused"},
		{"repeat_web", "ledger/", a + "--test suite -- repeat_web::"},
		{"repeat_web::", "", a + "--test suite -- repeat_web::"},
		{"tests/repeat_web.rs::a_row_is_refused", "rust/crates/a/", a + "--test suite -- a_row_is_refused"},
		{"duty2_seat_mood", "", a + "--test suite -- duty2_seat_mood::"},
		{"one_copy", "", a + "--test suite -- one_copy::"},
		{"settings_prior_parity", "", a + "--test suite -- settings_prior_parity::"},
		{"stands_alone", "", a + "--test alone -- stands_alone"},
		{"inline_one", "", a + "--lib -- inline_one"},
		{"tests::inline_one", "", a + "--lib -- inline_one"},
		{"test_a_row_holds", "", "cd ledger && python3 -B test_ledger.py TestRows.test_a_row_holds"},
		{"ledger.test_ledger.TestRows.test_a_row_holds", "", "cd ledger && python3 -B test_ledger.py TestRows.test_a_row_holds"},
		{"TestRows", "", "cd ledger && python3 -B test_ledger.py TestRows"},
		{"test_ledger.py", "ledger/", "cd ledger && python3 -B test_ledger.py"},
		{"TestLedgerRows", "", "cd checks && go test -count=1 -v -run ^(TestLedgerRows)$ ./"},
		{"land-door-test", "rust/", "./scripts/land-door-test"},
		{"a_row", "", a + "--test suite -- a_row"},
		{"TestLedger", "", "cd checks && go test -count=1 -v -run ^TestLedger ./"},
	} {
		_, lines, err := testsByName(repo, "HEAD", tc.prefix, []string{tc.word})
		if err != nil || strings.Join(lines, "; ") != tc.want {
			t.Errorf("%s: got %q %v, want %q", tc.word, lines, err, tc.want)
		}
	}
}

func TestByNameMisspelledSendsNoJobAndListsTheNearest(t *testing.T) {
	repo := byNameRepo(t)
	for word, near := range map[string]string{"a_row_is_refuse": "a_row_is_refused", "repeat_wbe": "repeat_web", "helper": "no job was sent"} {
		command, _, err := testsByName(repo, "HEAD", "", []string{word})
		if command != nil || err == nil || !strings.Contains(err.Error(), near) {
			t.Errorf("%s: %v %v, want a refusal naming %s", word, command, err, near)
		}
	}
}

// The job's own script, run here: a count of nothing is a failure, a shell test needs no count, a red keeps its code.
func TestByNameJobFailsWhenNothingRan(t *testing.T) {
	start := func(count, script string) testRun {
		return testRun{label: "n", count: count, dir: ".", argv: []string{"sh", "-c", script}}
	}
	cargo := func(line string) testRun { return start("rust", "echo 'test result: ok. "+line+"'") }
	for name, tc := range map[string]struct {
		runs []testRun
		want int
	}{
		"one passed":      {[]testRun{cargo("1 passed; 0 failed; 0 ignored")}, 0},
		"only ignored":    {[]testRun{cargo("0 passed; 0 failed; 1 ignored")}, 3},
		"unittest none":   {[]testRun{start("python", "echo 'Ran 0 tests in 0.000s'")}, 3},
		"unittest one":    {[]testRun{start("python", "echo 'Ran 1 test in 0.000s'")}, 0},
		"go none":         {[]testRun{start("go", "echo 'testing: warning: no tests to run'")}, 3},
		"shell":           {[]testRun{start("shell", "true")}, 0},
		"red then a pass": {[]testRun{start("shell", "exit 7"), cargo("1 passed; 0 failed; 0 ignored")}, 7},
	} {
		err := exec.Command("bash", "-c", jobScript(tc.runs)).Run()
		got := 0
		if exit, ok := err.(*exec.ExitError); ok {
			got = exit.ExitCode()
		}
		if got != tc.want {
			t.Errorf("%s: exit %d, want %d", name, got, tc.want)
		}
	}
}

// fabd sizes a job by its script's first program: it must be the runner, after nothing but setup.
func TestByNameJobStartsWithTheRunner(t *testing.T) {
	script, _, err := testsByName(byNameRepo(t), "HEAD", "", []string{"a_row_is_refused"})
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(script[2], "\n")
	if !strings.HasPrefix(lines[3], "cargo test --manifest-path rust/crates/a/Cargo.toml ") {
		t.Errorf("the fourth line is %q", lines[3])
	}
}

func TestBareRunnerAtARootWithNothingToBuildSendsNoJob(t *testing.T) {
	repo := byNameRepo(t)
	for _, tc := range []struct {
		command string
		refused bool
	}{
		{"cargo test -p a", true},
		{"go test ./checks", true},
		{"cargo test --manifest-path rust/Cargo.toml -p a", false},
		{"go test x_test.go", false},
		{"sh -c true", false},
	} {
		if got := wrongRoot(repo, "HEAD", strings.Fields(tc.command)); (got != "") != tc.refused {
			t.Errorf("%s: %q", tc.command, got)
		}
	}
}
